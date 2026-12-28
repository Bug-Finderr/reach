//! Shows a machine's files as a volume in /Volumes, the way Finder's "Connect to Server" does.

use std::{
    ffi::{CStr, OsStr},
    io,
    mem::zeroed,
    net::{IpAddr, Ipv4Addr, TcpStream, ToSocketAddrs},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::null_mut,
};

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{CFMutableDictionary, CFString, CFType, CFURL, kCFBooleanTrue};

use crate::drive::USER;

#[link(name = "NetFS", kind = "framework")]
unsafe extern "C" {
    fn NetFSMountURLSync(
        url: &CFURL,
        folder: Option<&CFURL>,
        user: &CFString,
        password: &CFString,
        open: &CFMutableDictionary,
        mount: &CFMutableDictionary,
        volumes: *mut *const CFType,
    ) -> i32;
}

/// Where the server for this system listens.
pub const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Shows it to the person. Connecting again replaces an old connection of the same name.
pub fn connect(machine: &str, port: u16, password: &str) -> Result<()> {
    disconnect(machine)?;
    // Finder shows this name, but not every macOS knows that it is this machine.
    let named = format!("{machine}.localhost");
    let known = (&*named, port).to_socket_addrs().is_ok_and(|mut all| all.any(|at| at.ip() == HERE));
    let server = if known { named } else { HERE.to_string() };
    let text = CFString::from_str;
    let url = CFURL::from_string(None, &text(&format!("smb://{server}:{port}/{machine}")), None);
    let url = url.context("no address")?;
    let yes = unsafe { kCFBooleanTrue }.context("no true")?;
    let options = CFMutableDictionary::<CFString, CFType>::empty();
    options.set(&text("UIOption"), &text("NoUI"));
    options.set(&text("AllowLoopback"), yes);
    // Else a program that uses the volume hangs for minutes once the server is gone.
    options.set(&text("SoftMount"), yes);
    let options = options.as_opaque();
    match unsafe { NetFSMountURLSync(&url, None, &text(USER), &text(password), options, options, null_mut()) } {
        0 => Ok(()),
        code => bail!("macOS did not connect {machine}: {}", io::Error::from_raw_os_error(code)),
    }
}

/// Each machine that is shown, with its port here and its volume.
fn shown() -> impl Iterator<Item = (String, u16, libc::statfs)> {
    // MNT_NOWAIT: asking a server that is gone would hang.
    let count = unsafe { libc::getfsstat(null_mut(), 0, libc::MNT_NOWAIT) };
    let mut volumes: Vec<libc::statfs> = vec![unsafe { zeroed() }; count.max(0) as usize];
    let size = size_of_val(&*volumes) as i32;
    unsafe { libc::getfsstat(volumes.as_mut_ptr(), size, libc::MNT_NOWAIT) };
    volumes.into_iter().filter_map(|volume| {
        let from = unsafe { CStr::from_ptr(volume.f_mntfromname.as_ptr()) }.to_str().ok()?;
        let (server, machine) = from.strip_prefix("//")?.strip_prefix(USER)?.strip_prefix('@')?.split_once('/')?;
        let (host, port) = server.rsplit_once(':')?;
        let here = host == HERE.to_string() || host.ends_with(".localhost");
        Some((machine.to_owned(), port.parse().ok().filter(|_| here)?, volume))
    })
}

/// Whether a path is on another machine.
pub fn shows(path: &Path) -> bool {
    shown().any(|(.., volume)| {
        let folder = unsafe { CStr::from_ptr(volume.f_mntonname.as_ptr()) };
        path.starts_with(OsStr::from_bytes(folder.to_bytes()))
    })
}

pub fn disconnect(machine: &str) -> Result<()> {
    for (_, port, volume) in shown().filter(|(name, ..)| name == machine) {
        let end = |how| unsafe { libc::unmount(volume.f_mntonname.as_ptr(), how) } == 0;
        // Only the first way sends what programs still have to write, and it hangs when the server is gone.
        let answers = TcpStream::connect((HERE, port)).is_ok();
        if !(answers && end(0)) && !end(libc::MNT_FORCE) {
            return Err(io::Error::last_os_error()).with_context(|| format!("macOS did not disconnect {machine}"));
        }
    }
    Ok(())
}
