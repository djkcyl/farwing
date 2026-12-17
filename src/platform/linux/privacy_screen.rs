//! Linux counterpart to Windows' native privacy screen overlay.
//!
//! Windows relies on `WDA_EXCLUDEFROMCAPTURE` + `TokenUIAccess` overlays and
//! low-level hooks to keep local monitors hidden while still capturing the
//! desktop. Linux compositors and X11 have no equivalent capture-excluded
//! fullscreen cover, so native privacy screen reports honestly unsupported
//! rather than pretending to hide the screen.
use anyhow::{Context, Result, bail, ensure};
use std::sync::Arc;

const MAX_DECODED_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct DecodedImage {
    #[allow(dead_code)]
    pub width: u32,
    #[allow(dead_code)]
    pub height: u32,
    #[allow(dead_code)]
    pub bgra: Vec<u8>,
}

#[derive(Clone, Default)]
pub(crate) struct ScreensaverBitmaps {
    #[allow(dead_code)]
    pub primary: Option<Arc<DecodedImage>>,
    #[allow(dead_code)]
    pub vertical: Option<Arc<DecodedImage>>,
}

pub(crate) fn decode_screensaver_image(bytes: &[u8]) -> Result<DecodedImage> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("无法识别屏保图片格式")?;
    let (w, h) = reader.into_dimensions().context("无法读取屏保图片尺寸")?;
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_DECODED_IMAGE_PIXELS,
        "屏保图片尺寸超限 ({w}x{h})"
    );
    let dyn_img = image::load_from_memory(bytes).context("屏保图片解码失败")?;
    let rgba = dyn_img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = rgba.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(DecodedImage {
        width,
        height,
        bgra,
    })
}

pub(crate) fn check_os_support() -> bool {
    false
}

pub(crate) fn has_ui_access() -> bool {
    false
}

pub(crate) fn is_rdp_session() -> bool {
    false
}

pub(crate) enum PrivacyNativeSession {}

impl PrivacyNativeSession {
    pub(crate) fn start_overlay(
        _bitmaps: ScreensaverBitmaps,
        _hide_cursor: bool,
        _on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        bail!("Linux 被控端不支持隐私屏遮罩")
    }

    pub(crate) fn start_hotkey_only(
        _on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        bail!("Linux 被控端不支持隐私屏热键守护")
    }

    pub(crate) fn update_bitmaps(&self, _bitmaps: ScreensaverBitmaps) {
        match *self {}
    }

    pub(crate) fn set_cursor_hidden(&self, _hide: bool) {
        match *self {}
    }
}

pub(crate) fn lock_workstation() {
    if let Err(error) = super::system_power::lock_session() {
        tracing::warn!(%error, "Linux session lock failed");
    }
}
