//! The other machines in File Explorer or Finder. Each is a network drive at a port of this machine, and everything
//! that goes in there comes out at `drive` on the other machine.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use tokio::{
    net::TcpListener,
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{
    config::Right,
    net,
    node::{Node, SECOND, blocking, pipe_tcp},
    wire::{Request, answer, send_json},
};

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "macos", path = "mac.rs")]
mod os;

pub use os::check_system;

struct Drive {
    /// Whether a connection to the other machine failed since the last look.
    failed: Arc<AtomicBool>,
    /// Takes the connections of the system here, until it is dropped.
    carrying: JoinSet<()>,
}

/// Shows the machines for as long as the person wants it.
pub async fn keep(node: Arc<Node>) {
    let (mut drives, mut said) = (HashMap::<String, Drive>::new(), String::new());
    loop {
        let wanted = node.to_show();
        for (name, _still_there) in drives.extract_if(|name, _| !wanted.contains(name)) {
            let _ = blocking(move || os::disconnect(&name)).await;
        }
        for name in wanted {
            let drive = drives.get(&name);
            // Windows connects again by itself, and tells programs until then. macOS lets them hang.
            if drive.is_some_and(|drive| cfg!(windows) || !drive.failed.swap(false, Ordering::Relaxed)) {
                continue;
            }
            let there = node.find(&name).await.is_ok_and(|found| found.info.can.contains(&Right::Read));
            if !there && let Some(mut drive) = drives.remove(&name) {
                drive.carrying.shutdown().await;
                let _ = blocking(move || os::disconnect(&name)).await;
            } else if there && !drives.contains_key(&name) {
                match connect(&node, &name).await {
                    Ok(drive) => drop(drives.insert(name, drive)),
                    // It is tried again and again.
                    Err(e) => {
                        let now = format!("{name}  cannot show its files: {e:#}");
                        if said != now {
                            node.log(&now);
                            said = now;
                        }
                    }
                }
            }
        }
        let _ = timeout(15 * SECOND, node.show_changed.notified()).await;
    }
}

async fn connect(node: &Arc<Node>, name: &str) -> Result<Drive> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (port, password, failed) = (listener.local_addr()?.port(), net::secret()?, Arc::<AtomicBool>::default());
    let request = Arc::new(Request::Drive { name: name.into(), password: password.clone() });
    let mut carrying = JoinSet::new();
    let (node, machine, here) = (node.clone(), name.to_owned(), failed.clone());
    carrying.spawn(async move {
        let mut each = JoinSet::new();
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                sleep(SECOND).await;
                continue;
            };
            while each.try_join_next().is_some() {}
            let (node, machine, request, failed) = (node.clone(), machine.clone(), request.clone(), here.clone());
            each.spawn(async move {
                let carried = async {
                    // Programs here hang for as long as this waits for the other machine.
                    let (mut stream, ..) = node.open(&machine, None, 15 * SECOND).await?;
                    send_json(&mut stream.w, &*request).await?;
                    answer::<()>(&mut stream.r).await?;
                    pipe_tcp(tcp, &mut stream).await
                };
                if carried.await.is_err() {
                    failed.store(true, Ordering::Relaxed);
                    node.show_changed.notify_one();
                }
            });
        }
    });
    let machine = name.to_owned();
    blocking(move || os::connect(&machine, port, &password)).await?;
    Ok(Drive { failed, carrying })
}
