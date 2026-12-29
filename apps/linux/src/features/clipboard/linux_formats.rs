//! Linux MIME ↔ Windows clipboard representations carried by CLIPBOARD v2.
use super::*;
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, Limits,
    codecs::{
        bmp::{BmpDecoder, BmpEncoder},
        png::{PngDecoder, PngEncoder},
    },
};
use std::io::{Cursor, Write as _};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;
const HTML_FORMAT: &str = "HTML Format";
const RTF_FORMAT: &str = "Rich Text Format";
const PNG_FORMAT: &str = "PNG";

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &str = "text/html";
const RTF: &str = "text/rtf";
const PNG: &str = "image/png";

const MAX_IMAGE_DIMENSION: u32 = 16_384;

/// Registered IDs are local to Windows; the wire uses the name to resolve them.
pub(super) fn outgoing(mime: &str) -> &'static [(u32, &'static str)] {
    if mime == "UTF8_STRING" || utf8_mime(mime, "text/plain") {
        &[(CF_UNICODETEXT, "")]
    } else if utf8_mime(mime, HTML) {
        &[(0, HTML_FORMAT)]
    } else if mime.eq_ignore_ascii_case(RTF) || mime.eq_ignore_ascii_case("application/rtf") {
        &[(0, RTF_FORMAT)]
    } else if mime.eq_ignore_ascii_case(PNG) {
        &[(0, PNG_FORMAT), (CF_DIB, "")]
    } else {
        &[]
    }
}

fn utf8_mime(mime: &str, media_type: &str) -> bool {
    match mime.split_once(';') {
        None => mime.eq_ignore_ascii_case(media_type),
        Some((kind, parameter)) => {
            kind.trim().eq_ignore_ascii_case(media_type)
                && parameter.split_once('=').is_some_and(|(name, value)| {
                    let value = value.trim();
                    name.trim().eq_ignore_ascii_case("charset")
                        && (value.eq_ignore_ascii_case("utf-8")
                            || value.eq_ignore_ascii_case("\"utf-8\""))
                })
        }
    }
}

enum WindowsFormat {
    UnicodeText,
    Html,
    Rtf,
    Png,
    Dib,
}

impl WindowsFormat {
    fn from_wire(format: &Format) -> Option<Self> {
        let name = &format.name;
        Some(if name.is_empty() {
            match format.id {
                CF_UNICODETEXT => Self::UnicodeText,
                CF_DIB | CF_DIBV5 => Self::Dib,
                _ => return None,
            }
        } else if name.eq_ignore_ascii_case(HTML_FORMAT) {
            Self::Html
        } else if name.eq_ignore_ascii_case(RTF_FORMAT) {
            Self::Rtf
        } else if name.eq_ignore_ascii_case(PNG_FORMAT) {
            Self::Png
        } else {
            return None;
        })
    }
}

/// One MIME per Windows format. When several offers provide `image/png`,
/// prefer registered `PNG`, then `CF_DIBV5` (explicit alpha), then `CF_DIB`.
pub(super) fn incoming(format: &Format) -> Option<&'static str> {
    Some(match WindowsFormat::from_wire(format)? {
        WindowsFormat::UnicodeText => TEXT,
        WindowsFormat::Html => HTML,
        WindowsFormat::Rtf => RTF,
        WindowsFormat::Png | WindowsFormat::Dib => PNG,
    })
}

