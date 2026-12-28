//! Running commands for other machines: attached, in a terminal, or as jobs that outlive the connection.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command as Process},
    sync::{mpsc, watch},
    task::block_in_place,
    time::timeout,
};

use crate::{
    config::{expand, home},
    files::whole_characters,
    net::Id,
    wire::{Command, Exit, JobInfo, Kind, Output, Resize, Run, Stream, Writer, recv, reply, send, send_json},
};

const CHUNK: usize = 64 << 10;
/// Frames of input to hold for a command that does not read it. Only by reading on is a caller who leaves noticed.
const INPUT_QUEUE: usize = 512;
const JOB_MEMORY: usize = 4 << 20;
const JOBS_KEPT: usize = 100;
/// How long to wait for more output after a command ends, while something it started still holds the pipe.
const DRAIN: Duration = Duration::from_millis(500);
/// How long a stopped job on a Mac or Linux gets to tidy up.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(3);

fn process(command: &Command) -> Result<Process> {
    let (line, shell) = match command {
        Command::Exec { args } => {
            let (program, args) = args.split_first().context("no command given")?;
            let mut process = Process::new(program);
            process.args(args);
            return Ok(process);
        }
        Command::Shell { line, shell } => (line, shell.clone().unwrap_or_else(default_shell)),
    };
    let name = shell.rsplit(['/', '\\']).next().unwrap_or(&shell).trim_end_matches(".exe").to_lowercase();
    let mut process = Process::new(&shell);
    match name.as_str() {
        #[cfg(windows)]
        "cmd" => {
            process.raw_arg(format!("/d /s /c \"{line}\""));
        }
        "pwsh" | "powershell" => {
            let script = format!(
                "[Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new()\n\
                 $ProgressPreference = 'SilentlyContinue'\n{line}\n\
                 if ($?) {{ exit 0 }} elseif ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }}"
            );
            process.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &script]);
        }
        "bash" | "zsh" | "sh" | "fish" | "dash" | "ksh" => {
            // Plain `bash` on Windows is WSL's, which sees another file system.
            let git = Path::new(r"C:\Program Files\Git\bin\bash.exe");
            if cfg!(windows) && shell == "bash" && git.exists() {
                process = Process::new(git);
            }
            process.args(["-lc", line]);
        }
        _ => bail!("unknown shell `{shell}`"),
    }
    Ok(process)
}

#[cfg(windows)]
fn default_shell() -> String {
    let folders = std::env::var_os("PATH").unwrap_or_default();
    let installed = std::env::split_paths(&folders).map(|d| d.join("pwsh.exe")).find(|p| p.exists());
    installed.map_or("powershell".into(), |p| p.to_string_lossy().into_owned())
}

#[cfg(unix)]
fn default_shell() -> String {
    std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into())
}

/// Where the person's own terminal finds programs. Services on a Mac only get the system's folders.
#[cfg(unix)]
static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Can take seconds, or for ever if a start-up file of the shell waits for something, so nothing waits for this.
#[cfg(unix)]
pub fn learn_path() {
    let mut shell = std::process::Command::new(default_shell());
    let asked = shell.args(["-ilc", "printf '\\n<%s>' \"$PATH\""]).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let output = asked.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    if let Some(path) = output.rsplit("\n<").next().and_then(|p| p.strip_suffix('>')).filter(|p| p.contains('/')) {
        let _ = PATH.set(path.into());
    }
}

fn spawn(run: &Run) -> Result<(Child, Tree)> {
    let mut process = process(&run.command)?;
    let folder = run.cwd.as_deref().map_or_else(home, expand)?;
    // Checked here, because the system's own error would name the program instead.
    // It can be on a drive that this reach carries itself.
    if !block_in_place(|| folder.is_dir()) {
        bail!("there is no folder {}", folder.display());
    }
    process.current_dir(folder).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        process.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }
    #[cfg(unix)]
    process.envs(PATH.get().map(|path| ("PATH", path))).process_group(0);
    let started = block_in_place(|| process.spawn());
    let mut child =
        started.with_context(|| format!("cannot start {}", process.as_std().get_program().to_string_lossy()))?;
    match Tree::of(&child) {
        Ok(tree) => Ok((child, tree)),
        Err(e) => {
            let _ = child.start_kill();
            Err(e)
        }
    }
}

