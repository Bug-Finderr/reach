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

/// Another number means that something new was copied.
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
    let (size, data) = match clipboard.get_text() {
        Ok(text) => (None, text.replace("\r\n", "\n").into_bytes()),
        Err(e @ arboard::Error::ClipboardOccupied) => return Err(e.into()),
        Err(_) => match clipboard.get_image() {
            Ok(picture) if picture.bytes.len() <= MAX => {
                (Some((picture.width as u32, picture.height as u32)), picture.bytes.into_owned())
            }
            Err(e @ arboard::Error::ClipboardOccupied) => return Err(e.into()),
            _ => return Ok(None),
        },
    };
    Ok(Some(Copied { size, data: zstd::bulk::compress(&data, 1)? }))
}

#[cfg(any(windows, target_os = "macos"))]
pub fn write(copied: &Copied) -> Result<()> {
    let data = zstd::bulk::decompress(&copied.data, MAX)?;
    let _one = USED.lock().unwrap();
    let mut clipboard = arboard::Clipboard::new()?;
    match copied.size {
        Some((width, height)) => {
            // The library ends the whole program over a picture that does not fit its size.
            if data.is_empty() || data.len() as u128 != u128::from(width) * u128::from(height) * 4 {
                bail!("damaged picture");
            }
            let bytes = data.into();
            clipboard.set_image(arboard::ImageData { width: width as usize, height: height as usize, bytes })?;
        }
        None => {
            let text = String::from_utf8(data)?;
            clipboard.set_text(if cfg!(windows) { text.replace('\n', "\r\n") } else { text })?;
        }
    }
    os::mark(OURS)
}

#[cfg(windows)]
mod os {
    use anyhow::Result;
    use clipboard_win::{Clipboard, is_format_avail, raw, register_format, seq_num};

    /// 5 ms apart: another program can have it open for a moment.
    const ATTEMPTS: usize = 40;

    fn kind(name: &str) -> u32 {
        register_format(name).map_or(0, u32::from)
    }

    pub fn changes() -> i64 {
        seq_num().map_or(0, |number| number.get().into())
    }

    pub fn has(name: &str) -> bool {
        is_format_avail(kind(name))
    }

    /// See "Cloud Clipboard and Clipboard History Formats" in Microsoft's documentation.
    pub fn stays() -> Result<bool> {
        let _open = Clipboard::new_attempts(ATTEMPTS)?;
        let refused = |name| {
            let mut value = [1; 4];
            raw::get(kind(name), &mut value).is_ok() && value == [0; 4]
        };
        Ok(has("ExcludeClipboardContentFromMonitorProcessing")
            || refused("CanIncludeInClipboardHistory")
            || refused("CanUploadToCloudClipboard"))
    }

    pub fn mark(name: &str) -> Result<()> {
        let _open = Clipboard::new_attempts(ATTEMPTS)?;
        Ok(raw::set_without_clear(kind(name), &[0])?)
    }
}

#[cfg(target_os = "macos")]
mod os {
    use anyhow::{Result, bail};
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::{NSArray, NSString, ns_string};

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
pub fn write(_: &Copied) -> Result<()> {
    bail!("the clipboard is not shared on Linux yet")
}