pub(super) fn encode(mime: &str, format: &Format, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= MAX_DATA, "Clipboard data is too large");
    ensure!(
        outgoing(mime).iter().any(|&(id, name)| {
            if format.name.is_empty() {
                name.is_empty() && id == format.id
            } else {
                format.name.eq_ignore_ascii_case(name)
            }
        }),
        "Unsupported clipboard MIME/Windows format pair"
    );
    let bytes = match WindowsFormat::from_wire(format) {
        Some(WindowsFormat::UnicodeText) => encode_text(data)?,
        Some(WindowsFormat::Html) => encode_html(data)?,
        Some(WindowsFormat::Rtf) => {
            let mut bytes = rtf(data)?.to_vec();
            bytes.push(0);
            bytes
        }
        Some(WindowsFormat::Png) => {
            // Preserve PNG bytes (including alpha, profiles, and bit depth).
            png_decoder(data)?;
            data.to_vec()
        }
        Some(WindowsFormat::Dib) => png_to_dib(data)?,
        None => bail!("Unsupported Windows clipboard format"),
    };
    ensure!(bytes.len() <= MAX_DATA, "Clipboard data is too large");
    Ok(bytes)
}

pub(super) fn decode(format: &Format, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= MAX_DATA, "Clipboard data is too large");
    let bytes = match WindowsFormat::from_wire(format) {
        Some(WindowsFormat::UnicodeText) => decode_text(data)?,
        Some(WindowsFormat::Html) => decode_html(data)?.to_vec(),
        Some(WindowsFormat::Rtf) => {
            // Like CF_UNICODETEXT, the HGLOBAL can contain bytes after its terminator.
            let body = data.split(|&byte| byte == 0).next().unwrap_or_default();
            rtf(body)?.to_vec()
        }
        Some(WindowsFormat::Png) => {
            png_decoder(data)?;
            data.to_vec()
        }
        Some(WindowsFormat::Dib) => dib_to_png(data)?,
        None => bail!("Unsupported Windows clipboard format"),
    };
    ensure!(bytes.len() <= MAX_DATA, "Clipboard data is too large");
    Ok(bytes)
}

fn utf8_without_nul(data: &[u8]) -> Result<&str> {
    ensure!(!data.contains(&0), "Clipboard text contains NUL");
    Ok(std::str::from_utf8(data)?)
}

