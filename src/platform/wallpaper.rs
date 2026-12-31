//! The device-card picture made from the desktop wallpaper, the same on every
//! platform: the platform backends only find and read the wallpaper file.
use anyhow::{Context, Result, ensure};

/// The largest wallpaper file read for the card.
pub(crate) const MAXIMUM_FILE: u64 = 64 * 1024 * 1024;

/// Decodes a wallpaper image and composes the 16:9 JPEG device card.
pub(crate) fn card(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let decoded =
        crate::platform::image_codec::decode_rgba_oriented(&bytes, 16384, 16384, 64 * 1024 * 1024)?;
    compose(decoded)
}

fn compose(decoded: image::RgbaImage) -> Result<Vec<u8>> {
    // Device cards use 16:9: crop centrally without stretching the source.
    // Use integer 16x9 units so both the crop and output have the exact ratio.
    let units = (decoded.width() / 16).min(decoded.height() / 9);
    ensure!(units > 0, "壁纸尺寸不足 16×9");
    let (width, height) = (units * 16, units * 9);
    let crop = image::imageops::crop_imm(
        &decoded,
        (decoded.width() - width) / 2,
        (decoded.height() - height) / 2,
        width,
        height,
    )
    .to_image();
    let mut wallpaper = if width > 3200 {
        image::imageops::resize(&crop, 3200, 1800, image::imageops::FilterType::Lanczos3)
    } else {
        crop
    };
    let icon = crate::ui::branding::icon(false);
    let logo = image::RgbaImage::from_raw(icon.width, icon.height, icon.rgba.clone())
        .context("embedded application icon RGBA")?;
    let size = (wallpaper.width() * 15 / 100).max(1);
    let logo = image::imageops::resize(&logo, size, size, image::imageops::FilterType::Lanczos3);
    let position = (
        i64::from(wallpaper.width() - size - wallpaper.width() / 10),
        i64::from(wallpaper.height() / 8),
    );
    image::imageops::overlay(&mut wallpaper, &logo, position.0, position.1);
    crate::platform::image_codec::encode_jpeg(
        wallpaper.as_raw(),
        wallpaper.width(),
        wallpaper.height(),
        88,
    )
}
