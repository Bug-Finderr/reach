//! What the command line and the MCP server do on other machines.

use std::fmt::Write;

use anyhow::{Result, bail};
use serde::de::DeserializeOwned;
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Duration, sleep, timeout},
};

use crate::{
    config::{Scope, expand},
    files,
    local::{self, open},
    node::pipe_tcp,
    wire::{Copied, Found, Info, Local, Request, Status, answer},
};

pub async fn ask<T: DeserializeOwned>(scope: Scope, machine: &str, request: &Request) -> Result<T> {
    answer(&mut open(scope, machine, request).await?.r).await
}

pub async fn read(scope: Scope, machine: &str, path: &str, from: u64, max: u64) -> Result<(Vec<u8>, u64)> {
    let mut stream = open(scope, machine, &Request::Read { path: path.into(), from, max }).await?;
    let size = answer(&mut stream.r).await?;
    Ok((files::recv_data(&mut stream.r).await?, size))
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

pub async fn copy(scope: Scope, from: &str, to: &str) -> Result<Copied> {
    let here = |path: &str| if path.starts_with('~') { expand(path) } else { Ok(std::path::absolute(path)?) };
    match (split(from), split(to)) {
        (None, Some((machine, path))) => {
            let from = here(from)?;
            let name = name_of(&from.to_string_lossy())?;
            let mut stream = open(scope, machine, &Request::Put { path: path.into(), name }).await?;
            answer::<()>(&mut stream.r).await?;
            files::send_tree(from, &mut stream.r, &mut stream.w).await
        }
        (Some((machine, path)), None) => {
            let name = name_of(path)?;
            let place = here(to)?;
            let mut stream = open(scope, machine, &Request::Get { path: path.into() }).await?;
            answer::<()>(&mut stream.r).await?;
            files::recv_tree(place, to.ends_with(['/', '\\']), &name, true, &mut stream.r, &mut stream.w).await
        }
        (Some(_), Some(_)) => bail!("one side must be on this machine"),
        (None, None) => bail!("one side must be on another machine, like `mac:~/Downloads`"),
    }
}

pub async fn forward(scope: Scope, machine: String, host: String, port: u16, local: Option<u16>) -> Result<u16> {
    let wanted = local.unwrap_or(port);
    // The system may let this take 127.0.0.1 away from a server that listens on every address.
    let taken = timeout(Duration::from_millis(200), TcpStream::connect(("127.0.0.1", wanted))).await;
    let listener = match TcpListener::bind(("127.0.0.1", wanted)).await {
        Ok(listener) if !matches!(taken, Ok(Ok(_))) => listener,
        _ if local.is_some() => bail!("port {wanted} is taken"),
        _ => TcpListener::bind(("127.0.0.1", 0)).await?,
    };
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

pub async fn status(scope: Scope) -> Result<String> {
    let status: Status = local::ask(scope, &Local::Status).await?;
    let mode = format!("{:?}", status.mode).to_lowercase();
    let mut shown = format!("This machine is {}, in {mode} mode.\n", status.name);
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