fn encode_text(data: &[u8]) -> Result<Vec<u8>> {
    let text = utf8_without_nul(data)?;
    let mut bytes = Vec::new();
    for (i, ch) in text.char_indices() {
        if ch == '\n' && (i == 0 || data[i - 1] != b'\r') {
            bytes.extend_from_slice(&[b'\r', 0]);
        }
        for unit in ch.encode_utf16(&mut [0; 2]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        ensure!(bytes.len() + 2 <= MAX_DATA, "Clipboard data is too large");
    }
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

fn decode_text(data: &[u8]) -> Result<Vec<u8>> {
    let mut units = Vec::new();
    for &unit in data.as_chunks::<2>().0 {
        let unit = u16::from_le_bytes(unit);
        if unit == 0 {
            // The HGLOBAL allocation can include padding after the terminator.
            return Ok(String::from_utf16(&units)?
                .replace("\r\n", "\n")
                .into_bytes());
        }
        units.push(unit);
    }
    bail!("CF_UNICODETEXT is missing its terminator")
}

const HTML_FIELDS: [&str; 4] = ["StartHTML", "EndHTML", "StartFragment", "EndFragment"];

fn encode_html(data: &[u8]) -> Result<Vec<u8>> {
    utf8_without_nul(data)?;
    const VERSION: &[u8] = b"Version:1.0\r\n";
    const BEFORE: &[u8] = b"<html><body><!--StartFragment-->";
    const AFTER: &[u8] = b"<!--EndFragment--></body></html>";
    // Each header field has a colon, ten decimal digits and CRLF.
    let start_html = VERSION.len()
        + HTML_FIELDS
            .iter()
            .map(|name| name.len() + 13)
            .sum::<usize>();
    let start_fragment = start_html + BEFORE.len();
    let end_fragment = start_fragment + data.len();
    let end_html = end_fragment + AFTER.len();
    ensure!(end_html + 1 <= MAX_DATA, "Clipboard data is too large");
    let mut bytes = Vec::with_capacity(end_html + 1);
    bytes.extend_from_slice(VERSION);
    for (field, offset) in
        HTML_FIELDS
            .into_iter()
            .zip([start_html, end_html, start_fragment, end_fragment])
    {
        write!(&mut bytes, "{field}:{offset:010}\r\n")?;
    }
    bytes.extend_from_slice(BEFORE);
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(AFTER);
    bytes.push(0);
    Ok(bytes)
}

fn decode_html(data: &[u8]) -> Result<&[u8]> {
    ensure!(data.starts_with(b"Version:"), "Invalid CF_HTML header");
    let mut offsets = [None; 4];
    let mut header_end = 0;
    for line in data.split_inclusive(|&byte| matches!(byte, b'\r' | b'\n')) {
        header_end += line.len();
        let mut parts = line.trim_ascii_end().splitn(2, |&byte| byte == b':');
        let field = parts.next().unwrap_or_default();
        if field.is_empty() {
            continue;
        }
        let Some(value) = parts.next() else { break };
        if !field.iter().all(u8::is_ascii_alphanumeric) {
            break;
        }
        if let Some(i) = HTML_FIELDS.iter().position(|name| name.as_bytes() == field) {
            offsets[i] = Some(std::str::from_utf8(value.trim_ascii())?.parse::<i64>()?);
        }
        if offsets.iter().all(Option::is_some) {
            break;
        }
    }
    let [Some(start_html), Some(end_html), Some(start), Some(end)] = offsets else {
        bail!("CF_HTML is missing its offsets");
    };
    let (start, end) = (usize::try_from(start)?, usize::try_from(end)?);
    ensure!(start >= header_end, "Invalid CF_HTML fragment offset");
    if (start_html, end_html) != (-1, -1) {
        let (start_html, end_html) = (usize::try_from(start_html)?, usize::try_from(end_html)?);
        ensure!(
            header_end <= start_html
                && start_html <= start
                && end <= end_html
                && end_html <= data.len(),
            "Invalid CF_HTML context offsets"
        );
    }
    let fragment = data
        .get(start..end)
        .ok_or_else(|| anyhow!("Invalid CF_HTML fragment offsets"))?;
    utf8_without_nul(fragment)?;
    Ok(fragment)
}

fn rtf(data: &[u8]) -> Result<&[u8]> {
    // Rich Text Format is a byte stream, not necessarily UTF-8. Windows
    // supplies a C-string terminator; the MIME representation omits it.
    let mut data = data;
    while let Some(rest) = data.strip_suffix(&[0]) {
        data = rest;
    }
    ensure!(
        data.strip_prefix(b"{\\rtf")
            .and_then(|rest| rest.first())
            .is_some_and(u8::is_ascii_digit)
            && data.trim_ascii_end().ends_with(b"}")
            && !data.contains(&0),
        "Invalid Rich Text Format clipboard data"
    );
    Ok(data)
}

fn check_image_size(decoder: &impl ImageDecoder) -> Result<()> {
    let (width, height) = decoder.dimensions();
    ensure!(
        (1..=MAX_IMAGE_DIMENSION).contains(&width)
            && (1..=MAX_IMAGE_DIMENSION).contains(&height)
            && u64::from(width) * u64::from(height) * 4 <= MAX_DATA as u64
            && decoder.total_bytes() <= MAX_DATA as u64,
        "Clipboard image dimensions exceed the size limit"
    );
    Ok(())
}

fn png_decoder(data: &[u8]) -> Result<PngDecoder<Cursor<&[u8]>>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DATA as u64);
    let decoder = PngDecoder::with_limits(Cursor::new(data), limits)?;
    check_image_size(&decoder)?;
    Ok(decoder)
}

fn png_to_dib(data: &[u8]) -> Result<Vec<u8>> {
    // The legacy CF_DIB has no alpha channel. Advertise the original PNG
    // alongside it so alpha-aware consumers can use the unmodified image.
    let rgb = DynamicImage::from_decoder(png_decoder(data)?)?.into_rgb8();
    let mut bmp = Vec::new();
    BmpEncoder::new(&mut bmp).encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    bmp.drain(..14); // CF_DIB is a packed DIB with no BITMAPFILEHEADER.
    Ok(bmp)
}