/// A process and everything it started, so that stopping it leaves nothing behind.
struct Tree(#[cfg(windows)] std::os::windows::io::OwnedHandle, i32);

#[cfg(windows)]
#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtResumeProcess(process: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
impl Tree {
    /// Takes a suspended process, so that nothing it starts can be missed.
    fn of(child: &Child) -> Result<Tree> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        let (process, id) = child.raw_handle().zip(child.id()).context("the command ended at once")?;
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let job = OwnedHandle::from_raw_handle(job);
            if AssignProcessToJobObject(job.as_raw_handle(), process) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if NtResumeProcess(process) < 0 {
                bail!("the command could not be started");
            }
            Ok(Tree(job, id as i32))
        }
    }

    fn kill(&self) {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        use windows_sys::Win32::System::{JobObjects::TerminateJobObject, Threading::CREATE_NO_WINDOW};
        // What PowerShell from the Microsoft Store starts is not in the job, so it is found by its parent.
        let mut by_parent = std::process::Command::new("taskkill");
        let _ = by_parent.args(["/t", "/f", "/pid", &self.1.to_string()]).creation_flags(CREATE_NO_WINDOW).output();
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }
}

#[cfg(unix)]
impl Tree {
    fn of(child: &Child) -> Result<Tree> {
        Ok(Tree(child.id().context("the command ended at once")? as i32))
    }

    fn kill(&self) {
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

/// Stops something when the work with it breaks off, however that happens.
pub struct Stop<F: FnMut()>(pub Option<F>);

impl<F: FnMut()> Drop for Stop<F> {
    fn drop(&mut self) {
        if let Some(stop) = &mut self.0 {
            stop();
        }
    }
}

type Chunks = mpsc::Sender<(Kind, Vec<u8>)>;

fn pump(mut from: impl AsyncRead + Unpin + Send + 'static, kind: Kind, to: Chunks) {
    tokio::spawn(async move {
        let mut buf = vec![0; CHUNK];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            if to.send((kind, buf[..n].to_vec())).await.is_err() {
                break;
            }
        }
    });
}

enum Sink<'a> {
    Caller(&'a mut Writer),
    Job(&'a Job),
}

impl Sink<'_> {
    async fn put(&mut self, (kind, data): (Kind, Vec<u8>)) -> Result<()> {
        match self {
            Sink::Caller(w) => {
                send(w, kind, &data).await?;
                w.flush().await?;
            }
            Sink::Job(job) => job.output.lock().unwrap().push(&data),
        }
        Ok(())
    }
}

async fn follow(child: &mut Child, mut sink: Sink<'_>) -> Result<i32> {
    let (tx, mut rx) = mpsc::channel(16);
    pump(child.stdout.take().context("no output")?, Kind::Data, tx.clone());
    pump(child.stderr.take().context("no output")?, Kind::Stderr, tx);
    let status = loop {
        tokio::select! {
            Some(chunk) = rx.recv() => sink.put(chunk).await?,
            status = child.wait() => break status?,
        }
    };
    while let Ok(Some(chunk)) = timeout(DRAIN, rx.recv()).await {
        sink.put(chunk).await?;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Ok(128 + signal);
    }
    Ok(status.code().unwrap_or(-1))
}

pub async fn attached(run: Run, Stream { r, w }: &mut Stream) -> Result<()> {
    let started = spawn(&run).map(|(child, tree)| (child, Stop(Some(move || tree.kill()))));
    reply(w, started.as_ref().map(drop)).await?;
    let (mut child, mut stop) = started?;
    let mut stdin = child.stdin.take();
    let (queue, mut input) = mpsc::channel(INPUT_QUEUE);
    let reading = async {
        while let Ok(Some(frame)) = recv(r).await {
            let _ = queue.send(frame).await;
        }
    };
    let feeding = async {
        while let Some((kind, data)) = input.recv().await {
            if kind == Kind::Eof {
                stdin = None;
            } else if let Some(to) = &mut stdin
                && to.write_all(&data).await.is_err()
            {
                stdin = None;
            }
        }
    };
    let code = tokio::select! {
        code = follow(&mut child, Sink::Caller(w)) => code?,
        () = reading => bail!("the caller went away"),
        () = feeding => bail!("the caller went away"),
    };
    stop.0 = None;
    send_json(w, &Exit { code }).await
}

struct Job {
    owner: Id,
    command: String,
    began: Instant,
    output: Mutex<Tail>,
    exit: watch::Sender<Option<i32>>,
    tree: Tree,
}

impl Job {
    async fn ended(&self, within: Duration) -> Option<i32> {
        let _ = timeout(within, self.exit.subscribe().wait_for(Option::is_some)).await;
        *self.exit.borrow()
    }
}

#[derive(Default)]
struct Tail {
    data: VecDeque<u8>,
    end: u64,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        self.data.extend(data);
        self.end += data.len() as u64;
        self.data.drain(..self.data.len().saturating_sub(JOB_MEMORY));
    }

    fn read(&self, from: u64, exit: Option<i32>) -> Output {
        let start = self.end - self.data.len() as u64;
        let at = from.clamp(start, self.end);
        let mut bytes: Vec<u8> = self.data.iter().skip((at - start) as usize).take(1 << 20).copied().collect();
        if exit.is_none() || at + (bytes.len() as u64) < self.end {
            bytes.truncate(whole_characters(&bytes));
        }
        let next = at + bytes.len() as u64;
        Output {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            next,
            lost: at.saturating_sub(from),
            exit: exit.filter(|_| next == self.end),
        }
    }
}

