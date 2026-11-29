//! Local displays: the geometry a viewed stream is sized for, plus the display
//! topology modules the host role drives. macOS has no host role here, so the
//! topology never queries and the compositor/virtual-driver halves are
//! refused with a reason.
use crate::media::LocalDisplayInfo;
use anyhow::{Context, Result};

pub(crate) mod compositor;
pub(crate) mod recovery;
pub(crate) mod topology;
pub(crate) mod virtual_driver;

pub(crate) use crate::media::capture::source_id;

/// The compositor's own layout. macOS has no external compositor to read.
pub(crate) fn compositor_layout() -> Option<std::sync::Arc<crate::platform::CompositorLayout>> {
    None
}

/// [`compositor_layout`], waiting for the first description to arrive.
pub(crate) fn compositor_layout_soon() -> Option<std::sync::Arc<crate::platform::CompositorLayout>> {
    None
}

/// shortcut: 33pt matches the official client's deduction (2940x1912 -> 2940x1846);
/// re-read NSScreen safeAreaInsets if external reports disagree.
pub fn detect_local_display() -> Result<LocalDisplayInfo> {
    use core_graphics::display::CGDisplay;

    let display = CGDisplay::main();
    let mode = display.display_mode().context("main display has no mode")?;
    let width = mode.pixel_width() as u32;
    let mut height = mode.pixel_height() as u32;
    // Only builtin panels carry a notch; external displays report no inset.
    if display.is_builtin() && std::env::var_os("OPENUUYC_NO_NOTCH").is_none() {
        let logical_wide = display.pixels_wide();
        if logical_wide > 0 {
            let scale = mode.pixel_width() as f64 / logical_wide as f64;
            height = height.saturating_sub((33.0_f64 * scale).round() as u32);
        }
    }
    let refresh_hz = match mode.refresh_rate() as u32 {
        0 => 60, // Some panel modes report 0; the negotiated rate never is.
        hz => hz,
    };
    Ok(LocalDisplayInfo { width, height, refresh_hz })
}

/// Current active display dimensions offered by the UU controller.
pub(crate) fn local_display_dimensions() -> Vec<(u32, u32)> {
    detect_local_display()
        .map(|d| vec![(d.width, d.height)])
        .unwrap_or_default()
}