fn dib_to_png(data: &[u8]) -> Result<Vec<u8>> {
    if let Some(info) = data.first_chunk::<40>() {
        let header_size = u32::from_le_bytes(info[0..4].try_into()?);
        let compression = u32::from_le_bytes(info[16..20].try_into()?);
        if matches!(header_size, 108 | 124) && compression == 3 {
            // image 0.25.10's headerless decoder skips another 12 bytes
            // after the V4/V5 header when BI_BITFIELDS is set. These masks
            // are already part of the header. Supply the actual pixel offset.
            let colors_used = u32::from_le_bytes(info[32..36].try_into()?);
            let offset = u64::from(header_size) + u64::from(colors_used) * 4;
            ensure!(
                offset <= data.len() as u64,
                "Invalid packed DIB pixel offset"
            );
            let mut bmp = Vec::with_capacity(14 + data.len());
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&(14 + data.len() as u32).to_le_bytes());
            bmp.extend_from_slice(&[0; 4]);
            bmp.extend_from_slice(&(14 + offset as u32).to_le_bytes());
            bmp.extend_from_slice(data);
            return bmp_to_png(BmpDecoder::new(Cursor::new(bmp))?);
        }
    }
    bmp_to_png(BmpDecoder::new_without_file_header(Cursor::new(data))?)
}

