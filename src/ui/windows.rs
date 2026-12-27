use std::{
    cell::Cell,
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, S_OK, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
            CreateDIBSection, DIB_RGB_COLORS, EnumDisplayMonitors, HDC, HMONITOR, SelectObject,
        },
        System::RemoteDesktop::{WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSSendMessageW},
        UI::{Controls::*, HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HRESULT},
};

use crate::{
    config::Scope,
    person::{Answer, Question},
};

const YES: i32 = 101;
const LONGER: i32 = 102;
const NO: i32 = 103;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Windows cuts a word that is wider than the dialog, and the person must see all of what they allow.
fn broken(text: &str) -> String {
    let mut length = 0;
    let mut all = String::new();
    for c in text.chars() {
        length = if c.is_whitespace() { 0 } else { length + 1 };
        if length > 40 {
            all.push('\n');
            length = 1;
        }
        all.push(c);
    }
    all
}

struct Asked<'a> {
    question: &'a Question,
    open: &'a AtomicBool,
    left: Cell<u32>,
    unanswered: Cell<bool>,
}

pub fn ask(scope: Scope, question: &Question, open: &AtomicBool) -> Result<Option<Answer>> {
    if scope == Scope::System {
        return ask_from_service(question, open);
    }
    let asked = Asked { question, open, left: Cell::new(question.seconds), unanswered: Cell::new(false) };
    let (name, title, text) = (wide("reach"), wide(&question.title), wide(&broken(&question.text(question.seconds))));
    let choices = [(YES, Some(question.yes)), (LONGER, question.longer), (NO, Some(question.no))];
    let labels: Vec<_> = choices.into_iter().filter_map(|(id, label)| Some((id, wide(label?)))).collect();
    let button = |(id, label): &(i32, Vec<u16>)| TASKDIALOG_BUTTON { nButtonID: *id, pszButtonText: label.as_ptr() };
    let buttons: Vec<_> = labels.iter().map(button).collect();
    let dialog = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_CALLBACK_TIMER | TDF_NO_SET_FOREGROUND,
        pszWindowTitle: name.as_ptr(),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: TD_INFORMATION_ICON },
        pszMainInstruction: title.as_ptr(),
        pszContent: text.as_ptr(),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: if question.otherwise { YES } else { NO },
        pfCallback: Some(on_dialog),
        lpCallbackData: (&raw const asked) as isize,
        cxWidth: 300,
        ..Default::default()
    };
    let mut pressed = 0;
    let shown = unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        TaskDialogIndirect(&dialog, &mut pressed, null_mut(), null_mut())
    };
    if shown != S_OK {
        bail!("Windows did not show the question ({shown:#x})");
    }
    Ok(match pressed {
        _ if asked.unanswered.get() => None,
        YES => Some(Answer::Yes),
        LONGER => Some(Answer::Longer),
        _ => Some(Answer::No),
    })
}

unsafe extern "system" fn on_dialog(window: HWND, event: u32, passed: WPARAM, _: LPARAM, asked: isize) -> HRESULT {
    let asked = unsafe { &*(asked as *const Asked) };
    match event as i32 {
        // On top, but like TDF_NO_SET_FOREGROUND without taking the keyboard: the next key must not answer it.
        TDN_CREATED => unsafe {
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        },
        TDN_TIMER => {
            let left = asked.question.seconds.saturating_sub(passed as u32 / 1000);
            if left == 0 || !asked.open.load(Ordering::Relaxed) {
                asked.unanswered.set(true);
                unsafe { SendMessageW(window, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0) };
            } else if left != asked.left.replace(left) {
                let (part, text) = (TDE_CONTENT as usize, wide(&broken(&asked.question.text(left))));
                unsafe { SendMessageW(window, TDM_UPDATE_ELEMENT_TEXT as u32, part, text.as_ptr() as isize) };
            }
        }
        _ => {}
    }
    S_OK
}

