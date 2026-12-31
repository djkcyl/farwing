//! Native Windows Imaging Component (WIC) via WinRT `Windows::Graphics::Imaging`.
//!
//! Replaces bundled third-party JPEG/TIFF/multi-format image codecs (`zune-jpeg`,
//! `tiff`, `fax`, `weezl`, `image::DynamicImage`) with OS-provided SIMD codecs.

use anyhow::{Context, Result, ensure};
use windows::{
    Foundation::{PropertyType, PropertyValue},
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapPropertySet, BitmapTransform, BitmapTypedValue, ColorManagementMode,
        ExifOrientationMode,
    },
    Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream},
    Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    core::HSTRING,
};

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
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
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

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        super::pin_mta();
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self(initialized)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn stream_from_bytes(bytes: &[u8]) -> Result<InMemoryRandomAccessStream> {
    let stream = InMemoryRandomAccessStream::new().context("创建 WinRT 内存流失败")?;
    let writer = DataWriter::CreateDataWriter(&stream).context("创建 WinRT DataWriter 失败")?;
    writer.WriteBytes(bytes).context("写入图像字节失败")?;
    writer.StoreAsync()?.join().context("提交图像字节失败")?;
    writer.FlushAsync()?.join().context("刷新图像字节失败")?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    Ok(stream)
}

fn bytes_from_stream(stream: &InMemoryRandomAccessStream) -> Result<Vec<u8>> {
    let size = usize::try_from(stream.Size()?).context("图像输出大小溢出")?;
    stream.Seek(0)?;
    let reader = DataReader::CreateDataReader(stream).context("创建 WinRT DataReader 失败")?;
    let loaded = reader
        .LoadAsync(u32::try_from(size).context("图像输出超过 4 GiB")?)?
        .join()
        .context("读取编码图像字节失败")? as usize;
    let mut out = vec![0u8; loaded];
    reader.ReadBytes(&mut out).context("复制编码图像字节失败")?;
    reader.DetachStream()?;
    Ok(out)
}

fn classify_codec(decoder: &BitmapDecoder) -> Result<Format> {
    let codec = decoder.DecoderInformation()?.CodecId()?;
    if codec == BitmapDecoder::JpegDecoderId()? {
        Ok(Format::Jpeg)
    } else if codec == BitmapDecoder::PngDecoderId()? {
        Ok(Format::Png)
    } else if codec == BitmapDecoder::BmpDecoderId()? {
        Ok(Format::Bmp)
    } else if codec == BitmapDecoder::TiffDecoderId()? {
        Ok(Format::Tiff)
    } else {
        Ok(Format::Other)
    }
}

/// Inspect image container format and dimensions without decoding pixel data.
pub(crate) fn probe(bytes: &[u8]) -> Result<(Format, u32, u32)> {
    let _com = ComGuard::init();
    let stream = stream_from_bytes(bytes)?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?
        .join()
        .context("无法解析图像头")?;
    let format = classify_codec(&decoder)?;
    let width = decoder.PixelWidth()?;
    let height = decoder.PixelHeight()?;
    Ok((format, width, height))
}

fn decode_with_decoder(
    decoder: &BitmapDecoder,
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
    thumbnail: Option<(u32, u32)>,
) -> Result<RgbaImage> {
    let width = decoder.PixelWidth()?;
    let height = decoder.PixelHeight()?;
    ensure!(
        width > 0
            && height > 0
            && width <= max_width
            && height <= max_height
            && u64::from(width) * u64::from(height) <= max_pixels,
        "图像分辨率超出允许范围 ({width}x{height})"
    );
    let transform = BitmapTransform::new()?;
    let (out_w, out_h) = match thumbnail {
        Some((mw, mh)) if width > mw || height > mh => {
            let ratio = (f64::from(mw) / f64::from(width)).min(f64::from(mh) / f64::from(height));
            let tw = ((f64::from(width) * ratio).round() as u32).clamp(1, mw);
            let th = ((f64::from(height) * ratio).round() as u32).clamp(1, mh);
            transform.SetScaledWidth(tw)?;
            transform.SetScaledHeight(th)?;
            transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
            (tw, th)
        }
        _ => (width, height),
    };
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()
        .context("WIC 解码像素失败")?
        .DetachPixelData()
        .context("提取 WIC 解码像素失败")?;
    RgbaImage::from_raw(out_w, out_h, pixels.to_vec()).context("WIC 像素缓冲区尺寸不匹配")
}

