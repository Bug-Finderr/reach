//! What the command line and the MCP server do on other machines.

use std::{fmt::Write, path::PathBuf};

use anyhow::{Error, Result, bail};
use notify::{RecursiveMode, Watcher};
use same_file::Handle;
use serde::de::DeserializeOwned;
use tokio::{
    net::TcpStream,
    sync::mpsc,
    task::JoinHandle,
    time::{Duration, Instant, sleep, timeout},
};

use crate::{
    config::{Scope, expand},
    files,
    local::{self, open},
    net::{self, listen_here},
    node::{SECOND, pipe_tcp},
    wire::{Copied, Found, Info, Local, Request, Status, Stream, answer},
};

pub async fn ask<T: DeserializeOwned>(scope: Scope, machine: &str, request: &Request) -> Result<T> {
    answer(&mut open(scope, machine, request).await?.r).await
}

pub async fn read(scope: Scope, machine: &str, path: &str, from: u64, max: u64) -> Result<(Vec<u8>, u64)> {
    let mut stream = open(scope, machine, &Request::Read { path: path.into(), from, max }).await?;
    let size = answer(&mut stream.r).await?;
    Ok((files::recv_data(&mut stream.r, files::MAX_TEXT).await?, size))
}

pub async fn write(scope: Scope, machine: &str, path: &str, data: &[u8], append: bool) -> Result<()> {
    let mut stream = open(scope, machine, &Request::Write { path: path.into(), append }).await?;
    let _ = files::send_data(&mut stream.w, data).await; // as in `open`
    answer(&mut stream.r).await
}

/// `machine:path`, or None for a path on this machine. A single letter before the colon is a Windows drive.
pub fn split(place: &str) -> Option<(&str, &str)> {
    let (machine, path) = place.split_once(':')?;
    (machine.len() > 1 && !machine.contains(['/', '\\', '.'])).then_some((machine, path))
}

fn name_of(path: &str) -> Result<String> {
    let name = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." || name == "~" || name.ends_with(':') {
        bail!("name the file or folder to copy, not `{path}`");
    }
    Ok(name.into())
}

fn here(path: &str) -> Result<PathBuf> {
    if path.starts_with('~') { expand(path) } else { Ok(std::path::absolute(path)?) }
}

pub async fn copy(scope: Scope, from: &str, to: &str) -> Result<Copied> {
    match (split(from), split(to)) {
        (None, Some((machine, path))) => {
            let from = here(from)?;
            let name = name_of(&from.to_string_lossy())?;
            let mut stream = open(scope, machine, &Request::Put { path: path.into(), name }).await?;
            answer::<()>(&mut stream.r).await?;
            files::send_tree(from, true, &mut stream.r, &mut stream.w).await
        }
        (Some((machine, path)), None) => {
            let name = name_of(path)?;
            let place = files::place(here(to)?, to.ends_with(['/', '\\']), &name)?;
            let mut stream = open(scope, machine, &Request::Get { path: path.into() }).await?;
            answer::<()>(&mut stream.r).await?;
            files::recv_tree(place, true, &mut stream.r, &mut stream.w).await
        }
        (Some(_), Some(_)) => bail!("one side must be on this machine"),
        (None, None) => bail!("one side must be on another machine, like `mac:~/Downloads`"),
    }
}

pub async fn forward(scope: Scope, machine: String, host: String, port: u16, local: Option<u16>) -> Result<u16> {
    let listener = listen_here(local.unwrap_or(port), local.is_some()).await?;
    let at = listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                sleep(Duration::from_millis(100)).await;
                continue;
            };
            let (machine, host) = (machine.clone(), host.clone());
            tokio::spawn(async move {
                let joined = async {
                    let mut stream = open(scope, &machine, &Request::Connect { host, port }).await?;
                    answer::<()>(&mut stream.r).await?;
                    pipe_tcp(tcp, &mut stream).await
                };
                if let Err(e) = joined.await {
                    eprintln!("forward to {machine}: {e:#}");
                }
            });
        }
    });
    Ok(at)
}

/// Like `forward`, but the port opens there and leads here, until the task ends with what went wrong.
pub async fn offer(
    scope: Scope,
    machine: String,
    host: String,
    port: u16,
    there: Option<u16>,
) -> Result<(u16, JoinHandle<Error>)> {
    let group = u64::from_le_bytes(net::random()?);
    let listen = async move |port, exact| {
        let mut stream = open(scope, &machine, &Request::Listen { port, exact, group }).await?;
        let at: u16 = answer(&mut stream.r).await?;
        anyhow::Ok((stream, at))
    };
    let (mut waiting, at) = listen(there.unwrap_or(port), there.is_some()).await?;
    let task = tokio::spawn(async move {
        loop {
            // The next connection is waited for before this one is used: with none open, the port would close.
            let next = match answer::<()>(&mut waiting.r).await {
                Ok(()) => listen(at, true).await,
                Err(e) => Err(e),
            };
            let mut stream = match next {
                Ok((next, _)) => std::mem::replace(&mut waiting, next),
                Err(e) => return e,
            };
            let host = host.clone();
            tokio::spawn(async move {
                match TcpStream::connect((&*host, port)).await {
                    Ok(tcp) => drop(pipe_tcp(tcp, &mut stream).await),
                    Err(e) => eprintln!("{host}:{port}: {e}"),
                }
            });
        }
    });
    Ok((at, task))
}

