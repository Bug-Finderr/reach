//! The instance in the background: connections to other machines, pairing, and answering requests.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    pin::pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use data_encoding::BASE32_NOPAD_NOCASE as BASE32;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, broadcast, mpsc},
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{
    clipboard::{self, Copied},
    config::{Config, Peer, Right, Scope, write_private},
    drive::{self, Guest},
    files,
    line::{self, Program},
    net::{self, ANSWER_TIMEOUT, Id, Me, cable, has_cable, is_cable, listen_here, own_hosts},
    person::Person,
    run::{self, Jobs, Stop},
    screen,
    search::search,
    wire::{
        Command, Found, Hello, Info, Kind, Local, Machine, Pair, Paired, Reader, Request, Run, Status, Stream, Welcome,
        Writer, answer, recv, recv_json, reply, send, send_json,
    },
};

const INVITE_LIFE: Duration = Duration::from_secs(600);
/// How long work waits for the other machine to come back, on both sides.
const PATIENCE: Duration = Duration::from_secs(600);
pub const SECOND: Duration = Duration::from_secs(1);
/// In the folder with the config: where each machine was last.
const ADDRESSES: &str = "addresses.json";

/// A new connection under a stream, and how much of the stream the other side has.
type Joint = (Stream, u64);

struct Invite {
    secret: String,
    groups: Vec<String>,
    made: Instant,
}

pub struct Node {
    scope: Scope,
    /// Another number after each start.
    start: u32,
    me: Me,
    port: u16,
    listen: Ipv4Addr,
    person: Arc<Person>,
    /// Streams that other machines opened here, and who takes a new connection for each.
    streams: Mutex<HashMap<(Id, u64), mpsc::Sender<Joint>>>,
    addresses: Mutex<HashMap<Id, Vec<String>>>,
    /// Machines whose rights changed: everything open with them ends.
    changed: broadcast::Sender<Id>,
    invites: Mutex<Vec<Invite>>,
    /// Held while the config is read, changed and written.
    config: Mutex<()>,
    jobs: Jobs,
    /// Ports that other machines listen on here, each for as long as one of its streams is open.
    listeners: Mutex<HashMap<(Id, u64), Weak<TcpListener>>>,
    /// Tells `explorer` to look again at what to show.
    pub show_changed: Notify,
    /// What `sync` brought here, by the folder there and the one here, to remove it once it is gone there.
    mirrored: Mutex<HashMap<(Id, String, PathBuf), files::Known>>,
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
        let addresses = fs::read(scope.dir()?.join(ADDRESSES)).ok();
        let node = Arc::new(Node {
            scope,
            start: u32::from_le_bytes(net::random()?),
            me,
            port: config.port,
            listen: config.listen,
            person: Person::new(scope),
            streams: Mutex::default(),
            addresses: Mutex::new(addresses.and_then(|a| serde_json::from_slice(&a).ok()).unwrap_or_default()),
            changed: broadcast::Sender::new(16),
            invites: Mutex::default(),
            config: Mutex::default(),
            jobs: Jobs::default(),
            listeners: Default::default(),
            show_changed: Notify::new(),
            mirrored: Mutex::default(),
        });
        tokio::spawn(node.clone().accept(listener));
        if scope == Scope::User {
            tokio::spawn(node.clone().share_clipboard());
            #[cfg(any(windows, target_os = "macos"))]
            tokio::spawn(crate::explorer::keep(node.clone()));
        }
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

