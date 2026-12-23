//! The instance in the background: connections to other machines, pairing, and answering requests.

use std::{
    collections::BTreeSet,
    io::ErrorKind,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use data_encoding::BASE32_NOPAD_NOCASE as BASE32;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::broadcast,
    time::{sleep, timeout},
};

use crate::{
    config::{Config, Peer, Right, Scope},
    files,
    net::{self, ANSWER_TIMEOUT, Id, Me, own_hosts},
    run::{self, Jobs},
    screen,
    wire::{
        Found, Info, Kind, Local, Machine, Pair, Paired, Reader, Request, Status, Stream, Writer, answer, recv,
        recv_json, reply, send, send_json,
    },
};

const INVITE_LIFE: Duration = Duration::from_secs(600);

struct Invite {
    secret: String,
    groups: Vec<String>,
    made: Instant,
}

pub struct Node {
    scope: Scope,
    me: Me,
    port: u16,
    /// Machines whose rights changed: everything open with them ends.
    changed: broadcast::Sender<Id>,
    invites: Mutex<Vec<Invite>>,
    /// Held while the config is read, changed and written.
    config: Mutex<()>,
    jobs: Jobs,
}

impl Node {
    pub async fn start(scope: Scope) -> Result<Arc<Node>> {
        let config = scope.load()?;
        let me = Me::new(&scope.secret_key()?)?;
        let listener = loop {
            match TcpListener::bind((config.listen, config.port)).await {
                // The address of a cable or a VPN can come up later than this.
                Err(e) if e.kind() == ErrorKind::AddrNotAvailable => sleep(Duration::from_secs(1)).await,
                bound => {
                    let used = || format!("cannot use port {}: change it in config.toml", config.port);
                    break bound.with_context(used)?;
                }
            }
        };
        scope.log(&format!("{} is up", config.name));
        let node = Arc::new(Node {
            scope,
            me,
            port: config.port,
            changed: broadcast::Sender::new(16),
            invites: Mutex::default(),
            config: Mutex::default(),
            jobs: Jobs::default(),
        });
        tokio::spawn(node.clone().accept(listener));
        Ok(node)
    }

    async fn accept(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((tcp, _)) => drop(tokio::spawn(self.clone().answer(tcp))),
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    }

    async fn answer(self: Arc<Self>, tcp: TcpStream) {
        let Ok((id, pairing, mut stream)) = self.me.accept(tcp).await else { return };
        // The caller hears of errors, unless it is what went away.
        if pairing {
            let _ = self.pair(id, &mut stream).await;
        } else {
            let mut changes = self.changed.subscribe();
            tokio::select! {
                _ = self.serve(id, &mut stream) => {}
                () = changed(&mut changes, id) => return,
            }
        }
        // Closing while the caller still sends would destroy the answer on its way.
        let _ = timeout(ANSWER_TIMEOUT, async {
            stream.w.shutdown().await?;
            tokio::io::copy(&mut stream.r, &mut tokio::io::sink()).await
        })
        .await;
    }

    fn change<T>(&self, edit: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let _held = self.config.lock().unwrap();
        let mut config = self.scope.load()?;
        let result = edit(&mut config)?;
        self.scope.save(&config)?;
        Ok(result)
    }

    async fn open(&self, name: &str) -> Result<(Stream, Id, String)> {
        let config = self.scope.load()?;
        let Some(peer) = config.peers.get(name) else {
            let known: Vec<_> = config.peers.keys().map(String::as_str).collect();
            bail!("{} (known: {})", unknown(name), if known.is_empty() { "none".into() } else { known.join(", ") });
        };
        let dialed = self.me.dial(peer.id, &peer.hosts, peer.port, net::REQUEST).await;
        let (stream, at) = dialed.with_context(|| format!("cannot connect to {name}"))?;
        Ok((stream, peer.id, at.to_string()))
    }