#[derive(Default)]
pub struct Jobs(Mutex<(u64, BTreeMap<u64, Arc<Job>>)>);

impl Jobs {
    pub fn start(&self, owner: Id, run: Run) -> Result<u64> {
        let (mut child, tree) = spawn(&run)?;
        drop(child.stdin.take());
        let job = Arc::new(Job {
            owner,
            command: run.command.to_string(),
            began: Instant::now(),
            output: Mutex::default(),
            exit: watch::Sender::new(None),
            tree,
        });
        let (last, jobs) = &mut *self.0.lock().unwrap();
        *last += 1;
        jobs.insert(*last, job.clone());
        while jobs.len() > JOBS_KEPT
            && let Some(id) = jobs.iter().find(|(_, j)| j.exit.borrow().is_some()).map(|(id, _)| *id)
        {
            jobs.remove(&id);
        }
        tokio::spawn(async move {
            let code = follow(&mut child, Sink::Job(&job)).await.unwrap_or(-1);
            job.exit.send_replace(Some(code));
        });
        Ok(*last)
    }

    fn get(&self, owner: Id, id: u64) -> Result<Arc<Job>> {
        let jobs = self.0.lock().unwrap();
        jobs.1.get(&id).filter(|j| j.owner == owner).cloned().with_context(|| format!("there is no job {id}"))
    }

    pub fn list(&self, owner: Id) -> Vec<JobInfo> {
        let jobs = self.0.lock().unwrap();
        let mine = jobs.1.iter().filter(|(_, j)| j.owner == owner);
        mine.map(|(id, j)| JobInfo {
            job: *id,
            command: j.command.clone(),
            seconds: j.began.elapsed().as_secs(),
            exit: *j.exit.borrow(),
        })
        .collect()
    }

    pub async fn output(&self, owner: Id, id: u64, from: u64, wait: Duration) -> Result<Output> {
        let job = self.get(owner, id)?;
        let exit = job.ended(wait).await;
        Ok(job.output.lock().unwrap().read(from, exit))
    }

    pub fn kill(&self, owner: Id, id: u64) -> Result<()> {
        self.get(owner, id).map(stop)
    }

    pub fn kill_all(&self, owner: Id) {
        self.0.lock().unwrap().1.values().filter(|j| j.owner == owner).cloned().for_each(stop);
    }
}

fn stop(job: Arc<Job>) {
    // What a finished job left running was meant to stay.
    if job.exit.borrow().is_some() {
        return;
    }
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            unsafe { libc::killpg(job.tree.0, libc::SIGTERM) };
            job.ended(GRACE).await;
        }
        job.tree.kill();
    });
}

pub async fn terminal(cols: u16, rows: u16, Stream { r, w }: &mut Stream) -> Result<()> {
    let size = |cols, rows| PtySize { cols, rows, pixel_width: 0, pixel_height: 0 };
    let open = || -> Result<_> {
        let pair = native_pty_system().openpty(size(cols, rows))?;
        let mut command = CommandBuilder::new(default_shell());
        #[cfg(unix)]
        command.arg("-l");
        command.env("TERM", "xterm-256color");
        command.cwd(home()?);
        let (output, input) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
        let child = pair.slave.spawn_command(command)?;
        let mut killer = child.clone_killer();
        Ok((child, Stop(Some(move || drop(killer.kill()))), output, input, pair.master))
    };
    let opened = open();
    reply(w, opened.as_ref().map(drop)).await?;
    let (mut child, mut stop, mut output, mut input, master) = opened?;
    let mut ended = tokio::task::spawn_blocking(move || child.wait());

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut buf = vec![0; CHUNK];
        while let Ok(n @ 1..) = output.read(&mut buf) {
            if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE);
    std::thread::spawn(move || {
        while let Some(data) = in_rx.blocking_recv() {
            if input.write_all(&data).and_then(|()| input.flush()).is_err() {
                break;
            }
        }
    });
    let caller = async move {
        while let Ok(Some((kind, data))) = recv(r).await {
            if kind == Kind::Data {
                let _ = in_tx.send(data).await;
            } else if let Ok(Resize { cols, rows }) = serde_json::from_slice(&data) {
                let _ = master.resize(size(cols, rows));
            }
        }
    };
    tokio::pin!(caller);
    let status = loop {
        tokio::select! {
            Some(data) = out_rx.recv() => {
                send(w, Kind::Data, &data).await?;
                w.flush().await?;
            }
            status = &mut ended => break status??,
            () = &mut caller => bail!("the caller went away"),
        }
    };
    stop.0 = None;
    while let Ok(Some(data)) = timeout(DRAIN, out_rx.recv()).await {
        send(w, Kind::Data, &data).await?;
    }
    send_json(w, &Exit { code: status.exit_code() as i32 }).await
}
