//! What was copied on this machine, to pass it on to others and to take theirs.

use anyhow::{Result, bail};

/// A picture is its size and its pixels (RGBA), and text has the line ends of Unix. Both travel compressed.
pub struct Copied {
    pub size: Option<(u32, u32)>,
    pub data: Vec<u8>,
}

/// About an 8K screen.
pub const MAX: usize = 128 << 20;

/// Marks what came from another machine, so that it is not sent back.
#[cfg(any(windows, target_os = "macos"))]
const OURS: &str = "dev.reach.shared";

#[cfg(any(windows, target_os = "macos"))]
const OCCUPIED: &str = "another program holds the clipboard";

impl Copied {
    #[cfg(any(windows, target_os = "macos"))]
    fn new(size: Option<(u32, u32)>, data: &[u8]) -> Result<Copied> {
        Ok(Copied { size, data: zstd::bulk::compress(data, 1)? })
    }

    fn unpack(&self) -> Result<Vec<u8>> {
        let data = zstd::bulk::decompress(&self.data, MAX)?;
        if let Some((width, height)) = self.size {
            let expected = u128::from(width) * u128::from(height) * 4;
            // The library ends the whole program over a picture that does not fit its size.
            if data.is_empty() || data.len() as u128 != expected {
                bail!("damaged picture");
            }
        }
        Ok(data)
    }
}

pub use os::changes;

#[cfg(any(windows, target_os = "macos"))]
static USED: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// None for what came from another machine, what a password manager keeps out of histories, and files. An error means
/// that it can be tried again.
#[cfg(any(windows, target_os = "macos"))]
pub fn read() -> Result<Option<Copied>> {
    let _one = USED.lock().unwrap();
    if os::has(OURS) || os::stays()? {
        return Ok(None);
    }
    let mut clipboard = arboard::Clipboard::new()?;
    match clipboard.get_text() {
        Ok(text) => return Copied::new(None, text.replace("\r\n", "\n").as_bytes()).map(Some),
        Err(arboard::Error::ClipboardOccupied) => bail!(OCCUPIED),
        Err(_) => {}
    }
    match clipboard.get_image() {
        Err(arboard::Error::ClipboardOccupied) => bail!(OCCUPIED),
        Ok(picture) if picture.bytes.len() <= MAX => {
            Copied::new(Some((picture.width as u32, picture.height as u32)), &picture.bytes).map(Some)
        }
        _ => Ok(None),
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub fn write(copied: &Copied) -> Result<()> {
    let data = copied.unpack()?;
    let _one = USED.lock().unwrap();
    let mut clipboard = arboard::Clipboard::new()?;
    match copied.size {
        Some((width, height)) => {
            let bytes = data.into();
            clipboard.set_image(arboard::ImageData { width: width as usize, height: height as usize, bytes })?;
        }
        None => {
            let text = String::from_utf8(data)?;
            clipboard.set_text(if cfg!(windows) { text.replace('\n', "\r\n") } else { text })?;
        }
    }
    drop(clipboard);
    os::mark(OURS)
}

#[cfg(windows)]
mod os {
    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::System::{
        DataExchange::*,
        Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock},
    };

    fn kind(name: &str) -> u32 {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    }

    /// Another number means that something new was copied.
    pub fn changes() -> i64 {
        unsafe { GetClipboardSequenceNumber() }.into()
    }

    pub fn has(name: &str) -> bool {
        unsafe { IsClipboardFormatAvailable(kind(name)) != 0 }
    }

    fn opened<T>(work: impl FnOnce() -> T) -> Result<T> {
        // Another program can have it open for a moment.
        let open = (0..20).any(|_| {
            let open = unsafe { OpenClipboard(std::ptr::null_mut()) } != 0;
            if !open {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            open
        });
        open.then_some(()).context(super::OCCUPIED)?;
        let done = work();
        unsafe { CloseClipboard() };
        Ok(done)
    }

    /// See "Cloud Clipboard and Clipboard History Formats" in Microsoft's documentation.
    pub fn stays() -> Result<bool> {
        let refused = |name| unsafe {
            let data = GetClipboardData(kind(name));
            let value = GlobalLock(data).cast::<u32>();
            let refused = !value.is_null() && value.read_unaligned() == 0;
            GlobalUnlock(data);
            refused
        };
        Ok(has("ExcludeClipboardContentFromMonitorProcessing")
            || opened(|| refused("CanIncludeInClipboardHistory") || refused("CanUploadToCloudClipboard"))?)
    }

    pub fn mark(name: &str) -> Result<()> {
        let put = || unsafe { SetClipboardData(kind(name), GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 1)) };
        if opened(put)?.is_null() {
            bail!("cannot use the clipboard");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod os {
    use anyhow::{Result, bail};
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::{NSArray, NSString, ns_string};

    /// Another number means that something new was copied.
    pub fn changes() -> i64 {
        NSPasteboard::generalPasteboard().changeCount() as i64
    }

    pub fn has(name: &str) -> bool {
        let kinds = NSPasteboard::generalPasteboard().types();
        kinds.is_some_and(|kinds| kinds.containsObject(&NSString::from_str(name)))
    }

    /// For the first two, see nspasteboard.org. A file comes with its name as text.
    pub fn stays() -> Result<bool> {
        let kinds = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "public.file-url"];
        Ok(kinds.into_iter().any(has))
    }

    pub fn mark(name: &str) -> Result<()> {
        let (board, name) = (NSPasteboard::generalPasteboard(), NSString::from_str(name));
        unsafe { board.addTypes_owner(&NSArray::from_slice(&[&*name]), None) };
        if !board.setString_forType(ns_string!("1"), &name) {
            bail!("cannot use the clipboard");
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    pub fn changes() -> i64 {
        0
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn read() -> Result<Option<Copied>> {
    Ok(None)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn write(copied: &Copied) -> Result<()> {
    copied.unpack()?;
    bail!("the clipboard is not shared on Linux yet")
}
