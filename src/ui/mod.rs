//! Windows on this machine's own screen: questions, and a glow along the edges while another machine uses it.

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "macos", path = "mac.rs")]
#[cfg_attr(not(any(windows, target_os = "macos")), path = "none.rs")]
mod os;

pub use os::ask;

/// Glows until the standard input ends.
#[cfg(any(windows, target_os = "macos"))]
pub fn glow() -> anyhow::Result<()> {
    use std::{
        io::Read,
        sync::atomic::{AtomicBool, Ordering},
        time::Instant,
    };
    const FADE: f32 = 0.4;
    static ENDED: AtomicBool = AtomicBool::new(false);
    std::thread::spawn(|| {
        let _ = std::io::stdin().lock().read_to_end(&mut Vec::new());
        ENDED.store(true, Ordering::Relaxed);
    });
    let light = os::Light::new()?;
    let (began, mut ended) = (Instant::now(), None);
    loop {
        if ENDED.load(Ordering::Relaxed) {
            ended.get_or_insert_with(Instant::now);
        }
        let left = ended.map_or(1.0, |at| 1.0 - at.elapsed().as_secs_f32() / FADE);
        if left <= 0.0 {
            return Ok(());
        }
        let time = began.elapsed().as_secs_f32();
        let breath = 0.8 - 0.2 * (time * 2.0).cos();
        light.set(breath * (time / FADE).min(1.0) * left);
    }
}

/// The glow for one screen: blue, green, red and opacity, with the colours already multiplied by the opacity.
#[cfg(any(windows, target_os = "macos"))]
fn pixels(width: usize, height: usize, depth: f32) -> Vec<u8> {
    const FROM: [f32; 3] = [255.0, 140.0, 40.0];
    const TO: [f32; 3] = [255.0, 80.0, 170.0];
    let fade = |at: usize, size: usize| {
        let distance = at.min(size - 1 - at) as f32 + 0.5;
        (1.0 - distance / depth).max(0.0).powi(2)
    };
    let across: Vec<f32> = (0..width).map(|x| fade(x, width)).collect();
    let mut pixels = vec![0; width * height * 4];
    for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
        let down = fade(y, height);
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let light = 1.0 - (1.0 - across[x]) * (1.0 - down);
            if light > 0.0 {
                let mix = (x as f32 / width as f32 + y as f32 / height as f32) / 2.0;
                let colour = |n: usize| ((FROM[n] + (TO[n] - FROM[n]) * mix) * light) as u8;
                *pixel = [colour(0), colour(1), colour(2), (255.0 * light) as u8];
            }
        }
    }
    pixels
}
