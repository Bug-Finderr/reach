//! Gives a Mac's USB port the WinUSB driver that comes with Windows, and takes it back. No driver package or certificate
//! is added: it picks "WinUsb Device" from Windows' own `winusb.inf`, as Device Manager can.

use std::{fs, io::Error, path::Path, ptr};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;

/// The class that `winusb.inf` offers its driver to.
const USB_DEVICE_CLASS: &str = "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}";
const WINUSB: &str = r"USB\MS_COMP_WINUSB";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(result: i32, doing: &'static str) -> Result<()> {
    if result == 0 { Err(Error::last_os_error()).context(doing) } else { Ok(()) }
}

struct Device {
    set: HDEVINFO,
    data: SP_DEVINFO_DATA,
}

impl Device {
    fn open(id: &str) -> Result<Device> {
        unsafe {
            let set = SetupDiCreateDeviceInfoList(ptr::null(), ptr::null_mut());
            if set == -1isize as HDEVINFO {
                return Err(Error::last_os_error()).context("opening the device list");
            }
            let mut device = Device { set, data: std::mem::zeroed() };
            device.data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            let found = SetupDiOpenDeviceInfoW(set, wide(id).as_ptr(), ptr::null_mut(), 0, &mut device.data);
            check(found, "finding the device")?;
            Ok(device)
        }
    }

    fn set_class(&mut self) -> Result<()> {
        let class = wide(USB_DEVICE_CLASS);
        let (value, size) = (class.as_ptr().cast(), class.len() as u32 * 2);
        let set = unsafe { SetupDiSetDeviceRegistryPropertyW(self.set, &mut self.data, SPDRP_CLASSGUID, value, size) };
        check(set, "changing the device's class")
    }

    fn install_winusb(&mut self) -> Result<bool> {
        unsafe {
            let mut params: SP_DEVINSTALL_PARAMS_W = std::mem::zeroed();
            params.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
            check(SetupDiGetDeviceInstallParamsW(self.set, &self.data, &mut params), "reading the setup options")?;
            params.Flags |= DI_ENUMSINGLEINF;
            params.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
            let inf = wide(&format!(r"{}\INF\winusb.inf", std::env::var("windir").unwrap_or(r"C:\Windows".into())));
            params.DriverPath[..inf.len()].copy_from_slice(&inf);
            check(SetupDiSetDeviceInstallParamsW(self.set, &self.data, &params), "choosing winusb.inf")?;
            check(SetupDiBuildDriverInfoList(self.set, &mut self.data, SPDIT_CLASSDRIVER), "reading winusb.inf")?;
            for index in 0.. {
                let mut found: SP_DRVINFO_DATA_V2_W = std::mem::zeroed();
                found.cbSize = size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
                check(
                    SetupDiEnumDriverInfoW(self.set, &self.data, SPDIT_CLASSDRIVER, index, &mut found),
                    "finding WinUSB in Windows' own drivers",
                )?;
                if self.is_winusb(&found) {
                    let mut restart = 0;
                    let installed = DiInstallDevice(
                        ptr::null_mut(),
                        self.set,
                        &self.data,
                        &found,
                        DIIDFLAG_NOFINISHINSTALLUI,
                        &mut restart,
                    );
                    check(installed, "installing WinUSB")?;
                    return Ok(restart != 0);
                }
            }
        }
        unreachable!()
    }

    /// By hardware ID, since the name is translated.
    fn is_winusb(&self, driver: &SP_DRVINFO_DATA_V2_W) -> bool {
        unsafe {
            let mut size = 0;
            SetupDiGetDriverInfoDetailW(self.set, &self.data, driver, ptr::null_mut(), 0, &mut size);
            if (size as usize) < size_of::<SP_DRVINFO_DETAIL_DATA_W>() {
                return false;
            }
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let detail = buffer.as_mut_ptr().cast::<SP_DRVINFO_DETAIL_DATA_W>();
            (*detail).cbSize = size_of::<SP_DRVINFO_DETAIL_DATA_W>() as u32;
            if SetupDiGetDriverInfoDetailW(self.set, &self.data, driver, detail, size, &mut size) == 0 {
                return false;
            }
            let start = std::mem::offset_of!(SP_DRVINFO_DETAIL_DATA_W, HardwareID);
            let ids =
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u16>().add(start / 2), (size as usize - start) / 2);
            ids.split(|c| *c == 0).any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(WINUSB))
        }
    }

    fn uninstall(&self) -> Result<()> {
        check(
            unsafe { DiUninstallDevice(ptr::null_mut(), self.set, &self.data, 0, ptr::null_mut()) },
            "removing the driver",
        )
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.set) };
    }
}

/// The ports this changed, one name per line, so that exactly these can be given back.
const CHANGED: &str = "cable-ports";

/// Returns whether Windows wants a restart.
pub fn bind(id: &str, folder: &Path) -> Result<bool> {
    let changed = fs::read_to_string(folder.join(CHANGED)).unwrap_or_default();
    if !changed.lines().any(|line| line == id) {
        fs::write(folder.join(CHANGED), format!("{changed}{id}\n"))?;
    }
    Device::open(id)?.set_class()?;
    // Opened again, so that it carries the new class.
    Device::open(id)?.install_winusb()
}

pub fn release(folder: &Path) -> Result<()> {
    let Ok(changed) = fs::read_to_string(folder.join(CHANGED)) else { return Ok(()) };
    for id in changed.lines() {
        // One that Windows no longer knows has nothing left to undo.
        if let Ok(device) = Device::open(id) {
            device.uninstall()?;
        }
    }
    fs::remove_file(folder.join(CHANGED))?;
    let mut root = 0;
    unsafe {
        if CM_Locate_DevNodeW(&mut root, ptr::null(), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS
            || CM_Reenumerate_DevNode(root, 0) != CR_SUCCESS
        {
            bail!("Windows did not look for devices again: replug the Mac");
        }
    }
    Ok(())
}