fn bmp_to_png(decoder: impl ImageDecoder) -> Result<Vec<u8>> {
    check_image_size(&decoder)?;
    let (width, height) = decoder.dimensions();
    let color = decoder.color_type().into();
    let mut pixels = vec![0; decoder.total_bytes() as usize];
    decoder.read_image(&mut pixels)?;
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(&pixels, width, height, color)?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(id: u32, name: &str) -> Format {
        Format {
            id,
            name: name.into(),
        }
    }

    #[test]
    fn mime_aliases_use_win32_names_without_relying_on_registered_ids() {
        assert_eq!(outgoing("UTF8_STRING"), &[(13, "")]);
        assert_eq!(outgoing("Text/Plain; charset=\"UTF-8\""), &[(13, "")]);
        assert!(outgoing("text/plain;charset=iso-8859-1").is_empty());
        assert_eq!(outgoing("text/html"), &[(0, "HTML Format")]);
        assert_eq!(outgoing("application/rtf"), &[(0, "Rich Text Format")]);
        assert_eq!(outgoing("image/png"), &[(0, "PNG"), (8, "")]);
        assert_eq!(incoming(&format(0xc190, "html format")), Some("text/html"));
        assert_eq!(incoming(&format(13, "unknown format")), None);
        for image in [format(8, ""), format(17, ""), format(0xc190, "PNG")] {
            assert_eq!(incoming(&image), Some("image/png"));
        }
    }

    #[test]
    fn unicode_text_uses_utf16le_crlf_and_a_nul_terminator() {
        let text = format(13, "");
        let mut windows = b"A\x00\r\x00\n\x00\xea\x96\x3d\xd8\xa1\xdc\r\x00\n\x00\x00\x00".to_vec();
        assert_eq!(
            encode(TEXT, &text, "A\n雪💡\r\n".as_bytes()).unwrap(),
            windows
        );
        windows.push(0xff); // Allocation padding after the UTF-16 terminator.
        assert_eq!(decode(&text, &windows).unwrap(), "A\n雪💡\n".as_bytes());
        assert!(encode(TEXT, &text, b"A\0B").is_err());
        assert!(decode(&text, b"A\0").is_err());
        assert!(decode(&text, b"\x3d\xd8\0\0").is_err());
    }

    #[test]
    fn html_offsets_count_utf8_bytes_and_exclude_the_terminator() {
        let html = format(0xc0b1, "HTML Format");
        let encoded = encode(HTML, &html, "<b>雪💡</b>".as_bytes()).unwrap();
        assert_eq!(
            encoded,
            concat!(
                "Version:1.0\r\nStartHTML:0000000105\r\nEndHTML:0000000183\r\n",
                "StartFragment:0000000137\r\nEndFragment:0000000151\r\n",
                "<html><body><!--StartFragment--><b>雪💡</b><!--EndFragment--></body></html>\0",
            )
            .as_bytes()
        );
    }

    #[test]
    fn html_decodes_windows_fragment_offsets_without_context() {
        let html = format(0xc191, "HTML Format");
        let windows = b"Version:0.9\nStartHTML:-1\nEndHTML:-1\nStartFragment:102\nEndFragment:111\n<HTML><BODY><!--StartFragment--><i>\xc3\xa9</i><!--EndFragment--></BODY></HTML>\0\0";
        assert_eq!(decode(&html, windows).unwrap(), "<i>é</i>".as_bytes());
        let mut bad = windows.to_vec();
        bad[66..69].copy_from_slice(b"106"); // End in the middle of é.
        assert!(decode(&html, &bad).is_err());
    }

    #[test]
    fn rtf_keeps_code_page_bytes_and_adds_or_strips_the_windows_terminator() {
        let rich_text = format(0xc0b2, "Rich Text Format");
        let linux = b"{\\rtf1\\ansi\\ansicpg1252 caf\xe9}";
        let windows = b"{\\rtf1\\ansi\\ansicpg1252 caf\xe9}\0";
        assert_eq!(
            encode("application/rtf", &rich_text, linux).unwrap(),
            windows
        );
        let padded = b"{\\rtf1\\ansi\\ansicpg1252 caf\xe9}\0\xff";
        assert_eq!(decode(&rich_text, padded).unwrap(), linux);
        assert!(decode(&rich_text, b"{\\rtf1 a\0b}\0").is_err());
    }

    #[test]
    fn png_to_legacy_dib_writes_bottom_up_bgr_pixels_with_dword_padding() {
        let dib = format(8, "");
        let png = format(0xc001, "PNG");
        let mut source = Vec::new();
        PngEncoder::new(&mut source)
            .write_image(
                &[255, 2, 3, 127, 5, 6, 255, 255],
                1,
                2,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        assert_eq!(encode(PNG, &png, &source).unwrap(), source);
        assert_eq!(decode(&png, &source).unwrap(), source);
        let windows = b"\x28\0\0\0\x01\0\0\0\x02\0\0\0\x01\0\x18\0\
            \0\0\0\0\x08\0\0\0\
            \0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\
            \xff\x06\x05\0\x03\x02\xff\0";
        assert_eq!(encode(PNG, &dib, &source).unwrap(), windows);
        let png = decode(&dib, windows).unwrap();
        assert_eq!(
            image::load_from_memory(&png)
                .unwrap()
                .into_rgba8()
                .into_raw(),
            [255, 2, 3, 255, 5, 6, 255, 255]
        );
    }

    #[test]
    fn windows_dibv5_reads_top_down_pixels_and_explicit_alpha_at_header_end() {
        let dib = format(17, "");
        // BITMAPV5HEADER: 1 x -2, 32 bpp, BI_BITFIELDS, BGRA masks, sRGB.
        let mut data = b"\x7c\0\0\0\x01\0\0\0\xfe\xff\xff\xff\x01\0\x20\0\
            \x03\0\0\0\x08\0\0\0\
            \0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\
            \0\0\xff\0\0\xff\0\0\xff\0\0\0\0\0\0\xffBGRs"
            .to_vec();
        data.resize(124, 0);
        data.extend_from_slice(&[129, 2, 10, 0, 13, 14, 15, 200]);
        let png = decode(&dib, &data).unwrap();
        assert_eq!(
            image::load_from_memory(&png)
                .unwrap()
                .into_rgba8()
                .into_raw(),
            [10, 2, 129, 0, 15, 14, 13, 200]
        );
    }
}