/// Decode any WIC-supported image (JPEG/PNG/BMP/TIFF) into straight-alpha RGBA8,
/// optionally downscaling proportionally inside WIC to fit within `thumbnail`.
pub(crate) fn decode_rgba(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
    thumbnail: Option<(u32, u32)>,
) -> Result<RgbaImage> {
    let _com = ComGuard::init();
    let stream = stream_from_bytes(bytes)?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?
        .join()
        .context("无法打开图像解码器")?;
    decode_with_decoder(&decoder, max_width, max_height, max_pixels, thumbnail)
}

/// Decode any WIC-supported image (JPEG/PNG/BMP/TIFF) into straight-alpha RGBA8,
/// applying EXIF orientation so rotated photos/wallpapers display upright.
pub(crate) fn decode_rgba_oriented(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<RgbaImage> {
    let _com = ComGuard::init();
    let stream = stream_from_bytes(bytes)?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?
        .join()
        .context("无法打开图像解码器")?;
    let width = decoder.OrientedPixelWidth()?;
    let height = decoder.OrientedPixelHeight()?;
    ensure!(
        width > 0
            && height > 0
            && width <= max_width
            && height <= max_height
            && u64::from(width) * u64::from(height) <= max_pixels,
        "图像分辨率超出允许范围 ({width}x{height})"
    );
    let transform = BitmapTransform::new()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()
        .context("WIC 解码像素失败")?
        .DetachPixelData()
        .context("提取 WIC 解码像素失败")?;
    RgbaImage::from_raw(width, height, pixels.to_vec()).context("WIC 像素缓冲区尺寸不匹配")
}

/// Decode a PNG payload strictly using Windows' PNG decoder.
pub(crate) fn decode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<RgbaImage> {
    let _com = ComGuard::init();
    let stream = stream_from_bytes(bytes)?;
    let decoder = BitmapDecoder::CreateWithIdAsync(BitmapDecoder::PngDecoderId()?, &stream)?
        .join()
        .context("无法打开 PNG 解码器")?;
    decode_with_decoder(&decoder, max_width, max_height, max_pixels, None)
}

/// Encode straight-alpha RGBA8 pixels directly to JPEG using Windows WIC.
pub(crate) fn encode_jpeg(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let _com = ComGuard::init();
    let stream = InMemoryRandomAccessStream::new().context("创建 JPEG 输出流失败")?;
    let props = BitmapPropertySet::new()?;
    let q = (f32::from(quality.clamp(10, 100)) / 100.0).clamp(0.1, 1.0);
    let value = BitmapTypedValue::Create(&PropertyValue::CreateSingle(q)?, PropertyType::Single)?;
    props.Insert(&HSTRING::from("ImageQuality"), &value)?;
    let encoder =
        BitmapEncoder::CreateWithEncodingOptionsAsync(BitmapEncoder::JpegEncoderId()?, &stream, &props)?
            .join()
            .context("创建 WIC JPEG 编码器失败")?;
    encoder
        .SetPixelData(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Ignore,
            width,
            height,
            96.0,
            96.0,
            rgba,
        )
        .context("写入 JPEG 像素失败")?;
    encoder
        .FlushAsync()?
        .join()
        .context("完成 JPEG 编码失败")?;
    bytes_from_stream(&stream)
}

/// Encode tightly packed RGBA8 pixels into PNG via native Windows Imaging Component.
pub(crate) fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    ensure!(
        width > 0 && height > 0 && rgba.len() == (width as usize) * (height as usize) * 4,
        "PNG 编码缓冲尺寸不匹配"
    );
    let _com = ComGuard::init();
    let stream = InMemoryRandomAccessStream::new()?;
    let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &stream)?
        .join()
        .context("创建 WIC PNG 编码器失败")?;
    encoder
        .SetPixelData(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            width,
            height,
            96.0,
            96.0,
            rgba,
        )
        .context("写入 PNG 像素失败")?;
    encoder
        .FlushAsync()?
        .join()
        .context("完成 PNG 编码失败")?;
    bytes_from_stream(&stream)
}

