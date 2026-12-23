use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use gpui::WindowAppearance;
use windows::Win32::Foundation::COLORREF;

static BG_RGB: AtomicU32 = AtomicU32::new(0x00ff_ffff);
static DARK_MODE: AtomicU8 = AtomicU8::new(0);
static GEN: AtomicU64 = AtomicU64::new(0);

/// Sets the app-wide window background colour (`0xRRGGBB`) and dark titlebar
/// mode before opening or when switching themes at run time.
pub fn set(dark: bool, bg_rgb: u32) {
    BG_RGB.store(bg_rgb & 0x00ff_ffff, Ordering::Release);
    DARK_MODE.store(if dark { 2 } else { 1 }, Ordering::Release);
    GEN.fetch_add(1, Ordering::Release);
}

pub fn generation() -> u64 {
    GEN.load(Ordering::Acquire)
}

/// What an opaque window's frame is cleared to, as red, green, blue and alpha.
pub fn opaque_clear_color() -> [f32; 4] {
    let rgb = BG_RGB.load(Ordering::Acquire);
    let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (rgb & 0xff) as f32 / 255.0;
    [r, g, b, 1.0]
}

pub fn colorref() -> COLORREF {
    let rgb = BG_RGB.load(Ordering::Acquire);
    let r = (rgb >> 16) & 0xff;
    let g = (rgb >> 8) & 0xff;
    let b = rgb & 0xff;
    COLORREF((b << 16) | (g << 8) | r)
}

pub fn appearance_override(system: WindowAppearance) -> WindowAppearance {
    match DARK_MODE.load(Ordering::Acquire) {
        1 => WindowAppearance::Light,
        2 => WindowAppearance::Dark,
        _ => system,
    }
}
