//! What the command line does on other machines.

use std::fmt::Write;

use anyhow::Result;

use crate::{
    config::Scope,
    local,
    wire::{Found, Info, Local, Status},
};

pub async fn status(scope: Scope) -> Result<String> {
    let status: Status = local::ask(scope, &Local::Status).await?;
    let mut shown = format!("This machine is {}.\n", status.name);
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
