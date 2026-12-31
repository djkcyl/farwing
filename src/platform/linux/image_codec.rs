//! Linux image container probing, decoding, and encoding backed by the `image` crate.
//! Mirrors `platform::windows::wic` so shared callers use `crate::platform::image_codec`.

use anyhow::{Context, Result, ensure};
use image::{ColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Jpeg,
    Png,
    Bmp,
    Tiff,
    Other,
}

fn map_format(format: ImageFormat) -> Format {
    match format {
        ImageFormat::Jpeg => Format::Jpeg,
        ImageFormat::Png => Format::Png,
        ImageFormat::Bmp => Format::Bmp,
        ImageFormat::Tiff => Format::Tiff,
        _ => Format::Other,
    }
}

fn make_limits(max_width: u32, max_height: u32, max_pixels: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_width);
    limits.max_image_height = Some(max_height);
    limits.max_alloc = Some(max_pixels.saturating_mul(8).max(64 * 1024 * 1024));
    limits
}

fn check_dimensions(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<()> {
    ensure!(
        width > 0
            && height > 0
            && width <= max_width
            && height <= max_height
            && u64::from(width) * u64::from(height) <= max_pixels,
        "图像分辨率超出允许范围 ({width}x{height})"
    );
    Ok(())
}

/// Inspect image container format and dimensions without decoding pixel data.
pub(crate) fn probe(bytes: &[u8]) -> Result<(Format, u32, u32)> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("无法解析图像头")?;
    let format = reader.format().map(map_format).unwrap_or(Format::Other);
    let (width, height) = reader.into_dimensions().context("无法读取图像尺寸")?;
    Ok((format, width, height))
}

/// Decode any supported image (JPEG/PNG/BMP/TIFF) into straight-alpha RGBA8,
/// optionally downscaling proportionally to fit within `thumbnail`.
pub(crate) fn decode_rgba(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
    thumbnail: Option<(u32, u32)>,
) -> Result<image::RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("无法打开图像解码器")?;
    reader.limits(make_limits(max_width, max_height, max_pixels));
    let decoder = reader.into_decoder().context("无法打开图像解码器")?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height, max_width, max_height, max_pixels)?;
    let decoded = image::DynamicImage::from_decoder(decoder)
        .context("图像解码失败")?
        .to_rgba8();
    if let Some((mw, mh)) = thumbnail
        && (width > mw || height > mh)
    {
        let ratio = (f64::from(mw) / f64::from(width)).min(f64::from(mh) / f64::from(height));
        let tw = ((f64::from(width) * ratio).round() as u32).clamp(1, mw);
        let th = ((f64::from(height) * ratio).round() as u32).clamp(1, mh);
        return Ok(image::imageops::resize(
            &decoded,
            tw,
            th,
            image::imageops::FilterType::Triangle,
        ));
    }
    Ok(decoded)
}

/// Decode any supported image into straight-alpha RGBA8, applying EXIF orientation.
pub(crate) fn decode_rgba_oriented(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<image::RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("无法打开图像解码器")?;
    reader.limits(make_limits(max_width, max_height, max_pixels));
    let mut decoder = reader.into_decoder().context("无法打开图像解码器")?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height, max_width, max_height, max_pixels)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded = image::DynamicImage::from_decoder(decoder).context("图像解码失败")?;
    decoded.apply_orientation(orientation);
    let rgba = decoded.to_rgba8();
    check_dimensions(
        rgba.width(),
        rgba.height(),
        max_width,
        max_height,
        max_pixels,
    )?;
    Ok(rgba)
}

/// Decode a PNG payload strictly.
pub(crate) fn decode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<image::RgbaImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(make_limits(max_width, max_height, max_pixels));
    let decoder = reader.into_decoder().context("无法打开 PNG 解码器")?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height, max_width, max_height, max_pixels)?;
    Ok(image::DynamicImage::from_decoder(decoder)
        .context("PNG 解码失败")?
        .to_rgba8())
}

/// Encode straight-alpha RGBA8 pixels to JPEG.
pub(crate) fn encode_jpeg(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    ensure!(
        width > 0 && height > 0 && rgba.len() == (width as usize) * (height as usize) * 4,
        "JPEG 编码缓冲尺寸不匹配"
    );
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(10, 100))
        .write_image(&rgb, width, height, ColorType::Rgb8.into())
        .context("JPEG 编码失败")?;
    Ok(out)
}

/// Encode tightly packed RGBA8 pixels into PNG.
pub(crate) fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    ensure!(
        width > 0 && height > 0 && rgba.len() == (width as usize) * (height as usize) * 4,
        "PNG 编码缓冲尺寸不匹配"
    );
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(rgba, width, height, ColorType::Rgba8.into())
        .context("PNG 编码失败")?;
    Ok(out)
}

/// Transcode between BMP and TIFF for cross-platform `public.tiff` clipboard sync.
pub(crate) fn transcode_bmp_tiff(
    bytes: &[u8],
    to_tiff: bool,
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<Vec<u8>> {
    let src_fmt = if to_tiff {
        ImageFormat::Bmp
    } else {
        ImageFormat::Tiff
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), src_fmt);
    reader.limits(make_limits(max_width, max_height, max_pixels));
    let decoder = reader.into_decoder().context("无法解析剪贴板图像")?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height, max_width, max_height, max_pixels)?;
    let rgba = image::DynamicImage::from_decoder(decoder)
        .context("解码剪贴板像素失败")?
        .to_rgba8();
    let mut out = Cursor::new(Vec::new());
    let dst_fmt = if to_tiff {
        ImageFormat::Tiff
    } else {
        ImageFormat::Bmp
    };
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut out, dst_fmt)
        .context("编码剪贴板图像失败")?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_png_roundtrip() {
        let mut rgba = vec![0u8; 64 * 32 * 4];
        for y in 0..32u32 {
            for x in 0..64u32 {
                let off = ((y * 64 + x) * 4) as usize;
                rgba[off] = (x * 4) as u8;
                rgba[off + 1] = (y * 8) as u8;
                rgba[off + 2] = 180;
                rgba[off + 3] = 255;
            }
        }
        let jpg = encode_jpeg(&rgba, 64, 32, 90).expect("encode jpeg");
        assert!(jpg.starts_with(&[0xFF, 0xD8]));
        assert_eq!(probe(&jpg).expect("probe jpeg"), (Format::Jpeg, 64, 32));
        let thumb = decode_rgba(&jpg, 1024, 1024, 1024 * 1024, Some((32, 32))).expect("thumb");
        assert_eq!(thumb.dimensions(), (32, 16));
        let png = encode_png(&rgba, 64, 32).expect("encode png");
        let img = decode_png(&png, 1024, 1024, 1024 * 1024).expect("decode png");
        assert_eq!(img.as_raw(), &rgba);
    }
}
