mod client;
mod config;
mod files;
mod local;
mod net;
mod node;
mod run;
mod wire;

use std::io::{IsTerminal, Read, Write, stderr, stdin, stdout};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio::{io::AsyncWriteExt, sync::mpsc};

use config::Scope;
use wire::{Exit, Kind, Local, Request, Run, Stream, answer, recv, send};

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
    /// Copy files or folders: write the other side as machine:path
    Copy { from: String, to: String },
    /// Run in the foreground
    Serve,
}

fn main() {
    let cli = Cli::parse();
    let scope = if cli.system { Scope::System } else { Scope::User };
    let runtime = tokio::runtime::Runtime::new().expect("cannot start");
    match runtime.block_on(act(scope, cli.action)) {
        // Leaves at once, even if a thread still waits for keyboard input.
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("reach: {e:#}");
            std::process::exit(1);
        }
    }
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
        Action::Run { machine, folder, shell, mut command } => {
            let command = match command.len() {
                1 => wire::Command::Shell { line: command.remove(0), shell },
                _ if shell.is_some() => bail!("with --shell, give the command as one argument"),
                _ => wire::Command::Exec { args: command },
            };
            let run = Run { command, cwd: folder };
            return attach(local::open(scope, &machine, &Request::Run(run)).await?).await;
        }
        Action::Copy { from, to } => {
            let began = std::time::Instant::now();
            let copied = client::copy(scope, &from, &to).await?;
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
        Action::Serve => serve(scope).await?,
    }
    Ok(0)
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
    #[cfg(windows)]
    if scope == Scope::System && !scope.dir()?.exists() {
        bail!("first make the folder {}, readable only by administrators: the key goes there", scope.dir()?.display());
    }
    let result = async { local::serve(scope, node::Node::start(scope).await?).await }.await;
    result.inspect_err(|e| scope.log(&format!("{e:#}")))
}

/// Reads this process's input on its own thread, since that cannot be interrupted.
fn input() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut buf = vec![0; 64 << 10];
        while let Ok(n @ 1..) = stdin().lock().read(&mut buf) {
            if tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

/// How much of `text` to show now, so that a character cut off at its end stays whole in the next part.
fn whole_characters(text: &[u8]) -> usize {
    let last = text.utf8_chunks().last().map_or(&[][..], |chunk| chunk.invalid());
    let unfinished = std::str::from_utf8(last).is_err_and(|e| e.error_len().is_none());
    text.len() - if unfinished { last.len() } else { 0 }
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

async fn attach(Stream { mut r, mut w }: Stream) -> Result<i32> {
    answer::<()>(&mut r).await?;
    let mut input = input();
    tokio::spawn(async move {
        loop {
            let data = input.recv().await;
            let kind = if data.is_some() { Kind::Data } else { Kind::Eof };
            send(&mut w, kind, data.as_deref().unwrap_or_default()).await?;
            w.flush().await?;
            if kind == Kind::Eof {
                return anyhow::Ok(());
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
