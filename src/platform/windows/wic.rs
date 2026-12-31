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
) -> Result<image::RgbaImage> {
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
    image::RgbaImage::from_raw(out_w, out_h, pixels.to_vec()).context("WIC 像素缓冲区尺寸不匹配")
}

/// Decode any WIC-supported image (JPEG/PNG/BMP/TIFF) into straight-alpha RGBA8,
/// optionally downscaling proportionally inside WIC to fit within `thumbnail`.
pub(crate) fn decode_rgba(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
    thumbnail: Option<(u32, u32)>,
) -> Result<image::RgbaImage> {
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
) -> Result<image::RgbaImage> {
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
    image::RgbaImage::from_raw(width, height, pixels.to_vec()).context("WIC 像素缓冲区尺寸不匹配")
}

/// Decode a PNG payload strictly using Windows' PNG decoder.
pub(crate) fn decode_png(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_pixels: u64,
) -> Result<image::RgbaImage> {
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
}