    /// The code holds this machine's key, so nobody in between can pose as it, and a secret that works once.
    fn invite(&self, groups: Vec<String>) -> Result<String> {
        let config = self.scope.load()?;
        config.check_groups(self.scope, &groups)?;
        let secret: [u8; 16] = net::random()?;
        let mut code = self.me.id.0.to_vec();
        code.extend(secret);
        code.extend(self.port.to_be_bytes());
        let addresses = own_hosts(config.listen)?.into_iter().filter_map(|h| h.parse::<Ipv4Addr>().ok());
        code.extend(addresses.take(8).flat_map(|ip| ip.octets()));
        let mut invites = self.invites.lock().unwrap();
        invites.retain(|i| i.made.elapsed() < INVITE_LIFE);
        invites.push(Invite { secret: BASE32.encode(&secret), groups, made: Instant::now() });
        Ok(BASE32.encode(&code).to_lowercase())
    }

    async fn pair(&self, id: Id, stream: &mut Stream) -> Result<()> {
        let asked: Pair = timeout(ANSWER_TIMEOUT, recv_json(&mut stream.r)).await??;
        let invite = {
            let mut invites = self.invites.lock().unwrap();
            invites.retain(|i| i.made.elapsed() < INVITE_LIFE);
            invites.iter().position(|i| same(&i.secret, &asked.secret)).map(|at| invites.remove(at))
        };
        let result = invite.context("this code is not valid any more: make a new one").and_then(|invite| {
            let peer = Peer { id, groups: invite.groups.clone(), port: asked.port, hosts: asked.hosts };
            self.change(|config| {
                let hosts = own_hosts(config.listen)?;
                self.scope.log(&format!("{}  paired", config.add_peer(&asked.name, peer)));
                Ok(Paired { name: config.name.clone(), hosts, groups: invite.groups })
            })
        });
        // A machine that pairs again starts over with its new rights.
        if result.is_ok() {
            self.hang_up(id);
        }
        reply(&mut stream.w, result).await
    }

    async fn join(&self, code: &str, groups: Vec<String>) -> Result<(String, Vec<String>)> {
        let config = self.scope.load()?;
        config.check_groups(self.scope, &groups)?;
        let bytes =
            BASE32.decode(code.trim().as_bytes()).ok().filter(|b| b.len() >= 50).context("this is not a code")?;
        let id = Id(bytes[..32].try_into()?);
        if id == self.me.id {
            bail!("this code is from this machine: use it on the other one");
        }
        let port = u16::from_be_bytes([bytes[48], bytes[49]]);
        let hosts: Vec<_> = bytes[50..].as_chunks::<4>().0.iter().map(|ip| Ipv4Addr::from(*ip).to_string()).collect();
        let dialed = self.me.dial(id, &hosts, port, net::PAIR).await;
        let (mut stream, _) = dialed.context("cannot connect to that machine: is it on the same network or cable?")?;
        let (secret, hosts) = (BASE32.encode(&bytes[32..48]), own_hosts(config.listen)?);
        send_json(&mut stream.w, &Pair { secret, name: config.name, port: self.port, hosts }).await?;
        let paired: Paired = answer(&mut stream.r).await?;
        let peer = Peer { id, groups, port, hosts: paired.hosts };
        let name = self.change(|config| Ok(config.add_peer(&paired.name, peer)))?;
        self.hang_up(id);
        self.scope.log(&format!("{name}  paired"));
        Ok((name, paired.groups))
    }