    /// The caller hears of errors, unless it is what went away.
    async fn answer(self: Arc<Self>, tcp: TcpStream) -> Result<()> {
        let (id, pairing, mut connection) = self.me.accept(tcp).await?;
        if pairing {
            return self.pair(id, &mut connection).await;
        }
        let hello: Hello = timeout(ANSWER_TIMEOUT, recv_json(&mut connection.r)).await??;
        let mut changes = self.changed.subscribe();
        let config = self.scope.load()?;
        let Some((name, peer)) = config.peer(id) else {
            return reply::<(), _>(&mut connection.w, Err("this machine does not know you: pair first")).await;
        };
        self.learn(id, hello.hosts);
        let key = (id, hello.stream);
        let Some(got) = hello.got else {
            let (to, connections) = mpsc::channel(1);
            {
                let mut streams = self.streams.lock().unwrap();
                // Nobody comes back for those from before the caller started again.
                streams.retain(|(from, stream), _| *from != id || stream >> 32 == hello.stream >> 32);
                streams.insert(key, to);
            }
            let answering = Answering { node: self.clone(), key, connections, next: Some((connection, 0)) };
            let mut stream = line::open(answering);
            tokio::select! {
                served = self.serve(&config, name, peer, &mut stream) => return served,
                () = changed(&mut changes, id) => return Ok(()),
            }
        };
        let known = self.streams.lock().unwrap().get(&key).cloned();
        match known {
            Some(stream) => stream.send((connection, got)).await.ok().context("it just ended"),
            None => reply::<(), _>(&mut connection.w, Err("that is not running here any more")).await,
        }
    }

    /// Remembers where a machine is now, for when the way it uses today is gone.
    fn learn(&self, id: Id, hosts: Vec<String>) {
        let mut all = self.addresses.lock().unwrap();
        if all.get(&id) != Some(&hosts) {
            all.insert(id, hosts);
            // Only a help: without it, the addresses from the pairing are left.
            let _ = serde_json::to_vec(&*all).map(|all| write_private(&self.scope.dir()?.join(ADDRESSES), &all));
        }
    }

    async fn dial(&self, peer: &Peer) -> Result<(Stream, SocketAddr)> {
        let learned = self.addresses.lock().unwrap().get(&peer.id).cloned().unwrap_or_default();
        let hosts = [&peer.hosts[..], &learned, &[cable()]].concat();
        self.me.dial(peer.id, &hosts, peer.port, net::REQUEST).await
    }

    /// Waits until a machine answers on the cable.
    async fn find_on_cable(&self, peer: &Peer) -> (Stream, SocketAddr) {
        loop {
            sleep(SECOND).await;
            if has_cable() {
                if let Ok(found) = self.me.dial(peer.id, &[cable()], peer.port, net::REQUEST).await {
                    return found;
                }
                sleep(5 * SECOND).await; // it may belong to another machine
            }
        }
    }

    fn change<T>(&self, edit: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
        let _held = self.config.lock().unwrap();
        let mut config = self.scope.load()?;
        let result = edit(&mut config)?;
        self.scope.save(&config)?;
        self.show_changed.notify_one();
        Ok(result)
    }

    pub fn log(&self, text: &str) {
        self.scope.log(text);
    }

    /// The machines for File Explorer or Finder. The files of an administrator are not for looking around.
    pub fn to_show(&self) -> Vec<String> {
        let names = self.scope.load().ok().filter(|config| config.files).map(|config| config.peers.into_keys());
        names.into_iter().flatten().filter(|name| !name.ends_with("-admin")).collect()
    }

    /// `copy` is what this copies, if it does. A lost connection is looked for again for as long as `patience`.
    pub async fn open(
        self: &Arc<Self>,
        name: &str,
        copy: Option<String>,
        patience: Duration,
    ) -> Result<(Stream, Id, SocketAddr)> {
        let config = self.scope.load()?;
        let Some(peer) = config.peers.get(name) else {
            let known: Vec<_> = config.peers.keys().map(String::as_str).collect();
            bail!("{} (known: {})", unknown(name), if known.is_empty() { "none".into() } else { known.join(", ") });
        };
        let failed = || format!("cannot connect to {name}");
        let (mut connection, at) = self.dial(peer).await.with_context(failed)?;
        let mut calling = Calling {
            node: self.clone(),
            machine: name.into(),
            peer: peer.clone(),
            stream: u64::from(self.start) << 32 | u64::from(u32::from_le_bytes(net::random()?)),
            copy,
            patience,
            at,
            on_cable: is_cable(at),
            first: None,
            better: None,
            network: None,
        };
        calling.greet(&mut connection, None).await.flatten().with_context(failed)?;
        calling.first = Some((connection, 0));
        Ok((line::open(calling), peer.id, at))
    }

