use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use anyhow::{Context, Result};
use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel,
    NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{
    CFData, CFMutableDictionary, CFRetained, CFString, CFType, CFURL, CFUserNotification,
    kCFUserNotificationAlertHeaderKey, kCFUserNotificationAlertMessageKey, kCFUserNotificationAlternateButtonTitleKey,
    kCFUserNotificationDefaultButtonTitleKey, kCFUserNotificationIconURLKey, kCFUserNotificationOtherButtonTitleKey,
};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{NSDate, NSRunLoop};

use crate::{
    config::Scope,
    person::{Answer, Question},
};

/// `kCFUserNotificationPlainAlertLevel`: no icon that warns.
const PLAIN: usize = 3;
const ICON: &str = "/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/GenericNetworkIcon.icns";

/// The system shows it, so this also works for the instance that runs as root.
pub fn ask(_: Scope, question: &Question, open: &AtomicBool) -> Result<Option<Answer>> {
    // The first button is the one that Return presses.
    let (first, second) = if question.otherwise { (Answer::Yes, Answer::No) } else { (Answer::No, Answer::Yes) };
    let label = |answer| if answer == Answer::Yes { question.yes } else { question.no };
    let icon = CFURL::from_file_path(ICON);
    let content = |left: u32| {
        let texts = unsafe {
            [
                (kCFUserNotificationAlertHeaderKey, Some(question.title.clone())),
                (kCFUserNotificationAlertMessageKey, Some(question.text(left))),
                (kCFUserNotificationDefaultButtonTitleKey, Some(label(first).into())),
                (kCFUserNotificationAlternateButtonTitleKey, Some(label(second).into())),
                (kCFUserNotificationOtherButtonTitleKey, question.longer.map(Into::into)),
            ]
        };
        let content = CFMutableDictionary::<CFString, CFType>::empty();
        for (key, text) in texts {
            if let (Some(key), Some(text)) = (key, text) {
                content.set(key, &CFString::from_str(&text));
            }
        }
        if let (Some(key), Some(icon)) = (unsafe { kCFUserNotificationIconURLKey }, &icon) {
            content.set(key, icon);
        }
        content
    };
    let (began, mut left, mut problem) = (Instant::now(), question.seconds, 0);
    let alert = unsafe { CFUserNotification::new(None, 0.0, PLAIN, &mut problem, Some(content(left).as_opaque())) };
    let alert = alert.with_context(|| format!("macOS did not show the question ({problem})"))?;
    loop {
        let mut pressed = 0;
        if unsafe { alert.receive_response(0.2, &mut pressed) } == 0 {
            return Ok(match pressed & 3 {
                0 => Some(first),
                1 => Some(second),
                2 => Some(Answer::Longer),
                _ => None,
            });
        }
        let now = question.seconds.saturating_sub(began.elapsed().as_secs() as u32);
        if now == 0 || !open.load(Ordering::Relaxed) {
            alert.cancel();
            return Ok(None);
        }
        if now != left {
            left = now;
            unsafe { alert.update(0.0, PLAIN, Some(content(left).as_opaque())) };
        }
    }
}

/// One see-through window over each screen, which clicks fall through and screenshots leave out.
pub struct Light(Vec<Retained<NSWindow>>);

impl Light {
    pub fn new() -> Result<Light> {
        let main = MainThreadMarker::new().context("only a program's first thread can draw")?;
        let program = NSApplication::sharedApplication(main);
        program.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        program.finishLaunching();
        let mut windows = Vec::new();
        for screen in NSScreen::screens(main) {
            let area = screen.frame();
            let (style, backing) = (NSWindowStyleMask::Borderless, NSBackingStoreType::Buffered);
            let window = unsafe {
                let window = NSWindow::alloc(main);
                NSWindow::initWithContentRect_styleMask_backing_defer(window, area, style, backing, false)
            };
            unsafe { window.setReleasedWhenClosed(false) };
            window.setLevel(NSScreenSaverWindowLevel);
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::clearColor()));
            window.setIgnoresMouseEvents(true);
            window.setSharingType(NSWindowSharingType::None);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            let view = window.contentView().context("no view")?;
            view.setWantsLayer(true);
            let image = picture(area.size.width as usize, area.size.height as usize)?;
            let image: &AnyObject = (*image).as_ref();
            unsafe { view.layer().context("no layer")?.setContents(Some(image)) };
            window.setAlphaValue(0.0);
            window.orderFrontRegardless();
            windows.push(window);
        }
        Ok(Light(windows))
    }

    /// Shows it at this strength for one moment.
    pub fn set(&self, strength: f32) {
        for window in &self.0 {
            window.setAlphaValue(strength.into());
        }
        NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.033));
    }
}

fn picture(width: usize, height: usize) -> Result<CFRetained<CGImage>> {
    let data = CFData::from_bytes(&super::pixels(width, height, 56.0));
    let (colours, data) = (CGColorSpace::new_device_rgb(), CGDataProvider::with_cf_data(Some(&data)));
    let layout = CGBitmapInfo(CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0);
    let (colours, data, intent) = (colours.as_deref(), data.as_deref(), CGColorRenderingIntent::RenderingIntentDefault);
    let image =
        unsafe { CGImage::new(width, height, 8, 32, width * 4, colours, layout, data, std::ptr::null(), true, intent) };
    image.context("no memory for the glow")
}