/// A folder on another machine that is kept like one here, without what git ignores.
pub struct Mirror {
    from: PathBuf,
    stream: Stream,
}

impl Mirror {
    pub async fn open(scope: Scope, from: &str, to: &str) -> Result<Mirror> {
        let from = here(from)?;
        let (None, Some((machine, path))) = (split(&from.to_string_lossy()), split(to)) else {
            bail!("name a folder here first, and then the one on the other machine, like `mac:~/work/app`");
        };
        if !from.is_dir() {
            bail!("{} is not a folder", from.display());
        }
        if path.ends_with(['/', '\\']) {
            let name = name_of(&from.to_string_lossy())?;
            bail!("name the folder itself, without a slash at the end, like `{machine}:{path}{name}`");
        }
        // The other machine remembers it by this name.
        let name = from.canonicalize()?.to_string_lossy().into_owned();
        let mut stream = open(scope, machine, &Request::Sync { path: path.into(), from: name }).await?;
        answer::<()>(&mut stream.r).await?;
        Ok(Mirror { from, stream })
    }

    pub async fn update(&mut self) -> Result<Copied> {
        // A file in its place would replace the whole folder there.
        if !self.from.is_dir() {
            bail!("{} is not a folder any more", self.from.display());
        }
        files::send_tree(self.from.clone(), false, &mut self.stream.r, &mut self.stream.w).await
    }

    /// Updates it after each change, until something goes wrong.
    pub async fn follow(mut self, mut updated: impl FnMut(Copied)) -> Result<()> {
        let (tell, mut changes) = mpsc::channel(1);
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // On Linux, reading the files here counts as an event too.
            if event.is_ok_and(|event| !event.kind.is_access()) {
                let _ = tell.try_send(());
            }
        })?;
        let mut watched = None;
        loop {
            // A build can remove it for a while, and then it is another folder with the same name.
            let now = Handle::from_path(&self.from).ok().filter(|_| self.from.is_dir());
            if now.is_none() {
                sleep(SECOND).await;
                continue;
            }
            if now != watched {
                let _ = watcher.unwatch(&self.from);
                watcher.watch(&self.from, RecursiveMode::Recursive)?;
                watched = now;
            }
            let began = Instant::now();
            let copied = self.update().await?;
            // A file can be in use for a moment.
            let again = (!copied.problems.is_empty()).then(|| (began.elapsed() * 10).max(5 * SECOND));
            updated(copied);
            let began = Instant::now();
            while timeout(SECOND, changes.recv()).await.is_err()
                && again.is_none_or(|again| began.elapsed() < again)
                && Handle::from_path(&self.from).ok() == watched
            {}
            // A build or a checkout changes much at once.
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(2)
                && timeout(Duration::from_millis(200), changes.recv()).await.is_ok()
            {}
        }
    }
}

pub async fn status(scope: Scope) -> Result<String> {
    let status: Status = local::ask(scope, &Local::Status).await?;
    let mode = format!("{:?}", status.mode).to_lowercase();
    let clipboard = if status.clipboard { " It shares its clipboard." } else { "" };
    let mut shown = format!("This machine is {}, in {mode} mode.{clipboard}\n", status.name);
    if status.machines.is_empty() {
        shown += "No other machines yet. Pair one with `reach invite` there and `reach join` here.";
    }
    let list = |all: Vec<String>| if all.is_empty() { "nothing".into() } else { all.join(", ") };
    for m in status.machines {
        match m.found {
            Ok(Found { info: Info { os, user, can }, address, rtt_ms }) => {
                let can = list(can.iter().map(ToString::to_string).collect());
                writeln!(shown, "\n{}  ({os}, as {user}) via {address}, {rtt_ms:.1} ms", m.name)?;
                writeln!(shown, "  you may there: {can}")?;
            }
            Err(e) => writeln!(shown, "\n{}  not reachable: {e}", m.name)?,
        }
        writeln!(shown, "  it may here: {}", list(m.allowed_here))?;
    }
    Ok(shown.trim_end().into())
}

pub fn summary(copied: &Copied) -> String {
    let mut shown = format!("{} files, {:.1} MB", copied.files, copied.bytes as f64 / 1e6);
    if copied.unchanged > 0 {
        shown += &format!(", {} already up to date", copied.unchanged);
    }
    if copied.removed > 0 {
        shown += &format!(", {} removed", copied.removed);
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_are_not_machines() {
        assert_eq!(split(r"C:\Users"), None);
        assert_eq!(split("mac:~/a:b"), Some(("mac", "~/a:b")));
        assert_eq!(split("./odd:name"), None);
        assert_eq!(split(r"mac:C:\x"), Some(("mac", r"C:\x")));
    }
}
