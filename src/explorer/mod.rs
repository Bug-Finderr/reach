//! The other machines in File Explorer or Finder. Each is a network drive at a port of this machine, and everything
//! that goes in there comes out at `drive` on the other machine.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, anyhow};
use tokio::{
    net::TcpListener,
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{
    config::{Right, Scope},
    net,
    node::{Node, SECOND, blocking, pipe_tcp},
    wire::{Request, answer, send_json},
};

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "macos", path = "mac.rs")]
mod os;

#[cfg(windows)]
pub use os::check_system;
#[cfg(target_os = "macos")]
pub use os::shows;

struct Drive {
    heard: Arc<Heard>,
    /// Takes the connections of the system here, until it is dropped.
    carrying: JoinSet<()>,
}

#[derive(Default)]
struct Heard {
    /// Why a connection to the other machine failed since the last look.
    failed: Mutex<Option<String>>,
    /// The home folder there.
    start: Mutex<String>,
    is_shown: AtomicBool,
}

/// Shows the machines for as long as the person wants it.
pub async fn keep(node: Arc<Node>) {
    let (mut drives, mut said) = (HashMap::<String, Drive>::new(), HashMap::new());
    // From before a restart.
    hide_all(node.scope).await;
    loop {
        // While the config cannot be read, everything stays as it is.
        if let Ok(config) = node.scope.load() {
            // The files of an administrator are not for looking around.
            let shown = |name: &String| config.files && !name.ends_with("-admin");
            let wanted: Vec<_> = config.peers.into_keys().filter(shown).collect();
            for (name, _still_there) in drives.extract_if(|name, _| !wanted.contains(name)) {
                hide(name).await;
            }
            for name in wanted {
                let shown = drives.get(&name);
                if shown.is_some_and(|drive| drive.heard.failed.lock().unwrap().take().is_none()) {
                    continue;
                }
                let is_shown = shown.is_some();
                let found = node.find(&name).await;
                let reads = found.as_ref().is_ok_and(|found| found.info.can.contains(&Right::Read));
                // Without an answer, Windows connects again by itself, and tells programs until then. macOS lets them
                // hang.
                let gone = !reads && (found.is_ok() || cfg!(target_os = "macos"));
                if gone && let Some(mut drive) = drives.remove(&name) {
                    drive.carrying.shutdown().await;
                    hide(name).await;
                    // It may be back already.
                    node.show_changed.notify_one();
                } else if reads && !is_shown {
                    match connect(&node, &name).await {
                        Ok(drive) => {
                            said.remove(&name);
                            drives.insert(name, drive);
                        }
                        // It is tried again and again.
                        Err(e) => {
                            let now = format!("{name}  cannot show its files: {e:#}");
                            if said.insert(name, now.clone()).as_ref() != Some(&now) {
                                node.scope.log(&now);
                            }
                        }
                    }
                }
            }
        }
        let _ = timeout(15 * SECOND, node.show_changed.notified()).await;
    }
}

/// Also what a reach showed that runs no more.
pub async fn hide_all(scope: Scope) {
    for name in scope.load().into_iter().flat_map(|config| config.peers.into_keys()) {
        hide(name).await;
    }
}

async fn hide(name: String) {
    let _ = blocking(move || os::disconnect(&name)).await;
}

async fn connect(node: &Arc<Node>, name: &str) -> Result<Drive> {
    let listener = TcpListener::bind((os::HERE, 0)).await?;
    let (port, password) = (listener.local_addr()?.port(), net::secret()?);
    let request = Arc::new(Request::Drive { name: name.into(), password: password.clone() });
    let (mut carrying, heard) = (JoinSet::new(), Arc::<Heard>::default());
    let (node, machine, tell) = (node.clone(), name.to_owned(), heard.clone());
    carrying.spawn(async move {
        let mut each = JoinSet::new();
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                sleep(SECOND).await;
                continue;
            };
            while each.try_join_next().is_some() {}
            let (node, machine, request, tell) = (node.clone(), machine.clone(), request.clone(), tell.clone());
            each.spawn(async move {
                let carried = async {
                    // Programs here hang for as long as this waits for the other machine.
                    let (mut stream, ..) = node.open(&machine, None, 15 * SECOND).await?;
                    send_json(&mut stream.w, &*request).await?;
                    let start = answer(&mut stream.r).await?;
                    *tell.start.lock().unwrap() = start;
                    pipe_tcp(tcp, &mut stream).await
                };
                if let Err(e) = carried.await {
                    *tell.failed.lock().unwrap() = Some(format!("{e:#}"));
                    // Until then, `keep` waits for the system here to say so.
                    if tell.is_shown.load(Ordering::Relaxed) {
                        node.show_changed.notify_one();
                    }
                }
            });
        }
    });
    let machine = name.to_owned();
    if let Err(e) = blocking(move || os::connect(&machine, port, &password)).await {
        // The other machine knows more than the system here.
        return Err(heard.failed.lock().unwrap().take().map_or(e, |why| anyhow!(why)));
    }
    #[cfg(windows)]
    os::show(name, &heard.start.lock().unwrap())?;
    heard.is_shown.store(true, Ordering::Relaxed);
    Ok(Drive { heard, carrying })
}
