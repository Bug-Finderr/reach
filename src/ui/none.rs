use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail};

use crate::{
    config::Scope,
    person::{Answer, Question},
};

pub fn ask(_: Scope, _: &Question, _: &AtomicBool) -> Result<Option<Answer>> {
    bail!("questions only work on Windows and macOS for now")
}
