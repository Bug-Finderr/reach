#[cfg(windows)]
mod cable;
mod client;
mod clipboard;
mod config;
mod drive;
#[cfg(any(windows, target_os = "macos"))]
mod explorer;
mod files;
mod install;
mod line;
mod local;
mod mcp;
mod net;
mod node;
mod person;
mod run;
mod screen;
mod search;
mod ui;
mod wire;

use std::io::{IsTerminal, Read, Write, stderr, stdin, stdout};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio::{io::AsyncWriteExt, sync::mpsc};

use config::{Mode, Scope};
use files::whole_characters;
use wire::{Exit, Kind, Local, Request, Resize, Run, Stream, answer, recv, send, send_json};

/// Let agents and people work across your machines, without sharing logins.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    /// Use this machine's system instance (needs an administrator)
    #[arg(long, global = true)]
    system: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Show the paired machines and what each side allows
    Status,
    /// Make a one-time code that lets another machine in
    Invite {
        /// What it may do here: view, user, admin (with --system) or your own groups
        #[arg(long = "as", value_delimiter = ',')]
        groups: Vec<String>,
    },
    /// Pair with the machine that made a code
    Join {
        code: String,
        /// What that machine may do here (default: nothing)
        #[arg(long, value_delimiter = ',')]
        allow: Vec<String>,
    },
    /// Change what a machine may do here (no groups: nothing)
    Allow { machine: String, groups: Vec<String> },
    /// Forget a machine and cut its connection
    Remove { machine: String },
    /// Give a machine another name here
    Rename { machine: String, to: String },
    /// Show or change when you are asked before another machine does something here
    Mode { mode: Option<Mode> },
    /// Run a command: one argument goes to the shell, several run as they are
    Run {
        machine: String,
        /// Folder to run in (default: home)
        #[arg(short, long)]
        folder: Option<String>,
        /// Shell to use instead of the usual one
        #[arg(short, long)]
        shell: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Open a terminal
    Shell { machine: String },
    /// Copy files or folders: write the other side as machine:path
    Copy { from: String, to: String },
    /// Keep a folder on another machine like one here, without what git ignores, until you press Ctrl+C
    Sync { from: String, to: String },
    /// Find files on another machine: write the folder as machine:path
    Search {
        place: String,
        /// Regular expression to look for in files
        text: Option<String>,
        /// Only files with a name like this, such as *.rs
        #[arg(short, long)]
        name: Option<String>,
    },
    /// Open a port here that leads to another machine, or the other way round with --reverse
    Forward {
        machine: String,
        /// 3000, 8080:3000, or 8080:host:3000 (where it opens:where it leads)
        port: String,
        /// Open it there, and lead it here
        #[arg(short, long)]
        reverse: bool,
    },
    /// Show or change whether your other machines show up in File Explorer or Finder here
    Files { state: Option<Switch> },
    /// Show or change whether what you copy can be pasted on your other machines, and the other way round
    Clipboard { state: Option<Switch> },
    /// Use a screen: list the tools, or call one with JSON arguments
    Screen {
        machine: String,
        tool: Option<String>,
        #[arg(default_value = "{}")]
        arguments: String,
        /// Save a returned picture here
        #[arg(short, long)]
        out: Option<String>,
    },
    /// Serve these tools to an agent over MCP
    Mcp,
    /// Run in the foreground
    Serve,
    /// Install or update reach here, and keep it running (needs an administrator)
    Install,
    /// Stop reach and take it off this machine (needs an administrator)
    Uninstall,
    #[cfg(any(windows, target_os = "macos"))]
    #[command(hide = true)]
    Glow,
    /// Give the Mac's USB port its usual Windows driver back
    #[cfg(windows)]
    #[command(hide = true)]
    ReleaseCable,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

fn main() {
    let cli = Cli::parse();
    let scope = if cli.system { Scope::System } else { Scope::User };
    let runtime = tokio::runtime::Runtime::new().expect("cannot start");
    let code = runtime.block_on(act(scope, cli.action)).unwrap_or_else(|e| {
        eprintln!("reach: {e:#}");
        1
    });
    // A stopped copy still has to remove its unfinished files.
    runtime.shutdown_timeout(5 * node::SECOND);
    // Leaves at once, even if a thread still waits for keyboard input.
    std::process::exit(code)
}

async fn act(scope: Scope, action: Action) -> Result<i32> {
    match action {
        Action::Status => println!("{}", client::status(scope).await?),
        Action::Invite { groups } => {
            let groups = if groups.is_empty() { vec![scope.full().to_owned()] } else { groups };
            let level = groups.join(", ");
            let code: String = local::ask(scope, &Local::Invite { groups }).await?;
            println!("reach join {code}");
            eprintln!(
                "\nRun that on the other machine within 10 minutes. It works once, and gives `{level}` access here."
            );
            eprintln!("Add `--allow user` to it to let this machine in there as well.");
        }
        Action::Join { code, allow } => {
            let (name, given): (String, Vec<String>) = local::ask(scope, &Local::Join { code, groups: allow }).await?;
            println!("Paired with {name}. You have `{}` access there.", given.join(", "));
        }
        Action::Allow { machine, groups } => local::ask(scope, &Local::Allow { machine, groups }).await?,
        Action::Remove { machine } => local::ask(scope, &Local::Remove { machine }).await?,
        Action::Rename { machine, to } => {
            println!("{}", local::ask::<String>(scope, &Local::Rename { machine, to }).await?);
        }
        Action::Mode { mode } => {
            let mode: Mode = local::ask(scope, &Local::Mode { mode }).await?;
            println!("{mode}");
        }
        Action::Run { machine, folder, shell, mut command } => {
            let command = match command.len() {
                1 => wire::Command::Shell { line: command.remove(0), shell },
                _ if shell.is_some() => bail!("with --shell, give the command as one argument"),
                _ => wire::Command::Exec { args: command },
            };
            let run = Run { command, cwd: folder };
            return attach(local::open(scope, &machine, &Request::Run(run)).await?, None).await;
        }
        Action::Shell { machine } => {
            let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
            let stream = local::open(scope, &machine, &Request::Terminal { cols, rows }).await?;
            return attach(stream, Some((cols, rows))).await;
        }
        Action::Copy { from, to } => {
            let began = std::time::Instant::now();
            let copied = tokio::select! {
                copied = client::copy(scope, &from, &to) => copied?,
                _ = tokio::signal::ctrl_c() => bail!("stopped"),
            };
            for problem in &copied.problems {
                eprintln!("problem: {problem}");
            }
            let seconds = began.elapsed().as_secs_f64();
            println!(
                "{} in {seconds:.1} s ({:.1} MB/s)",
                client::summary(&copied),
                copied.bytes as f64 / 1e6 / seconds
            );
            return Ok(i32::from(!copied.problems.is_empty()));
        }
        Action::Sync { from, to } => {
            let mut shown = None;
            let show = |copied: wire::Copied| {
                if copied.files + copied.removed > 0 || shown.is_none() {
                    println!("{}", client::summary(&copied));
                }
                if shown.as_ref() != Some(&copied.problems) {
                    copied.problems.iter().for_each(|problem| eprintln!("problem: {problem}"));
                }
                shown = Some(copied.problems);
            };
            client::Mirror::open(scope, &from, &to).await?.follow(show).await?;
        }
        Action::Search { place, text, name } => {
            let (machine, path) = client::split(&place).context("write the folder as machine:path")?;
            let search = Request::Search { path: path.into(), text, name };
            println!("{}", client::ask::<String>(scope, machine, &search).await?);
        }
        Action::Clipboard { state } => {
            let on: bool = local::ask(scope, &Local::Clipboard { on: state.map(|s| s == Switch::On) }).await?;
            println!("{}", if on { "on" } else { "off" });
        }
        Action::Files { state } => {
            let on: bool = local::ask(scope, &Local::Files { on: state.map(|s| s == Switch::On) }).await?;
            println!("{}", if on { "on" } else { "off" });
        }
        Action::Forward { machine, port, reverse } => {
            let parts: Vec<&str> = port.split(':').collect();
            let (local, host, remote) = match parts[..] {
                [port] => (None, "127.0.0.1", port),
                [local, port] => (Some(local), "127.0.0.1", port),
                [local, host, port] => (Some(local), host, port),
                _ => bail!("write the port as 3000, 8080:3000 or 8080:host:3000"),
            };
            let local = local.map(str::parse).transpose()?;
            let (remote, name) = (remote.parse()?, machine.clone());
            if reverse {
                let (at, ended) = client::offer(scope, name, host.into(), remote, local).await?;
                println!("127.0.0.1:{at} on {machine} reaches {host}:{remote} from here. Press Ctrl+C to stop.");
                ended.await??;
            } else {
                let (at, ended) = client::forward(scope, name, host.into(), remote, local).await?;
                println!("127.0.0.1:{at} reaches {host}:{remote} from {machine}. Press Ctrl+C to stop.");
                ended.await??;
            }
        }
        Action::Screen { machine, tool, arguments, out } => {
            let arguments = serde_json::from_str(&arguments).context("the arguments are not JSON")?;
            let mut cua = screen::Cua::open(local::open(scope, &machine, &Request::Screen).await?).await?;
            let result = cua.call(tool.as_deref(), arguments).await?;
            let mut saved = false;
            for part in result["content"].as_array().into_iter().flatten() {
                match (part["data"].as_str(), &out) {
                    (Some(picture), Some(out)) => {
                        std::fs::write(out, data_encoding::BASE64.decode(picture.as_bytes())?)?;
                        println!("saved {out}");
                        saved = true;
                    }
                    (Some(_), None) => println!("[a picture: save it with --out]"),
                    (None, _) => println!("{}", part["text"].as_str().unwrap_or_default()),
                }
            }
            if out.is_some() && !saved {
                bail!("no picture came back");
            }
            return Ok(i32::from(result["isError"] == true));
        }
        Action::Mcp => mcp::serve(scope).await?,
        Action::Serve => serve(scope).await?,
        Action::Install => install::install()?,
        Action::Uninstall => {
            // What the system here remembers of the drives would stay otherwise.
            #[cfg(any(windows, target_os = "macos"))]
            {
                let off = local::ask::<bool>(Scope::User, &Local::Files { on: Some(false) }).await;
                // A file from root would lock the person out.
                if off.is_err()
                    && (cfg!(windows) || !elevated())
                    && let Ok(mut config) = Scope::User.load()
                {
                    config.files = false;
                    let _ = Scope::User.save(&config);
                }
                explorer::hide_all(Scope::User).await;
            }
            install::uninstall()?;
        }
        #[cfg(any(windows, target_os = "macos"))]
        Action::Glow => ui::glow()?,
        #[cfg(windows)]
        Action::ReleaseCable => cable::release(&scope.dir()?)?,
    }
    Ok(0)
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn elevated() -> bool {
    #[cfg(unix)]
    return unsafe { libc::geteuid() } == 0;
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Security::{GetTokenInformation, TokenElevationType, TokenElevationTypeFull};
        let (mut kind, mut size) = (0, 0);
        // -4 is this process's own token. Without UAC there is only one kind of token, and this is not `Full`.
        let asked = GetTokenInformation(-4isize as _, TokenElevationType, (&raw mut kind).cast(), 4, &mut size);
        asked == 0 || kind == TokenElevationTypeFull
    }
}

async fn serve(scope: Scope) -> Result<()> {
    if scope == Scope::User && elevated() {
        bail!(
            "this would give `user` access an administrator's power: start it from a normal terminal, or use --system"
        );
    }
    #[cfg(unix)]
    if scope == Scope::User {
        std::thread::spawn(run::learn_path);
    }
    // Task Scheduler starts the user's one below normal, whatever the priority in windows.ps1.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass};
        SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
    }
    #[cfg(windows)]
    if scope == Scope::System && !scope.dir()?.exists() {
        bail!("use `reach install` first: it makes a folder for the key that only administrators can read");
    }
    #[cfg(windows)]
    if scope == Scope::System && scope.load()?.cable {
        std::thread::spawn(move || cable::run(scope));
    }
    let result = async { local::serve(scope, node::Node::start(scope).await?).await }.await;
    result.inspect_err(|e| scope.log(&format!("{e:#}")))
}