/// The person at the screen, or on it from afar.
fn session() -> Result<u32> {
    let (mut all, mut count) = (null_mut(), 0);
    if unsafe { WTSEnumerateSessionsW(null_mut(), 0, 1, &mut all, &mut count) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let sessions = unsafe { std::slice::from_raw_parts(all, count as usize) };
    let active = sessions.iter().find(|s| s.State == WTSActive).map(|s| s.SessionId);
    unsafe { WTSFreeMemory(all.cast()) };
    active.context("nobody is signed in")
}

/// A service has no screen of its own, but Windows shows a plain message for it.
fn ask_from_service(question: &Question, open: &AtomicBool) -> Result<Option<Answer>> {
    // Such a message cannot be closed from here, so the next one waits until it is gone.
    static SHOWN: Mutex<()> = Mutex::new(());
    let _shown = SHOWN.lock().unwrap();
    if !open.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let title = wide(&format!("reach: {}", question.title));
    let text = format!("{}\n\nYes: {}\nNo: {}", question.text(question.seconds), question.yes, question.no);
    let (text, session, mut pressed) = (wide(&text), session()?, 0);
    let bytes = |text: &[u16]| (text.len() - 1) as u32 * 2;
    let first = if question.otherwise { MB_DEFBUTTON1 } else { MB_DEFBUTTON2 };
    let style = MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | first;
    let shown = unsafe {
        WTSSendMessageW(
            null_mut(),
            session,
            title.as_ptr(),
            bytes(&title),
            text.as_ptr(),
            bytes(&text),
            style,
            question.seconds,
            &mut pressed,
            1,
        )
    };
    if shown == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(match pressed {
        IDTIMEOUT => None,
        IDYES => Some(Answer::Yes),
        _ => Some(Answer::No),
    })
}

/// One see-through window over each screen, which clicks fall through and screenshots leave out.
pub struct Light(Vec<HWND>);

unsafe extern "system" fn on_screen(_: HMONITOR, _: HDC, area: *mut RECT, all: LPARAM) -> BOOL {
    unsafe { (*(all as *mut Vec<RECT>)).push(*area) };
    1
}

impl Light {
    pub fn new() -> Result<Light> {
        let (mut screens, mut windows): (Vec<RECT>, _) = (Vec::new(), Vec::new());
        let name = wide("reach-glow");
        let class = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), lpszClassName: name.as_ptr(), ..Default::default() };
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            RegisterClassW(&class);
            EnumDisplayMonitors(null_mut(), null(), Some(on_screen), (&raw mut screens) as LPARAM);
        }
        for area in screens {
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            let (name, none) = (name.as_ptr(), null_mut());
            unsafe {
                let window = CreateWindowExW(
                    style,
                    name,
                    null(),
                    WS_POPUP,
                    area.left,
                    area.top,
                    width,
                    height,
                    none,
                    none,
                    none,
                    null(),
                );
                if window.is_null() {
                    return Err(std::io::Error::last_os_error().into());
                }
                SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
                draw(window, width, height)?;
                ShowWindow(window, SW_SHOWNOACTIVATE);
                windows.push(window);
            }
        }
        Ok(Light(windows))
    }

    /// Shows it at this strength for one moment.
    pub fn set(&self, strength: f32) {
        let blend = blend(strength);
        let mut message = MSG::default();
        unsafe {
            for window in &self.0 {
                UpdateLayeredWindow(*window, null_mut(), null(), null(), null_mut(), null(), 0, &blend, ULW_ALPHA);
            }
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(Duration::from_millis(33));
    }
}

fn blend(strength: f32) -> BLENDFUNCTION {
    BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: (255.0 * strength) as u8,
        AlphaFormat: AC_SRC_ALPHA as u8,
    }
}

unsafe fn draw(window: HWND, width: i32, height: i32) -> Result<()> {
    let head = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height, // from the top down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..Default::default()
    };
    let (info, mut bits) = (BITMAPINFO { bmiHeader: head, ..Default::default() }, null_mut());
    let (size, from) = (SIZE { cx: width, cy: height }, POINT::default());
    unsafe {
        let depth = 56.0 * GetDpiForWindow(window) as f32 / 96.0;
        let pixels = super::pixels(width as usize, height as usize, depth);
        let canvas = CreateCompatibleDC(null_mut());
        let bitmap = CreateDIBSection(canvas, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            bail!("no memory for the glow");
        }
        bits.cast::<u8>().copy_from_nonoverlapping(pixels.as_ptr(), pixels.len());
        SelectObject(canvas, bitmap);
        if UpdateLayeredWindow(window, null_mut(), null(), &size, canvas, &from, 0, &blend(0.0), ULW_ALPHA) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}
