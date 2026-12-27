//! How commands on this machine talk to the background instance: a named pipe on Windows, a socket elsewhere.
//! Only the same person can open it, and only administrators for the system instance.

use std::sync::Arc;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

use crate::{
    config::Scope,
    node::Node,
    wire::{Local, Request, Stream, answer, send_json},
};

pub async fn ask<T: DeserializeOwned>(scope: Scope, question: &Local) -> Result<T> {
    let mut stream = connect(scope).await?;
    send_json(&mut stream.w, question).await?;
    answer(&mut stream.r).await
}

pub async fn open(scope: Scope, machine: &str, request: &Request) -> Result<Stream> {
    let mut stream = connect(scope).await?;
    let copy = match request {
        Request::Put { name, .. } => Some(name.clone()),
        Request::Get { path } => path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().map(Into::into),
        _ => None,
    };
    let patient = copy.is_some()
        || matches!(request, Request::Run(_) | Request::Terminal { .. } | Request::Connect { .. } | Request::Screen);
    send_json(&mut stream.w, &Local::Open { machine: machine.into(), copy, patient }).await?;
    answer::<()>(&mut stream.r).await?;
    // A machine that refuses may have hung up by now, and its answer, which is read next, says why.
    let _ = send_json(&mut stream.w, request).await;
    Ok(stream)
}

fn answer_with(node: &Arc<Node>, stream: Stream) {
    let node = node.clone();
    tokio::spawn(async move {
        let _ = node.local(stream).await; // the caller was told
    });
}

const NOT_RUNNING: &str = "reach is not running here: use `reach install`, or `reach serve` to try it";

const NEEDS_ADMIN: &str = "only an administrator can use the system instance";

#[cfg(unix)]
mod os {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};

    pub async fn connect(scope: Scope) -> Result<Stream> {
        let opened = UnixStream::connect(scope.dir()?.join("socket")).await.map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => anyhow::anyhow!(NEEDS_ADMIN),
            _ => anyhow::Error::from(e).context(NOT_RUNNING),
        });
        Ok(Stream::new(opened?))
    }

    pub async fn serve(scope: Scope, node: Arc<Node>) -> Result<()> {
        let path = scope.dir()?.join("socket");
        if UnixStream::connect(&path).await.is_ok() {
            anyhow::bail!("reach is already running here");
        }
        let _ = std::fs::remove_file(&path);
        // The folder is already closed to everyone else.
        let listener = UnixListener::bind(&path).with_context(|| format!("cannot open {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        loop {
            answer_with(&node, Stream::new(listener.accept().await?.0));
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::{
        hash::{DefaultHasher, Hash, Hasher},
        time::Duration,
    };
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, LocalFree},
        Security::{
            Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
            SECURITY_ATTRIBUTES,
        },
    };

    fn name(scope: Scope) -> Result<String> {
        let mut hash = DefaultHasher::new();
        scope.dir()?.hash(&mut hash);
        Ok(format!(r"\\.\pipe\reach-{:016x}", hash.finish()))
    }

    pub async fn connect(scope: Scope) -> Result<Stream> {
        let name = name(scope)?;
        for _ in 0..100 {
            match ClientOptions::new().open(&name) {
                Ok(pipe) => return Ok(Stream::new(pipe)),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                    anyhow::bail!(NEEDS_ADMIN);
                }
                Err(e) => return Err(e).context(NOT_RUNNING),
            }
        }
        anyhow::bail!("reach is too busy to answer")
    }

    fn pipe(scope: Scope, first: bool) -> Result<NamedPipeServer> {
        let who = if scope == Scope::System { "BA" } else { "OW" };
        let rules: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;{who})\0").encode_utf16().collect();
        let mut descriptor = std::ptr::null_mut();
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if made == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let pipe = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .in_buffer_size(1 << 20)
                .out_buffer_size(1 << 20)
                .create_with_security_attributes_raw(name(scope)?, (&raw mut attributes).cast())
        };
        unsafe { LocalFree(descriptor) };
        pipe.context("reach is already running here")
    }

    pub async fn serve(scope: Scope, node: Arc<Node>) -> Result<()> {
        let mut waiting = pipe(scope, true)?;
        loop {
            waiting.connect().await?;
            let connected = std::mem::replace(&mut waiting, pipe(scope, false)?);
            answer_with(&node, Stream::new(connected));
        }
    }
}

pub use os::{connect, serve};
