//! Shows another machine's files in Explorer, from the SMB server that reach runs for them on this PC.

use std::{
    ffi::c_void,
    fs,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv6Addr},
    path::PathBuf,
    ptr::{null, null_mut},
};

use anyhow::{Context, Result, bail};
use windows_sys::{
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::ERROR_SESSION_CREDENTIAL_CONFLICT,
        NetworkManagement::NetManagement::*,
        System::{
            Com::Urlmon::{CoInternetCreateSecurityManager, SZM_CREATE, SZM_DELETE, SZM_FLAGS, URLZONE_INTRANET},
            SystemInformation::OSVERSIONINFOW,
        },
    },
    core::{HRESULT, PCWSTR},
};

use crate::{drive::USER, wide};

/// USE_OPTION_TRANSPORT_PARAMETERS and TRANSPORT_INFO, as they are since Windows 11 24H2.
#[repr(C)]
struct Transport {
    option: USE_OPTION_TRANSPORT_PARAMETERS,
    kind: i32,
    skip_certificate_check: bool,
    tcp: u16,
    quic: u16,
    rdma: u16,
    flags: u32,
}

/// The methods of IInternetSecurityManager, in Windows' order.
#[repr(C)]
struct SecurityManager {
    _before: [usize; 2],
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _between: [usize; 6],
    set_zone_mapping: unsafe extern "system" fn(*mut c_void, u32, PCWSTR, SZM_FLAGS) -> HRESULT,
}

/// Where the server for this system listens.
pub const HERE: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

pub fn check_system() -> Result<()> {
    let mut version = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    unsafe { RtlGetVersion(&mut version) };
    if version.dwBuildNumber < 26100 {
        bail!("File Explorer can show them only from Windows 11 24H2 on");
    }
    Ok(())
}

/// Connecting again replaces an old connection of the same name.
pub fn connect(machine: &str, port: u16, password: &str) -> Result<()> {
    let share = share(machine);
    let (mut remote, mut user, mut password, mut domain) = (wide(&share), wide(USER), wide(password), [0]);
    let mut transport = Transport {
        option: USE_OPTION_TRANSPORT_PARAMETERS {
            Tag: u32::from_be_bytes(*b"ParT"),
            Length: size_of::<Transport>() as u16,
            Reserved: 0,
        },
        kind: UseTransportType_Wsk,
        skip_certificate_check: false,
        tcp: port,
        quic: 0,
        rdma: 0,
        flags: 1,
    };
    let mut wanted = USE_INFO_5 {
        ui5_use_options_length: size_of::<Transport>() as u32,
        ui5_use_options: (&raw mut transport).cast(),
        ..Default::default()
    };
    wanted.ui4_ui3.ui3_ui2 = USE_INFO_2 {
        ui2_remote: remote.as_mut_ptr(),
        ui2_password: password.as_mut_ptr(),
        ui2_username: user.as_mut_ptr(),
        ui2_domainname: domain.as_mut_ptr(),
        ..Default::default()
    };
    disconnect(machine)?;
    match unsafe { NetUseAdd(null(), 5, (&raw const wanted).cast(), null_mut()) } {
        // From a server that is gone: Windows keeps that connection until the file is closed.
        ERROR_SESSION_CREDENTIAL_CONFLICT => bail!("a program still has a file of {machine} open: close it first"),
        code => check(code)?,
    }
    Ok(trust(machine, SZM_CREATE)?)
}

/// Shows it to the person, from the folder `start` on.
pub fn show(machine: &str, start: &str) -> Result<()> {
    let target = format!(r"{}\{start}", share(machine));
    Ok(fs::write(shortcut(machine)?, shortcut_to(target.trim_end_matches('\\')))?)
}

pub fn disconnect(machine: &str) -> Result<()> {
    let code = unsafe { NetUseDel(null(), wide(&share(machine)).as_ptr(), USE_LOTS_OF_FORCE) };
    let connection = if code == NERR_UseNotFound { Ok(()) } else { check(code) };
    // Fails when it was not there.
    let _ = trust(machine, SZM_DELETE);
    fs::remove_file(shortcut(machine)?).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
    Ok(connection?)
}

/// Windows allows one port for each name of a server, and connects to no address of this machine but 127.0.0.1 and ::1.
/// It reads names like `0--1.ipv6-literal.net` as ::1 without DNS, so each machine gets its own way to write the zeros.
fn server(machine: &str) -> String {
    let number = machine.bytes().fold(5381u32, |number, byte| number.wrapping_mul(33) ^ u32::from(byte));
    let part = |at: u32| format!("{:01$x}", u8::from(at == 7), 1 + (number >> (2 * at) & 3) as usize);
    (0..8).map(part).collect::<Vec<_>>().join("-") + ".ipv6-literal.net"
}

fn share(machine: &str) -> String {
    format!(r"\\{}\{machine}", server(machine))
}

/// Counts it as the local network, so that Windows opens documents and programs from it without a warning. Writing
/// this setting to the registry would not reach programs that are already open, such as Explorer.
fn trust(machine: &str, change: SZM_FLAGS) -> io::Result<()> {
    let mut manager: *mut *const SecurityManager = null_mut();
    unsafe {
        check(CoInternetCreateSecurityManager(null_mut(), (&raw mut manager).cast(), 0) as u32)?;
        let name = wide(&format!("file://{}", server(machine)));
        let result = ((**manager).set_zone_mapping)(manager.cast(), URLZONE_INTRANET as u32, name.as_ptr(), change);
        ((**manager).release)(manager.cast());
        check(result as u32)
    }
}

/// This PC shows what is in this folder under "Network locations".
fn shortcut(machine: &str) -> Result<PathBuf> {
    let settings = std::env::var_os("APPDATA").context("there is no APPDATA folder")?;
    Ok(PathBuf::from(settings).join(format!(r"Microsoft\Windows\Network Shortcuts\{machine}.lnk")))
}

/// The header and the EnvironmentVariableDataBlock of Microsoft's [MS-SHLLINK].
fn shortcut_to(target: &str) -> Vec<u8> {
    let mut file = vec![0; 868];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &76u32.to_le_bytes());
    put(4, &[1, 20, 2, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
    put(20, &0x280u32.to_le_bytes()); // IsUnicode and HasExpString
    put(60, &1u32.to_le_bytes()); // SW_SHOWNORMAL
    put(76, &788u32.to_le_bytes());
    put(80, &0xA000_0001u32.to_le_bytes());
    put(84, target.as_bytes());
    put(344, &target.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
    file
}

fn check(code: u32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}