/// Reads this process's input on its own thread, since that cannot be interrupted.
fn input(raw: bool) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut buf = vec![0; 64 << 10];
        while let Ok(n) = stdin().lock().read(&mut buf) {
            let data = match n {
                // Rust takes Ctrl+Z in a Windows console for the end of the input.
                0 if raw && cfg!(windows) => b"\x1a",
                0 => break,
                n => &buf[..n],
            };
            if tx.blocking_send(data.to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

/// `held` keeps the start of a character whose end is still on its way.
fn print(mut out: impl Write + IsTerminal, held: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    // Rust refuses to write anything but valid text to a Windows console.
    if cfg!(windows) && out.is_terminal() {
        held.extend(data);
        let rest = held.split_off(whole_characters(held));
        out.write_all(String::from_utf8_lossy(held).as_bytes())?;
        *held = rest;
    } else {
        out.write_all(data)?;
    }
    Ok(out.flush()?)
}

/// With a size it is a terminal, else a command.
async fn attach(Stream { mut r, mut w }: Stream, mut size: Option<(u16, u16)>) -> Result<i32> {
    answer::<()>(&mut r).await?;
    let raw = if size.is_some() && stdin().is_terminal() { Some(RawMode::on()?) } else { None };
    let mut input = input(raw.is_some());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(300));
        loop {
            tokio::select! {
                data = input.recv() => {
                    let kind = if data.is_some() { Kind::Data } else { Kind::Eof };
                    send(&mut w, kind, data.as_deref().unwrap_or_default()).await?;
                    w.flush().await?;
                    if kind == Kind::Eof {
                        return anyhow::Ok(());
                    }
                }
                _ = tick.tick(), if size.is_some() => {
                    let now = crossterm::terminal::size().ok();
                    if let Some((cols, rows)) = now.filter(|_| now != size) {
                        size = now;
                        send_json(&mut w, &Resize { cols, rows }).await?;
                    }
                }
            }
        }
    });
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        match recv(&mut r).await?.context("lost the connection")? {
            (Kind::Data, data) => print(stdout().lock(), &mut out, &data)?,
            (Kind::Stderr, data) => print(stderr().lock(), &mut err, &data)?,
            (Kind::Json, data) => return Ok(serde_json::from_slice::<Exit>(&data)?.code),
            (kind, _) => bail!("unexpected {kind:?} message"),
        }
    }
}

/// Passes keys on as they are typed, until it is dropped.
struct RawMode {
    #[cfg(windows)]
    before: [(windows_sys::Win32::Foundation::HANDLE, u32); 2],
}

impl RawMode {
    #[cfg(unix)]
    fn on() -> Result<RawMode> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(RawMode {})
    }

    #[cfg(windows)]
    fn on() -> Result<RawMode> {
        use windows_sys::Win32::System::Console::*;
        let before = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE].map(|which| unsafe {
            let (handle, mut mode) = (GetStdHandle(which), 0);
            GetConsoleMode(handle, &mut mode);
            (handle, mode)
        });
        let [(input, keys), (output, shown)] = before;
        let raw = keys & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
        unsafe {
            // Arrow keys, colours and the like are escape codes on the other side.
            SetConsoleMode(input, raw | ENABLE_VIRTUAL_TERMINAL_INPUT);
            SetConsoleMode(output, shown | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
        Ok(RawMode { before })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = crossterm::terminal::disable_raw_mode();
        #[cfg(windows)]
        for (handle, mode) in self.before {
            unsafe { windows_sys::Win32::System::Console::SetConsoleMode(handle, mode) };
        }
    }
}