    async fn serve(&self, id: Id, stream: &mut Stream) -> Result<()> {
        let config = self.scope.load()?;
        let Some((name, peer)) = config.peer(id) else {
            return reply::<(), _>(&mut stream.w, Err("this machine does not know you: pair first")).await;
        };
        let request: Request = timeout(ANSWER_TIMEOUT, recv_json(&mut stream.r)).await??;
        let access = config.access(self.scope, peer);
        self.scope.log(&format!("{name}  {}", describe(&request)));

        let Stream { r, w } = &mut *stream;
        let allowed = match &request {
            Request::Run(_) | Request::Terminal { .. } | Request::Start(_) => access.check(Right::Run),
            Request::Jobs | Request::Output { .. } | Request::Kill { .. } => access.check(Right::Run),
            Request::Connect { .. } => access.check(Right::Forward),
            Request::Screen => access.check(Right::Screen).or_else(|_| access.check(Right::Control)),
            Request::Info => Ok(()),
            // `access.path` checks these.
            Request::List { .. } | Request::Read { .. } | Request::Write { .. } => Ok(()),
            Request::Edit { .. } | Request::Put { .. } | Request::Get { .. } => Ok(()),
        };
        if allowed.is_err() {
            return reply(w, allowed).await;
        }
        match request {
            Request::Info => reply(w, anyhow::Ok(self.info(access.rights()))).await,
            Request::Run(run) => run::attached(run, stream).await,
            Request::Terminal { cols, rows } => run::terminal(cols, rows, stream).await,
            Request::Screen => screen::serve(access.check(Right::Control).is_ok(), stream).await,
            Request::Connect { host, port } => connect(&host, port, stream).await,
            Request::Start(run) => reply(w, self.jobs.start(id, run)).await,
            Request::Jobs => reply(w, anyhow::Ok(self.jobs.list(id))).await,
            Request::Output { job, from, wait_ms } => tokio::select! {
                output = self.jobs.output(id, job, from, Duration::from_millis(wait_ms)) => reply(w, output).await,
                _ = recv(r) => bail!("the caller went away"),
            },
            Request::Kill { job } => reply(w, self.jobs.kill(id, job)).await,
            Request::List { path } => {
                let path = access.path(Right::Read, &path);
                reply(w, blocking(move || files::list(&path?)).await).await
            }
            Request::Read { path, from, max } => {
                let path = access.path(Right::Read, &path);
                let read = blocking(move || files::read(&path?, from, max)).await;
                reply(w, read.as_ref().map(|(_, size)| size)).await?;
                files::send_data(w, &read?.0).await
            }
            Request::Write { path, append } => {
                let data = files::recv_data(r).await;
                let path = access.path(Right::Write, &path);
                reply(w, blocking(move || files::write(&path?, &data?, append)).await).await
            }
            Request::Edit { path, old, new, all } => {
                let path = access.path(Right::Read, &path).and_then(|_| access.path(Right::Write, &path));
                reply(w, blocking(move || files::edit(&path?, &old, &new, all)).await).await
            }
            Request::Put { path, name } => {
                let as_folder = path.ends_with(['/', '\\']);
                let path = access.path(Right::Write, &path);
                reply(w, path.as_ref().map(drop)).await?;
                files::recv_tree(path?, as_folder, &name, access.everywhere(Right::Write), r, w).await.map(drop)
            }
            Request::Get { path } => {
                let path = access.path(Right::Read, &path);
                reply(w, path.as_ref().map(drop)).await?;
                files::send_tree(path?, r, w).await.map(drop)
            }
        }
    }

    fn info(&self, can: BTreeSet<Right>) -> Info {
        let user = match self.scope {
            Scope::System if cfg!(windows) => "SYSTEM".into(),
            Scope::System => "root".into(),
            Scope::User => ["USER", "USERNAME"].iter().find_map(|v| std::env::var(v).ok()).unwrap_or_default(),
        };
        Info { os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH), user, can }
    }

    pub async fn local(self: &Arc<Self>, mut stream: Stream) -> Result<()> {
        let w = &mut stream.w;
        match recv_json(&mut stream.r).await? {
            Local::Open { machine } => {
                let mut changes = self.changed.subscribe();
                let opened = self.open(&machine).await;
                reply(w, opened.as_ref().map(drop)).await?;
                let (mut far, id, _) = opened?;
                // Ends as soon as either side does: a dropped stream tells the other machine the caller is gone.
                tokio::select! {
                    _ = relay(&mut stream.r, &mut far.w) => {}
                    _ = relay(&mut far.r, &mut stream.w) => {}
                    () = changed(&mut changes, id) => {}
                }
                Ok(())
            }
            Local::Status => reply(w, self.status().await).await,
            Local::Invite { groups } => reply(w, self.invite(groups)).await,
            Local::Join { code, groups } => reply(w, self.join(&code, groups).await).await,
            Local::Allow { machine, groups } => {
                let allowed = self.change(|c| {
                    c.check_groups(self.scope, &groups)?;
                    let peer = c.peers.get_mut(&machine).with_context(|| unknown(&machine))?;
                    peer.groups = groups;
                    Ok(peer.id)
                });
                reply(w, allowed.map(|id| self.hang_up(id))).await
            }
            Local::Remove { machine } => {
                let removed = self.change(|c| c.peers.remove(&machine).with_context(|| unknown(&machine)));
                reply(w, removed.map(|peer| self.hang_up(peer.id))).await
            }
            Local::Rename { machine, to } => {
                let renamed = self.change(|c| {
                    let peer = c.peers.remove(&machine).with_context(|| unknown(&machine))?;
                    Ok(c.add_peer(&to, peer))
                });
                reply(w, renamed).await
            }
        }
    }

    /// Ends all that runs under a machine's old rights.
    fn hang_up(&self, id: Id) {
        self.jobs.kill_all(id);
        let _ = self.changed.send(id);
    }

    async fn status(self: &Arc<Self>) -> Result<Status> {
        let config = self.scope.load()?;
        let ask = |(name, peer): (String, Peer)| {
            let node = self.clone();
            tokio::spawn(async move {
                let found = node.find(&name).await.map_err(|e| format!("{e:#}"));
                Machine { name, allowed_here: peer.groups, found }
            })
        };
        let asked: Vec<_> = config.peers.into_iter().map(ask).collect();
        let mut machines = Vec::new();
        for machine in asked {
            machines.push(machine.await?);
        }
        Ok(Status { name: config.name, machines })
    }

    async fn find(&self, name: &str) -> Result<Found> {
        let (mut stream, _, address) = self.open(name).await?;
        let began = Instant::now();
        let asked = async {
            send_json(&mut stream.w, &Request::Info).await?;
            answer(&mut stream.r).await
        };
        let info = timeout(ANSWER_TIMEOUT, asked).await.context("no answer")??;
        Ok(Found { info, address, rtt_ms: began.elapsed().as_secs_f64() * 1000.0 })
    }
}