    /// The code holds this machine's key, so nobody in between can pose as it, and a secret that works once.
    fn invite(&self, groups: Vec<String>) -> Result<String> {
        let config = self.scope.load()?;
        config.check_groups(self.scope, &groups)?;
        let secret: [u8; 16] = net::random()?;
        let mut code = self.me.id.0.to_vec();
        code.extend(secret);
        code.extend(self.port.to_be_bytes());
        let addresses = own_hosts(self.listen)?.into_iter().filter_map(|h| h.parse::<Ipv4Addr>().ok());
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
                let hosts = own_hosts(self.listen)?;
                self.scope.log(&format!("{}  paired", config.add_peer(&asked.name, peer)));
                Ok(Paired { name: config.name.clone(), hosts, groups: invite.groups })
            })
        });
        // A machine that pairs again starts over with its new rights.
        if result.is_ok() {
            self.hang_up(id);
        }
        reply(&mut stream.w, result).await?;
        // Closing before the caller has it could destroy the answer on its way.
        stream.w.shutdown().await?;
        timeout(ANSWER_TIMEOUT, tokio::io::copy(&mut stream.r, &mut tokio::io::sink())).await??;
        Ok(())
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
        let dialed = self.me.dial(id, &[&hosts[..], &[cable()]].concat(), port, net::PAIR).await;
        let (mut stream, _) = dialed.context("cannot connect to that machine: is it on the same network or cable?")?;
        let (secret, hosts) = (BASE32.encode(&bytes[32..48]), own_hosts(self.listen)?);
        send_json(&mut stream.w, &Pair { secret, name: config.name, port: self.port, hosts }).await?;
        let paired: Paired = answer(&mut stream.r).await?;
        let peer = Peer { id, groups, port, hosts: paired.hosts };
        let name = self.change(|config| Ok(config.add_peer(&paired.name, peer)))?;
        self.hang_up(id);
        self.scope.log(&format!("{name}  paired"));
        Ok((name, paired.groups))
    }

    async fn serve(&self, config: &Config, name: &str, peer: &Peer, stream: &mut Stream) -> Result<()> {
        let id = peer.id;
        let request: Request = timeout(ANSWER_TIMEOUT, recv_json(&mut stream.r)).await??;
        let access = config.access(self.scope, peer);
        // Asked again and again, only to see whether this machine is there.
        if !matches!(request, Request::Info) {
            self.scope.log(&format!("{name}  {}", describe(&request)));
        }

        let Stream { r, w } = &mut *stream;
        let allowed = match &request {
            Request::Run(_) | Request::Terminal { .. } | Request::Start(_) => access.check(Right::Run),
            Request::Jobs | Request::Output { .. } | Request::Kill { .. } => access.check(Right::Run),
            Request::Connect { .. } | Request::Listen { .. } => access.check(Right::Forward),
            Request::Drive { .. } => access.check(Right::Read),
            Request::Clipboard { .. } if !config.clipboard => Err(anyhow!("this machine does not share its clipboard")),
            Request::Clipboard { .. } => access.check(Right::Control),
            Request::Screen => access.check(Right::Screen).or_else(|_| access.check(Right::Control)),
            Request::Info => Ok(()),
            // `access.path` checks these.
            Request::List { .. } | Request::Read { .. } | Request::Get { .. } | Request::Search { .. } => Ok(()),
            // Also here, so that nobody is asked about something that is refused anyway.
            Request::Write { path, .. } | Request::Put { path, .. } | Request::Sync { path, .. } => {
                access.path(Right::Write, path).map(drop)
            }
            Request::Edit { path, .. } => {
                access.path(Right::Read, path).and_then(|_| access.path(Right::Write, path)).map(drop)
            }
        };
        let data = match &request {
            Request::Write { .. } if allowed.is_ok() => files::recv_data(r, files::MAX_TEXT).await,
            _ => Ok(Vec::new()),
        };
        // The next connection to a port that is open already.
        let open = match &request {
            Request::Listen { group, .. } => self.listeners.lock().unwrap().get(&(id, *group)).and_then(Weak::upgrade),
            _ => None,
        };
        let changes = match &request {
            Request::Run(_) | Request::Terminal { .. } | Request::Start(_) | Request::Connect { .. } => true,
            Request::Write { .. } | Request::Edit { .. } | Request::Put { .. } | Request::Sync { .. } => true,
            Request::Listen { .. } => open.is_none(),
            _ => false,
        };
        let allowed = match allowed {
            Ok(()) if changes => while_awaited(r, self.person.allows_change(id, name, &describe(&request))).await?,
            allowed => allowed,
        };
        if allowed.is_err() {
            return reply(w, allowed).await;
        }
        match request {
            Request::Info => reply(w, anyhow::Ok(self.info(access.rights()))).await,
            Request::Run(run) => run::attached(run, stream).await,
            Request::Terminal { cols, rows } => run::terminal(cols, rows, stream).await,
            Request::Screen => {
                screen::serve(access.check(Right::Control).is_ok(), &self.person, (id, name), stream).await
            }
            Request::Connect { host, port } => connect(&host, port, stream).await,
            Request::Drive { name: share, password } => {
                let (person, scope, last) = (self.person.clone(), self.scope, Mutex::default());
                let guest = Guest { access, person, scope, id, name: name.into(), last };
                drive::serve(guest, &share, &password, stream).await
            }
            Request::Listen { port, exact, group } => {
                let listener = match open {
                    Some(listener) => Ok(listener),
                    None => self.listen(id, port, exact, group).await,
                };
                reply(w, listener.as_ref().map(|l| l.local_addr().map_or(port, |at| at.port()))).await?;
                // Held until the end: the caller asks for the next connection before it uses this one.
                let listener = listener?;
                let (tcp, _) = while_awaited(r, listener.accept()).await??;
                reply(w, anyhow::Ok(())).await?;
                pipe_tcp(tcp, stream).await
            }
            Request::Clipboard { size } => {
                reply(w, anyhow::Ok(())).await?;
                let data = files::recv_data(r, clipboard::MAX).await;
                reply(w, blocking(move || clipboard::write(&Copied { size, data: data? })).await).await
            }
            Request::Search { path, text, name } => {
                let path = access.path(Right::Read, &path);
                let awaited = Arc::new(AtomicBool::new(true));
                let _stop = Stop(Some(|| awaited.store(false, Ordering::Relaxed)));
                let still = awaited.clone();
                let searching = blocking(move || search(&path?, text.as_deref(), name.as_deref(), &still));
                reply(w, while_awaited(r, searching).await?).await
            }
            Request::Start(run) => reply(w, self.jobs.start(id, run)).await,
            Request::Jobs => reply(w, anyhow::Ok(self.jobs.list(id))).await,
            Request::Output { job, from, wait_ms } => {
                let output = self.jobs.output(id, job, from, Duration::from_millis(wait_ms));
                reply(w, while_awaited(r, output).await?).await
            }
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
                let path = access.path(Right::Write, &path);
                reply(w, blocking(move || files::write(&path?, &data?, append)).await).await
            }
            Request::Edit { path, old, new, all } => {
                let path = access.path(Right::Read, &path).and_then(|_| access.path(Right::Write, &path));
                reply(w, blocking(move || files::edit(&path?, &old, &new, all)).await).await
            }
            Request::Put { path, name } => {
                let as_folder = path.ends_with(['/', '\\']);
                let path = access.path(Right::Write, &path).and_then(|path| files::place(path, as_folder, &name));
                reply(w, path.as_ref().map(drop)).await?;
                files::recv_tree(path?, None, access.everywhere(Right::Write), r, w).await.map(drop)
            }
            Request::Sync { path, from } => {
                let path = access.path(Right::Write, &path);
                reply(w, path.as_ref().map(drop)).await?;
                let (path, links) = (path?, access.everywhere(Right::Write));
                let known = self.mirrored.lock().unwrap().entry((id, from, path.clone())).or_default().clone();
                loop {
                    files::recv_tree(path.clone(), Some(known.clone()), links, r, w).await?;
                }
            }
            Request::Get { path } => {
                let path = access.path(Right::Read, &path);
                reply(w, path.as_ref().map(drop)).await?;
                files::send_tree(path?, true, r, w).await.map(drop)
            }
        }
    }

    async fn listen(&self, id: Id, port: u16, exact: bool, group: u64) -> Result<Arc<TcpListener>> {
        let listener = Arc::new(listen_here(port, exact).await?);
        let mut all = self.listeners.lock().unwrap();
        all.retain(|_, listener| listener.strong_count() > 0);
        all.insert((id, group), Arc::downgrade(&listener));
        Ok(listener)
    }

    /// Passes on what is copied here to the machines that may use this one anyway. They take it if they share theirs.
    async fn share_clipboard(self: Arc<Self>) {
        let (mut seen, mut sending) = (clipboard::changes(), JoinSet::new());
        loop {
            sleep(SECOND / 2).await;
            let now = clipboard::changes();
            if now == seen {
                continue;
            }
            let Ok(config) = self.scope.load() else { continue };
            let read = if config.clipboard { blocking(clipboard::read).await } else { Ok(None) };
            let Ok(copied) = read else { continue }; // it is tried again
            seen = now;
            // Otherwise it could be a password that was copied after the check for one.
            let Some(copied) = copied.filter(|_| clipboard::changes() == now) else { continue };
            let copied = Arc::new(copied);
            // Only the newest counts.
            sending.shutdown().await;
            for (name, peer) in &config.peers {
                if config.access(self.scope, peer).check(Right::Control).is_ok() {
                    let (node, name, copied) = (self.clone(), name.clone(), copied.clone());
                    sending.spawn(async move {
                        let (mut stream, ..) = node.open(&name, None, PATIENCE).await?;
                        send_json(&mut stream.w, &Request::Clipboard { size: copied.size }).await?;
                        answer::<()>(&mut stream.r).await?;
                        files::send_data(&mut stream.w, &copied.data).await?;
                        answer::<()>(&mut stream.r).await
                    });
                }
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
            Local::Open { machine, copy } => {
                let mut changes = self.changed.subscribe();
                let opened = self.open(&machine, copy, PATIENCE).await;
                reply(w, opened.as_ref().map(drop)).await?;
                let (mut far, id, _) = opened?;
                let there = async {
                    // The other machine may stop reading before the caller has all of its answer.
                    if relay(&mut stream.r, &mut far.w).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                // Ends as soon as either side does: a dropped stream tells the other machine the caller is gone.
                tokio::select! {
                    () = there => {}
                    _ = relay(&mut far.r, &mut stream.w) => {}
                    () = changed(&mut changes, id) => {}
                }
                Ok(())
            }
            Local::Mode { mode } => {
                let set = |mode| self.change(|c| Ok(std::mem::replace(&mut c.mode, mode))).map(|_| mode);
                reply(w, mode.map_or_else(|| Ok(self.scope.load()?.mode), set)).await
            }
            Local::Clipboard { on } => {
                let set = |on: bool| {
                    if self.scope == Scope::System || cfg!(not(any(windows, target_os = "macos"))) {
                        bail!("only a person's own instance on Windows or a Mac has a clipboard to share");
                    }
                    self.change(|c| Ok(std::mem::replace(&mut c.clipboard, on))).map(|_| on)
                };
                reply(w, on.map_or_else(|| Ok(self.scope.load()?.clipboard), set)).await
            }
            Local::Files { on } => {
                let set = |on: bool| {
                    if self.scope == Scope::System || cfg!(not(any(windows, target_os = "macos"))) {
                        bail!("only a person's own instance on Windows or a Mac can show them");
                    }
                    #[cfg(any(windows, target_os = "macos"))]
                    if on {
                        crate::explorer::check_system()?;
                    }
                    self.change(|c| Ok(std::mem::replace(&mut c.files, on))).map(|_| on)
                };
                reply(w, on.map_or_else(|| Ok(self.scope.load()?.files), set)).await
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
        self.person.forget(id);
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
        Ok(Status { name: config.name, mode: config.mode, clipboard: config.clipboard, machines })
    }

    pub async fn find(self: &Arc<Self>, name: &str) -> Result<Found> {
        let (mut stream, _, at) = self.open(name, None, PATIENCE).await?;
        let began = Instant::now();
        let asked = async {
            send_json(&mut stream.w, &Request::Info).await?;
            answer(&mut stream.r).await
        };
        let info = timeout(ANSWER_TIMEOUT, asked).await.context("no answer")??;
        Ok(Found { info, address: at.to_string(), rtt_ms: began.elapsed().as_secs_f64() * 1000.0 })
    }
}

/// This side of a stream to another machine. It looks for the next connection when one breaks.
struct Calling {
    node: Arc<Node>,
    machine: String,
    peer: Peer,
    stream: u64,
    copy: Option<String>,
    patience: Duration,
    /// Where the connection goes, and whether that is the cable.
    at: SocketAddr,
    on_cable: bool,
    first: Option<Joint>,
    better: Option<(Stream, SocketAddr)>,
    /// Whether a copy may leave the cable, once the person was asked.
    network: Option<bool>,
}

impl Calling {
    /// Says which stream a connection is for. Returns what the other side has of it, or why it refused.
    async fn greet(&mut self, connection: &mut Stream, got: Option<u64>) -> Result<Result<u64>> {
        let hello = Hello { stream: self.stream, got, hosts: own_hosts(self.node.listen)? };
        send_json(&mut connection.w, &hello).await?;
        let answered: Result<Welcome, String> = timeout(ANSWER_TIMEOUT, recv_json(&mut connection.r)).await??;
        Ok(answered.map_err(anyhow::Error::msg).map(|welcome| {
            self.node.learn(self.peer.id, welcome.hosts);
            welcome.got
        }))
    }

    /// Asks whether a copy may leave the cable, unless the cable comes back first.
    async fn ask(&mut self, program: &mut Program) {
        let what = self.copy.as_deref().unwrap_or_default();
        tokio::select! {
            yes = self.node.person.allows_network(self.peer.id, &self.machine, what) => self.network = Some(yes),
            found = self.node.find_on_cable(&self.peer) => self.better = Some(found),
            () = program.leaves() => {}
        }
    }
}

impl line::Source for Calling {
    async fn next(&mut self, got: u64, program: &mut Program) -> Option<Joint> {
        if self.first.is_some() {
            return self.first.take();
        }
        let lost = Instant::now();
        loop {
            let asks = self.copy.is_some() && self.on_cable && self.network != Some(true);
            // Telling the other side would send what is left of the copy over a network nobody agreed to.
            if asks && program.has_left() {
                return None;
            }
            let found = match self.better.take() {
                Some(found) => Some(found),
                None if self.network == Some(false) => {
                    timeout(ANSWER_TIMEOUT, self.node.find_on_cable(&self.peer)).await.ok()
                }
                None => self.node.dial(&self.peer).await.ok(),
            };
            if let Some((mut connection, at)) = found {
                if asks && !is_cable(at) {
                    self.ask(program).await;
                    continue; // by now, the connection at hand is too old to use
                }
                match self.greet(&mut connection, Some(got)).await {
                    Ok(Ok(theirs)) => {
                        if at != self.at {
                            self.node.scope.log(&format!("{}  goes on via {at}", self.machine));
                        }
                        (self.at, self.on_cable) = (at, is_cable(at));
                        self.network = self.network.filter(|yes| *yes);
                        return Some((connection, theirs));
                    }
                    Ok(Err(_)) => return None,
                    Err(_) => {}
                }
            }
            if lost.elapsed() > self.patience {
                return None;
            }
            sleep(SECOND).await;
        }
    }

    async fn better(&mut self) {
        if self.on_cable {
            while has_cable() {
                sleep(SECOND).await;
            }
        } else {
            self.better = Some(self.node.find_on_cable(&self.peer).await);
        }
    }
}

/// The other side of such a stream: it waits for the caller to come back.
struct Answering {
    node: Arc<Node>,
    key: (Id, u64),
    connections: mpsc::Receiver<Joint>,
    next: Option<Joint>,
}

impl line::Source for Answering {
    async fn next(&mut self, got: u64, _: &mut Program) -> Option<Joint> {
        loop {
            let (mut connection, theirs) = match self.next.take() {
                Some(next) => next,
                None => timeout(PATIENCE, self.connections.recv()).await.ok()??,
            };
            let welcome = own_hosts(self.node.listen).map(|hosts| Welcome { got, hosts });
            if reply(&mut connection.w, welcome).await.is_ok() {
                return Some((connection, theirs));
            }
        }
    }

    async fn better(&mut self) {
        self.next = self.connections.recv().await;
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.node.streams.lock().unwrap().remove(&self.key);
    }
}

fn unknown(machine: &str) -> String {
    format!("no machine called `{machine}`")
}

async fn changed(changes: &mut broadcast::Receiver<Id>, id: Id) {
    // Missing some of many changes counts as one, to be safe.
    while changes.recv().await.is_ok_and(|other| other != id) {}
}

pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Works for a caller that sends nothing more, and stops when it goes away.
async fn while_awaited<T>(r: &mut Reader, work: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        done = work => Ok(done),
        _ = recv(r) => bail!("the caller went away"),
    }
}

/// Takes as long for a wrong secret as for the right one.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |all, (x, y)| all | (x ^ y)) == 0
}

/// Fails only when nobody reads `to` any more.
async fn relay(from: &mut Reader, to: &mut Writer) -> Result<()> {
    let mut buf = vec![0; 256 << 10];
    loop {
        let n = from.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            let _ = to.shutdown().await;
            return Ok(());
        }
        to.write_all(&buf[..n]).await?;
        to.flush().await?;
    }
}

