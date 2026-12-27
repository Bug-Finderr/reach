//! Shows a machine's files as a volume in /Volumes, the way Finder's "Connect to Server" does.

use std::{ffi::CStr, io, mem::zeroed, net::TcpStream, ptr::null_mut};

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{CFMutableDictionary, CFString, CFType, CFURL, kCFBooleanTrue};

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

pub fn check_system() -> Result<()> {
    Ok(())
}

/// Shows it to the person. Connecting again replaces an old connection of the same name.
pub fn connect(machine: &str, port: u16, password: &str) -> Result<()> {
    disconnect(machine)?;
    let text = CFString::from_str;
    let url = CFURL::from_string(None, &text(&format!("smb://{machine}.localhost:{port}/{machine}")), None);
    let url = url.context("no address")?;
    let yes = unsafe { kCFBooleanTrue }.context("no true")?;
    let options = CFMutableDictionary::<CFString, CFType>::empty();
    options.set(&text("UIOption"), &text("NoUI"));
    options.set(&text("AllowLoopback"), yes);
    // Else a program that uses the volume hangs for minutes once the server is gone.
    options.set(&text("SoftMount"), yes);
    let options = options.as_opaque();
    match unsafe { NetFSMountURLSync(&url, None, &text("reach"), &text(password), options, options, null_mut()) } {
        0 => Ok(()),
        code => bail!("macOS did not connect {machine}: {}", io::Error::from_raw_os_error(code)),
    }
}

pub fn disconnect(machine: &str) -> Result<()> {
    let ours = format!("//reach@{machine}.localhost:");
    // MNT_NOWAIT: asking a server that is gone would hang.
    let count = unsafe { libc::getfsstat(null_mut(), 0, libc::MNT_NOWAIT) };
    let mut volumes: Vec<libc::statfs> = vec![unsafe { zeroed() }; count.max(0) as usize];
    let size = size_of_val(&*volumes) as i32;
    unsafe { libc::getfsstat(volumes.as_mut_ptr(), size, libc::MNT_NOWAIT) };
    for volume in volumes {
        let from = unsafe { CStr::from_ptr(volume.f_mntfromname.as_ptr()) }.to_string_lossy();
        let Some((port, _)) = from.strip_prefix(&ours).and_then(|rest| rest.split_once('/')) else { continue };
        let end = |how| unsafe { libc::unmount(volume.f_mntonname.as_ptr(), how) } == 0;
        // Only the first way sends what programs still have to write, and it hangs when the server is gone.
        let answers = TcpStream::connect(("127.0.0.1", port.parse()?)).is_ok();
        if !(answers && end(0)) && !end(libc::MNT_FORCE) {
            return Err(io::Error::last_os_error()).with_context(|| format!("macOS did not disconnect {machine}"));
        }
    }
    Ok(())
}