fn unknown(machine: &str) -> String {
    format!("no machine called `{machine}`")
}

async fn changed(changes: &mut broadcast::Receiver<Id>, id: Id) {
    // Missing some of many changes counts as one, to be safe.
    while changes.recv().await.is_ok_and(|other| other != id) {}
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Takes as long for a wrong secret as for the right one.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |all, (x, y)| all | (x ^ y)) == 0
}

async fn relay(from: &mut Reader, to: &mut Writer) -> Result<()> {
    let mut buf = vec![0; 256 << 10];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(to.shutdown().await?);
        }
        to.write_all(&buf[..n]).await?;
        to.flush().await?;
    }
}

async fn connect(host: &str, port: u16, stream: &mut Stream) -> Result<()> {
    let tcp = timeout(ANSWER_TIMEOUT, TcpStream::connect((host, port))).await;
    let tcp = tcp.map_err(Into::into).flatten().with_context(|| format!("cannot reach {host}:{port}"));
    reply(&mut stream.w, tcp.as_ref().map(drop)).await?;
    pipe_tcp(tcp?, stream).await
}

pub async fn pipe_tcp(tcp: TcpStream, Stream { r, w }: &mut Stream) -> Result<()> {
    tcp.set_nodelay(true)?;
    let (mut from, mut to) = tcp.into_split();
    let up = async {
        let mut buf = vec![0; 256 << 10];
        loop {
            let n = from.read(&mut buf).await?;
            send(w, if n == 0 { Kind::Eof } else { Kind::Data }, &buf[..n]).await?;
            w.flush().await?;
            if n == 0 {
                return anyhow::Ok(());
            }
        }
    };
    let down = async {
        loop {
            match recv(r).await?.context("the other side went away")? {
                (Kind::Data, data) => to.write_all(&data).await?,
                (Kind::Eof, _) => return Ok(to.shutdown().await?),
                (kind, _) => bail!("unexpected {kind:?} message"),
            }
        }
    };
    tokio::try_join!(up, down)?;
    Ok(())
}

/// The request in one line for the log, without the content of files.
fn describe(request: &Request) -> String {
    let text = match request {
        Request::Run(run) => format!("run {}", run.command),
        Request::Start(run) => format!("start {}", run.command),
        Request::Write { path, .. } => format!("write {path}"),
        Request::Edit { path, .. } => format!("edit {path}"),
        Request::Put { path, name } => format!("put {name} in {path}"),
        Request::Get { path } => format!("get {path}"),
        Request::Read { path, .. } => format!("read {path}"),
        Request::List { path } => format!("list {path}"),
        other => format!("{other:?}").to_lowercase(),
    };
    text.replace(char::is_control, " ").chars().take(500).collect()
}