pub async fn connect(host: &str, port: u16, stream: &mut Stream) -> Result<()> {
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
    let mut up = pin!(up);
    {
        let mut down = pin!(down);
        tokio::select! {
            sent = &mut up => {
                sent?;
                return down.await;
            }
            received = &mut down => received?,
        }
    }
    // A program that keeps its side open must not hide that the other machine left.
    while_awaited(r, up).await?
}

/// The request in one line for the log and the person, without the content of files.
fn describe(request: &Request) -> String {
    let command = |run: &Run| {
        let folder = run.cwd.iter().map(|folder| format!("in {folder} "));
        let shell = match &run.command {
            Command::Shell { shell: Some(shell), .. } => format!("with {shell} "),
            _ => String::new(),
        };
        format!("{}{shell}{}", folder.collect::<String>(), run.command)
    };
    let text = match request {
        Request::Run(run) => format!("run {}", command(run)),
        Request::Start(run) => format!("start {}", command(run)),
        Request::Write { path, .. } => format!("write {path}"),
        Request::Edit { path, .. } => format!("edit {path}"),
        Request::Put { path, name } => format!("copy to {path}: {name}"),
        Request::Get { path } => format!("copy {path} from here"),
        Request::Terminal { .. } => "open a terminal".into(),
        Request::Connect { host, port } => format!("connect to {host}:{port}"),
        Request::Read { path, .. } => format!("read {path}"),
        Request::List { path } => format!("list {path}"),
        Request::Sync { path, .. } => format!("keep {path} like a folder of its own, and remove there what it removes"),
        Request::Search { path, text, name } => {
            let what: Vec<_> = [text, name].into_iter().flatten().map(String::as_str).collect();
            format!("search {path} for {}", what.join(" in "))
        }
        Request::Listen { port, .. } => format!("listen on port {port} here, and answer from its side"),
        Request::Clipboard { .. } => "put what it copied on the clipboard".into(),
        Request::Drive { .. } => "look at the files here".into(),
        other => format!("{other:?}").to_lowercase(),
    };
    one_line(&text)
}

/// For the log and the person.
pub fn one_line(text: &str) -> String {
    // Nothing may hide what it does: not a new line, a gap, a character that turns the text around, or length.
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let hides = |c: char| {
        c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
    };
    let text = lines.join(" \u{21b5} ").replace(hides, " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let letters: Vec<char> = text.chars().collect();
    match letters.len() {
        ..=600 => text,
        n => {
            let (start, end) = (String::from_iter(&letters[..300]), String::from_iter(&letters[n - 300..]));
            format!("{start} [... {} characters not shown ...] {end}", n - 600)
        }
    }
}
