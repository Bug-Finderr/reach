//! Installs both instances so that they start by themselves: the system one for admin access, and the person's own.

use anyhow::{Result, bail};

pub fn install() -> Result<()> {
    run(false)?;
    println!("reach is installed and running. Open a new terminal to use it.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    run(true)
}

#[cfg(windows)]
fn run(remove: bool) -> Result<()> {
    use anyhow::Context;
    use std::process::Command;
    // Asked for here, before Windows may switch to another administrator's account.
    let who = Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output()?;
    let who = String::from_utf8_lossy(&who.stdout).trim().rsplit('"').nth(1).context("no user ID")?.to_owned();
    if who == "S-1-5-18" {
        bail!("run this as yourself, not as SYSTEM");
    }
    let script = format!(
        "$Exe = '{}'\n$Sid = '{who}'\n$Remove = ${remove}\n{}",
        std::env::current_exe()?.to_string_lossy().replace('\'', "''"),
        include_str!("windows.ps1")
    );
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let script = data_encoding::BASE64.encode(&utf16);
    // Removing deletes this program, so nothing may wait for it.
    let wait = if remove { "" } else { " -Wait" };
    let start = format!(
        "$ErrorActionPreference = 'Stop'; $p = Start-Process powershell -Verb RunAs -WindowStyle Hidden -PassThru{wait} \
         -ArgumentList '-NoProfile -ExecutionPolicy Bypass -EncodedCommand {script}'; \
         if ($p.HasExited) {{ exit $p.ExitCode }}"
    );
    if !Command::new("powershell").args(["-NoProfile", "-Command", &start]).status()?.success() {
        bail!("Windows did not finish it: an administrator has to allow it");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run(remove: bool) -> Result<()> {
    use anyhow::Context;
    use std::process::Command;
    let who = match unsafe { libc::getuid() } {
        0 => std::env::var("SUDO_UID").context("run this as yourself, not as root")?,
        id => id.to_string(),
    };
    let exe = std::env::current_exe()?.canonicalize()?;
    let script = format!(
        "EXE='{}' WHO={who} REMOVE={}\n{}",
        exe.to_string_lossy().replace('\'', r"'\''"),
        if remove { "1" } else { "" },
        include_str!("mac.sh")
    );
    if !Command::new("sudo").args(["sh", "-c", &script]).status()?.success() {
        bail!("macOS did not finish it");
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn run(_: bool) -> Result<()> {
    bail!("installing works on Windows and macOS for now: here, keep `reach serve` running yourself")
}
