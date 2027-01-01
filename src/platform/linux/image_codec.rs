//! Linux image container probing, decoding, and encoding backed by the `image` crate.
//! Mirrors `platform::windows::wic` so shared callers use `crate::platform::image_codec`.

use anyhow::{Context, Result, ensure};
use image::{ColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

/// Lightweight tightly-packed straight-alpha RGBA8 image buffer.
/// Replaces the `image` crate for all host/viewer/MCP pixel operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RgbaImage {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl RgbaImage {
    pub(crate) fn from_raw(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        (data.len() == expected).then_some(Self {
            width,
            height,
            data,
        })
    }

    pub(crate) const fn width(&self) -> u32 {
        self.width
    }

    pub(crate) const fn height(&self) -> u32 {
        self.height
    }

    pub(crate) const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn as_raw(&self) -> &[u8] {
        &self.data
    }

    pub(crate) fn into_raw(self) -> Vec<u8> {
        self.data
    }

    #[inline]
    pub(crate) fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.data[off],
            self.data[off + 1],
            self.data[off + 2],
            self.data[off + 3],
        ]
    }

    #[inline]
    pub(crate) fn pixel_mut(&mut self, x: u32, y: u32) -> &mut [u8; 4] {
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        (&mut self.data[off..off + 4]).try_into().unwrap()
    }

    pub(crate) fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Self {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let width = width.min(self.width - x);
        let height = height.min(self.height - y);
        let src_stride = (self.width as usize) * 4;
        let dst_stride = (width as usize) * 4;
        let x_off = (x as usize) * 4;
        let mut data = vec![0u8; dst_stride * (height as usize)];
        for row in 0..(height as usize) {
            let s0 = (y as usize + row) * src_stride + x_off;
            data[row * dst_stride..(row + 1) * dst_stride]
                .copy_from_slice(&self.data[s0..s0 + dst_stride]);
        }
        Self {
            width,
            height,
            data,
        }
    }

    pub(crate) fn resize_bilinear(&self, new_width: u32, new_height: u32) -> Self {
        resize_rgba_bilinear(
            &self.data,
            self.width,
            self.height,
            (0, 0, self.width, self.height),
            new_width,
            new_height,
        )
    }

    pub(crate) fn resize_lanczos3(&self, new_width: u32, new_height: u32) -> Self {
        if new_width == self.width && new_height == self.height {
            return self.clone();
        }
        if self.width == 0 || self.height == 0 || new_width == 0 || new_height == 0 {
            return Self {
                width: new_width,
                height: new_height,
                data: vec![0u8; (new_width as usize) * (new_height as usize) * 4],
            };
        }
        let sw = self.width as usize;
        let sh = self.height as usize;
        let dw = new_width as usize;
        let dh = new_height as usize;
        let h_taps = build_filter_taps(sw, dw, 3.0, lanczos3_weight);
        let v_taps = build_filter_taps(sh, dh, 3.0, lanczos3_weight);
        // Horizontal pass into f32 intermediate buffer (sh x dw x 4)
        let mut tmp = vec![0.0f32; sh * dw * 4];
        for y in 0..sh {
            let src_row = &self.data[y * sw * 4..(y + 1) * sw * 4];
            let dst_row = &mut tmp[y * dw * 4..(y + 1) * dw * 4];
            for (dx, tap) in h_taps.iter().enumerate() {
                let mut acc = [0.0f32; 4];
                for &(sx, w) in tap {
                    let p = &src_row[sx * 4..sx * 4 + 4];
                    acc[0] += f32::from(p[0]) * w;
                    acc[1] += f32::from(p[1]) * w;
                    acc[2] += f32::from(p[2]) * w;
                    acc[3] += f32::from(p[3]) * w;
                }
                dst_row[dx * 4..dx * 4 + 4].copy_from_slice(&acc);
            }
        }
        // Vertical pass into final RGBA8 buffer (dh x dw x 4)
        let mut out = vec![0u8; dh * dw * 4];
        for (dy, tap) in v_taps.iter().enumerate() {
            let dst_row = &mut out[dy * dw * 4..(dy + 1) * dw * 4];
            for dx in 0..dw {
                let mut acc = [0.0f32; 4];
                for &(sy, w) in tap {
                    let p = &tmp[(sy * dw + dx) * 4..(sy * dw + dx) * 4 + 4];
                    acc[0] += p[0] * w;
                    acc[1] += p[1] * w;
                    acc[2] += p[2] * w;
                    acc[3] += p[3] * w;
                }
                let d = &mut dst_row[dx * 4..dx * 4 + 4];
                d[0] = acc[0].round().clamp(0.0, 255.0) as u8;
                d[1] = acc[1].round().clamp(0.0, 255.0) as u8;
                d[2] = acc[2].round().clamp(0.0, 255.0) as u8;
                d[3] = acc[3].round().clamp(0.0, 255.0) as u8;
            }
        }
        Self {
            width: new_width,
            height: new_height,
            data: out,
        }
    }

    /// Resizes straight-alpha RGBA8 in premultiplied f32 space with a Triangle
    /// filter so transparent cursor edges do not pick up dark/colored fringes,
    /// then unpremultiplies back to straight RGBA8.
    pub(crate) fn resize_premultiplied_bilinear(&self, new_width: u32, new_height: u32) -> Vec<u8> {
        if self.width == new_width && self.height == new_height {
            return self.data.clone();
        }
        let sw = self.width as usize;
        let sh = self.height as usize;
        let dw = new_width as usize;
        let dh = new_height as usize;
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
            return vec![0u8; dw * dh * 4];
        }
        let h_taps = build_filter_taps(sw, dw, 1.0, triangle_weight);
        let v_taps = build_filter_taps(sh, dh, 1.0, triangle_weight);
        let mut premul = vec![0.0f32; sw * sh * 4];
        for (src, dst) in self.data.chunks_exact(4).zip(premul.chunks_exact_mut(4)) {
            let a = f32::from(src[3]) / 255.0;
            dst[0] = f32::from(src[0]) / 255.0 * a;
            dst[1] = f32::from(src[1]) / 255.0 * a;
            dst[2] = f32::from(src[2]) / 255.0 * a;
            dst[3] = a;
        }
        let mut tmp = vec![0.0f32; sh * dw * 4];
        for y in 0..sh {
            let src_row = &premul[y * sw * 4..(y + 1) * sw * 4];
            let dst_row = &mut tmp[y * dw * 4..(y + 1) * dw * 4];
            for (dx, tap) in h_taps.iter().enumerate() {
                let mut acc = [0.0f32; 4];
                for &(sx, w) in tap {
                    let p = &src_row[sx * 4..sx * 4 + 4];
                    acc[0] += p[0] * w;
                    acc[1] += p[1] * w;
                    acc[2] += p[2] * w;
                    acc[3] += p[3] * w;
                }
                dst_row[dx * 4..dx * 4 + 4].copy_from_slice(&acc);
            }
        }
        let mut out = Vec::with_capacity(dh * dw * 4);
        for tap in &v_taps {
            for dx in 0..dw {
                let mut acc = [0.0f32; 4];
                for &(sy, w) in tap {
                    let p = &tmp[(sy * dw + dx) * 4..(sy * dw + dx) * 4 + 4];
                    acc[0] += p[0] * w;
                    acc[1] += p[1] * w;
                    acc[2] += p[2] * w;
                    acc[3] += p[3] * w;
                }
                let alpha = (acc[3] * 255.0).round().clamp(0.0, 255.0) as u8;
                for c in &acc[..3] {
                    out.push(if alpha == 0 {
                        0
                    } else {
                        (c / acc[3] * 255.0).round().clamp(0.0, 255.0) as u8
                    });
                }
                out.push(alpha);
            }
        }
        out
    }

    /// Porter-Duff source-over straight-alpha compositing (matches `image::imageops::overlay`).
    pub(crate) fn overlay(&mut self, top: &Self, x: i64, y: i64) {
        let bw = i64::from(self.width);
        let bh = i64::from(self.height);
        for ty in 0..i64::from(top.height) {
            let dy = y + ty;
            if dy < 0 || dy >= bh {
                continue;
            }
            for tx in 0..i64::from(top.width) {
                let dx = x + tx;
                if dx < 0 || dx >= bw {
                    continue;
                }
                let tp = top.pixel(tx as u32, ty as u32);
                let sa = f32::from(tp[3]) / 255.0;
                if sa <= 0.0 {
                    continue;
                }
                let bp = self.pixel_mut(dx as u32, dy as u32);
                if tp[3] == 255 {
                    *bp = tp;
                    continue;
                }
                let da = f32::from(bp[3]) / 255.0;
                let out_a = sa + da * (1.0 - sa);
                if out_a <= 0.0 {
                    *bp = [0, 0, 0, 0];
                } else {
                    for c in 0..3 {
                        let blended =
                            (f32::from(tp[c]) * sa + f32::from(bp[c]) * da * (1.0 - sa)) / out_a;
                        bp[c] = blended.round().clamp(0.0, 255.0) as u8;
                    }
                    bp[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

#[inline]
fn triangle_weight(x: f32) -> f32 {
    let a = x.abs();
    if a < 1.0 { 1.0 - a } else { 0.0 }
}

#[inline]
fn lanczos3_weight(x: f32) -> f32 {
    let a = x.abs();
    if a < 1e-6 {
        1.0
    } else if a < 3.0 {
        let px = std::f32::consts::PI * a;
        let px3 = px / 3.0;
        (px.sin() / px) * (px3.sin() / px3)
    } else {
        0.0
    }
}

fn build_filter_taps(
    src_len: usize,
    dst_len: usize,
    support: f32,
    kernel: fn(f32) -> f32,
) -> Vec<Vec<(usize, f32)>> {
    let ratio = src_len as f32 / dst_len as f32;
    let scale = ratio.max(1.0);
    let radius = support * scale;
    let mut all = Vec::with_capacity(dst_len);
    for d in 0..dst_len {
        let center = (d as f32 + 0.5) * ratio - 0.5;
        let left = (center - radius).ceil().max(0.0) as usize;
        let right = ((center + radius).floor() as isize)
            .min(src_len as isize - 1)
            .max(left as isize) as usize;
        let mut taps = Vec::with_capacity(right - left + 1);
        let mut sum = 0.0f32;
        for s in left..=right {
            let w = kernel((s as f32 - center) / scale);
            if w != 0.0 {
                taps.push((s, w));
                sum += w;
            }
        }
        if sum.abs() > 1e-9 {
            let inv = 1.0 / sum;
            for (_, w) in &mut taps {
                *w *= inv;
            }
        } else {
            let nearest = (center.round().clamp(0.0, (src_len - 1) as f32)) as usize;
            taps.clear();
            taps.push((nearest, 1.0));
        }
        all.push(taps);
    }
    all
}

/// Crops and resizes a borrowed tightly-packed RGBA8 buffer directly via a
/// separable Triangle filter (matches `image::imageops::FilterType::Triangle`).
pub(crate) fn resize_rgba_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    crop: (u32, u32, u32, u32),
    dst_w: u32,
    dst_h: u32,
) -> RgbaImage {
    let (cx, cy, cw, ch) = crop;
    let cx = cx.min(src_w) as usize;
    let cy = cy.min(src_h) as usize;
    let cw = cw.min(src_w - cx as u32) as usize;
    let ch = ch.min(src_h - cy as u32) as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if cw == 0 || ch == 0 || dw == 0 || dh == 0 {
        return RgbaImage {
            width: dst_w,
            height: dst_h,
            data: vec![0u8; dw * dh * 4],
        };
    }
    let src_stride = (src_w as usize) * 4;
    let h_taps = build_filter_taps(cw, dw, 1.0, triangle_weight);
    let v_taps = build_filter_taps(ch, dh, 1.0, triangle_weight);
    let mut tmp = vec![0.0f32; ch * dw * 4];
    for y in 0..ch {
        let row_off = (cy + y) * src_stride + cx * 4;
        let src_row = &src[row_off..row_off + cw * 4];
        let dst_row = &mut tmp[y * dw * 4..(y + 1) * dw * 4];
        for (dx, tap) in h_taps.iter().enumerate() {
            let mut acc = [0.0f32; 4];
            for &(sx, w) in tap {
                let p = &src_row[sx * 4..sx * 4 + 4];
                acc[0] += f32::from(p[0]) * w;
                acc[1] += f32::from(p[1]) * w;
                acc[2] += f32::from(p[2]) * w;
                acc[3] += f32::from(p[3]) * w;
            }
            dst_row[dx * 4..dx * 4 + 4].copy_from_slice(&acc);
        }
    }
    let mut out = vec![0u8; dh * dw * 4];
    for (dy, tap) in v_taps.iter().enumerate() {
        let dst_row = &mut out[dy * dw * 4..(dy + 1) * dw * 4];
        for dx in 0..dw {
            let mut acc = [0.0f32; 4];
            for &(sy, w) in tap {
                let p = &tmp[(sy * dw + dx) * 4..(sy * dw + dx) * 4 + 4];
                acc[0] += p[0] * w;
                acc[1] += p[1] * w;
                acc[2] += p[2] * w;
                acc[3] += p[3] * w;
            }
            let d = &mut dst_row[dx * 4..dx * 4 + 4];
            d[0] = acc[0].round().clamp(0.0, 255.0) as u8;
            d[1] = acc[1].round().clamp(0.0, 255.0) as u8;
            d[2] = acc[2].round().clamp(0.0, 255.0) as u8;
            d[3] = acc[3].round().clamp(0.0, 255.0) as u8;
        }
    }
    RgbaImage {
        width: dst_w,
        height: dst_h,
        data: out,
    }
}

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
) -> Result<RgbaImage> {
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
    let img = RgbaImage::from_raw(decoded.width(), decoded.height(), decoded.into_raw())
        .context("像素缓冲区尺寸不匹配")?;
    if let Some((mw, mh)) = thumbnail
        && (width > mw || height > mh)
    {
        let ratio = (f64::from(mw) / f64::from(width)).min(f64::from(mh) / f64::from(height));
        let tw = ((f64::from(width) * ratio).round() as u32).clamp(1, mw);
        let th = ((f64::from(height) * ratio).round() as u32).clamp(1, mh);
        return Ok(img.resize_bilinear(tw, th));
    }
    Ok(img)
}

/// Decode any supported image into straight-alpha RGBA8, applying EXIF orientation.
pub(crate) fn decode_rgba_oriented(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<RgbaImage> {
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
    RgbaImage::from_raw(rgba.width(), rgba.height(), rgba.into_raw())
        .context("像素缓冲区尺寸不匹配")
}

/// Decode a PNG payload strictly.
pub(crate) fn decode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<RgbaImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(make_limits(max_width, max_height, max_pixels));
    let decoder = reader.into_decoder().context("无法打开 PNG 解码器")?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height, max_width, max_height, max_pixels)?;
    let rgba = image::DynamicImage::from_decoder(decoder)
        .context("PNG 解码失败")?
        .to_rgba8();
    RgbaImage::from_raw(rgba.width(), rgba.height(), rgba.into_raw())
        .context("PNG 像素缓冲区尺寸不匹配")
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