/// Transcode between BMP and TIFF for cross-platform `public.tiff` clipboard sync.
pub(crate) fn transcode_bmp_tiff(
    bytes: &[u8],
    to_tiff: bool,
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<Vec<u8>> {
    let _com = ComGuard::init();
    let in_stream = stream_from_bytes(bytes)?;
    let dec_id = if to_tiff {
        BitmapDecoder::BmpDecoderId()?
    } else {
        BitmapDecoder::TiffDecoderId()?
    };
    let decoder = BitmapDecoder::CreateWithIdAsync(dec_id, &in_stream)?
        .join()
        .context("无法解析剪贴板图像")?;
    let width = decoder.PixelWidth()?;
    let height = decoder.PixelHeight()?;
    ensure!(
        width > 0
            && height > 0
            && width <= max_width
            && height <= max_height
            && u64::from(width) * u64::from(height) <= max_pixels,
        "剪贴板图像分辨率超出限制 ({width}x{height})"
    );
    let transform = BitmapTransform::new()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()
        .context("解码剪贴板像素失败")?
        .DetachPixelData()?;
    let out_stream = InMemoryRandomAccessStream::new()?;
    let enc_id = if to_tiff {
        BitmapEncoder::TiffEncoderId()?
    } else {
        BitmapEncoder::BmpEncoderId()?
    };
    let encoder = BitmapEncoder::CreateAsync(enc_id, &out_stream)?
        .join()
        .context("创建剪贴板图像编码器失败")?;
    encoder.SetPixelData(
        BitmapPixelFormat::Bgra8,
        BitmapAlphaMode::Straight,
        width,
        height,
        96.0,
        96.0,
        &pixels,
    )?;
    encoder.FlushAsync()?.join()?;
    bytes_from_stream(&out_stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_encode_probe_decode_roundtrip() {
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
        let (fmt, w, h) = probe(&jpg).expect("probe jpeg");
        assert_eq!((fmt, w, h), (Format::Jpeg, 64, 32));
        let decoded = decode_rgba(&jpg, 1024, 1024, 1024 * 1024, None).expect("decode jpeg");
        assert_eq!(decoded.dimensions(), (64, 32));
        let thumb =
            decode_rgba(&jpg, 1024, 1024, 1024 * 1024, Some((32, 32))).expect("thumbnail jpeg");
        assert_eq!(thumb.dimensions(), (32, 16));
        assert!(decode_rgba(&jpg, 32, 32, 1024, None).is_err());
    }

    #[test]
    fn png_and_bmp_tiff_roundtrip() {
        let icon = include_bytes!("../../../assets/icon-256.png");
        let (fmt, w, h) = probe(icon).expect("probe png");
        assert_eq!((fmt, w, h), (Format::Png, 256, 256));
        let img = decode_png(icon, 512, 512, 512 * 512).expect("decode png");
        assert_eq!(img.dimensions(), (256, 256));
        let reencoded = encode_png(img.as_raw(), 256, 256).expect("encode png");
        assert!(reencoded.starts_with(b"\x89PNG\r\n\x1a\n"));
        let img2 = decode_png(&reencoded, 512, 512, 512 * 512).expect("decode reencoded png");
        assert_eq!(img2.dimensions(), (256, 256));
        assert_eq!(img2.as_raw(), img.as_raw());

        // Build a minimal valid 4x2 32-bit BGRA BMP via WIC, transcode BMP -> TIFF -> BMP.
        let _com = ComGuard::init();
        let stream = InMemoryRandomAccessStream::new().unwrap();
        let enc = BitmapEncoder::CreateAsync(BitmapEncoder::BmpEncoderId().unwrap(), &stream)
            .unwrap()
            .join()
            .unwrap();
        let px = vec![100u8; 4 * 2 * 4];
        enc.SetPixelData(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Straight,
            4,
            2,
            96.0,
            96.0,
            &px,
        )
        .unwrap();
        enc.FlushAsync().unwrap().join().unwrap();
        let bmp = bytes_from_stream(&stream).unwrap();
        assert!(bmp.starts_with(b"BM"));

        let tiff = transcode_bmp_tiff(&bmp, true, 1024, 1024, 1024 * 1024).expect("bmp->tiff");
        assert!(tiff.starts_with(b"II*\0") || tiff.starts_with(b"MM\0*"));
        let bmp2 = transcode_bmp_tiff(&tiff, false, 1024, 1024, 1024 * 1024).expect("tiff->bmp");
        assert!(bmp2.starts_with(b"BM"));
        let (fmt2, w2, h2) = probe(&bmp2).expect("probe bmp2");
        assert_eq!((fmt2, w2, h2), (Format::Bmp, 4, 2));
    }

    #[test]
    fn cross_thread_mta_uninit_preserves_winrt_factory_cache() {
        let rgba = vec![0x80u8; 16 * 16 * 4];
        let rgba1 = rgba.clone();
        std::thread::spawn(move || {
            let jpg = encode_jpeg(&rgba1, 16, 16, 85).expect("thread 1 encode jpeg");
            assert!(jpg.starts_with(&[0xFF, 0xD8]));
        })
        .join()
        .expect("thread 1 join");

        std::thread::spawn(move || {
            let png = encode_png(&rgba, 16, 16).expect("thread 2 encode png");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        })
        .join()
        .expect("thread 2 join");
    }

    #[test]
    fn rgba_image_crop_resize_and_overlay() {
        let solid = |w: u32, h: u32, px: [u8; 4]| {
            RgbaImage::from_raw(w, h, px.repeat((w * h) as usize)).unwrap()
        };
        let mut base = solid(8, 8, [10, 20, 30, 255]);
        let patch = solid(4, 4, [200, 100, 50, 128]);
        base.overlay(&patch, 2, 2);
        // Untouched corner stays base color.
        assert_eq!(base.pixel(0, 0), [10, 20, 30, 255]);
        // Blended center pixel moves toward patch color while remaining opaque.
        let blended = base.pixel(3, 3);
        assert!(blended[0] > 90 && blended[0] < 120);
        assert_eq!(blended[3], 255);

        let cropped = base.crop(2, 2, 4, 4);
        assert_eq!(cropped.dimensions(), (4, 4));
        assert_eq!(cropped.pixel(1, 1), blended);

        let resized_bi = base.resize_bilinear(4, 4);
        assert_eq!(resized_bi.dimensions(), (4, 4));
        let resized_l3 = base.resize_lanczos3(16, 16);
        assert_eq!(resized_l3.dimensions(), (16, 16));

        // Premultiplied resize should not bleed RGB from transparent pixels.
        let mut cursor = solid(4, 4, [0, 0, 0, 0]);
        *cursor.pixel_mut(1, 1) = [255, 255, 255, 255];
        *cursor.pixel_mut(2, 1) = [255, 255, 255, 255];
        *cursor.pixel_mut(1, 2) = [255, 255, 255, 255];
        *cursor.pixel_mut(2, 2) = [255, 255, 255, 255];
        let scaled = cursor.resize_premultiplied_bilinear(8, 8);
        assert_eq!(scaled.len(), 8 * 8 * 4);
        // Semi-transparent edge pixels retain pure white RGB (255, 255, 255), no dark halo.
        for chunk in scaled.chunks_exact(4) {
            if chunk[3] > 0 {
                assert!(chunk[0] >= 250 && chunk[1] >= 250 && chunk[2] >= 250);
            }
        }
    }
}
