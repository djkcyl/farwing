//! Host-side native Windows OCR (`Windows.Media.Ocr.OcrEngine`) for structured text
//! localization on custom-drawn / GPU / canvas / deep-Electron apps without sending
//! any screenshot pixels over the network (`OUMCP01`).
//!
//! Strictly inherits `host_capture`'s `window_mask` Sensitive Window Protection:
//! protected windows are rejected (HWND mode) or masked out before OCR runs.

use super::host_capture::capture_for_ocr;
use super::protocol::{CropRegion, OcrLine, OcrResult};
use crate::features::host::assist::WindowProtection;
use anyhow::{Context, Result, anyhow, ensure};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::HSTRING;

struct ComGuard {
    should_uninit: bool,
}
impl ComGuard {
    fn init() -> Self {
        let should_uninit = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { should_uninit }
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x2FFF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Removes spurious spaces that `Windows.Media.Ocr` inserts between adjacent CJK
/// characters while preserving real spaces between Latin/ASCII words.
fn normalize_ocr_text(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    let mut out = String::with_capacity(raw.len());
    for i in 0..chars.len() {
        let ch = chars[i];
        if ch == ' ' {
            let prev = out.chars().last();
            let next = chars.get(i + 1).copied();
            if prev.is_some_and(is_cjk) && next.is_some_and(is_cjk) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn crop_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    region: CropRegion,
) -> (Vec<u8>, u32, u32, u32, u32) {
    let rx = region.x.clamp(0.0, 0.99);
    let ry = region.y.clamp(0.0, 0.99);
    let rw = region.width.clamp(0.01, 1.0 - rx);
    let rh = region.height.clamp(0.01, 1.0 - ry);

    let x0 = ((rx * width as f64).round() as u32).min(width.saturating_sub(1));
    let y0 = ((ry * height as f64).round() as u32).min(height.saturating_sub(1));
    let cw = ((rw * width as f64).round() as u32).clamp(1, width - x0);
    let ch = ((rh * height as f64).round() as u32).clamp(1, height - y0);

    let mut out = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
    let stride = (width as usize) * 4;
    for y in y0..(y0 + ch) {
        let start = (y as usize) * stride + (x0 as usize) * 4;
        let end = start + (cw as usize) * 4;
        out.extend_from_slice(&rgba[start..end]);
    }
    (out, cw, ch, x0, y0)
}

fn create_ocr_engine(language: Option<&str>) -> Result<(OcrEngine, String)> {
    if let Some(tag) = language.map(str::trim).filter(|s| !s.is_empty()) {
        let lang = Language::CreateLanguage(&HSTRING::from(tag))
            .with_context(|| format!("无效 OCR 语言标签 `{tag}`"))?;
        let engine = OcrEngine::TryCreateFromLanguage(&lang)
            .with_context(|| format!("系统未安装 OCR 语言包 `{tag}`"))?;
        let resolved = engine
            .RecognizerLanguage()
            .and_then(|l| l.LanguageTag())
            .map(|h| h.to_string())
            .unwrap_or_else(|_| tag.to_owned());
        return Ok((engine, resolved));
    }

    // When no language is specified, prefer an installed CJK OCR language (e.g. zh-Hans / zh-Hant / ja / ko)
    // over pure Latin (en-US) when available, because CJK OCR models natively recognize BOTH CJK and ASCII/English
    // whereas en-US garbles Chinese UI text whenever a Chinese Windows machine has English keyboard listed first.
    if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
        let count = langs.Size().unwrap_or(0);
        let mut cjk_best: Option<(u8, Language, String)> = None;
        for i in 0..count {
            if let Ok(lang) = langs.GetAt(i)
                && let Ok(tag_h) = lang.LanguageTag()
            {
                let tag = tag_h.to_string();
                let lower = tag.to_ascii_lowercase();
                let prio = if lower.starts_with("zh-hans") || lower == "zh-cn" {
                    Some(0u8)
                } else if lower.starts_with("zh-") {
                    Some(1u8)
                } else if lower.starts_with("ja") || lower.starts_with("ko") {
                    Some(2u8)
                } else {
                    None
                };
                if let Some(p) = prio
                    && cjk_best.as_ref().is_none_or(|(best_p, _, _)| p < *best_p)
                {
                    cjk_best = Some((p, lang, tag));
                }
            }
        }
        if let Some((_, lang, tag)) = cjk_best
            && let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang)
        {
            return Ok((engine, tag));
        }
    }

    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        let resolved = engine
            .RecognizerLanguage()
            .and_then(|l| l.LanguageTag())
            .map(|h| h.to_string())
            .unwrap_or_else(|_| "user-profile".to_owned());
        return Ok((engine, resolved));
    }

    let langs = OcrEngine::AvailableRecognizerLanguages()
        .context("查询系统可用 Windows OCR 语言失败")?;
    let count = langs.Size().unwrap_or(0);
    ensure!(count > 0, "当前 Windows 未安装任何 OCR 语言包");
    let first = langs.GetAt(0)?;
    let tag = first.LanguageTag()?.to_string();
    let engine = OcrEngine::TryCreateFromLanguage(&first)
        .with_context(|| format!("初始化 Windows OCR 引擎 (`{tag}`) 失败"))?;
    Ok((engine, tag))
}

pub(crate) async fn handle_ocr(
    hwnd: Option<u64>,
    screen_id: Option<i32>,
    region: Option<CropRegion>,
    query: Option<String>,
    language: Option<String>,
    policy: Option<WindowProtection>,
) -> Result<OcrResult> {
    let query_lower = query
        .as_deref()
        .map(|s| normalize_ocr_text(s).to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    crate::spawn_blocking_erased(move || {
        let _com = ComGuard::init();
        let src = capture_for_ocr(screen_id, hwnd, policy.as_ref())?;
        let (mut buf, mut w, mut h, crop_ox, crop_oy) = if let Some(reg) = region {
            crop_rgba(&src.rgba, src.width, src.height, reg)
        } else {
            (src.rgba, src.width, src.height, 0, 0)
        };

        let (engine, lang_tag) = create_ocr_engine(language.as_deref())?;
        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096).max(512);
        let mut scale = 1.0f64;
        if w > max_dim || h > max_dim {
            scale = (w.max(h) as f64) / (max_dim as f64);
            let nw = ((w as f64 / scale).round() as u32).max(1);
            let nh = ((h as f64 / scale).round() as u32).max(1);
            let img = image::RgbaImage::from_raw(w, h, buf)
                .ok_or_else(|| anyhow!("OCR 图像缓冲无效"))?;
            let resized =
                image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle);
            buf = resized.into_raw();
            w = nw;
            h = nh;
        }

        // Convert RGBA -> BGRA in place for WinRT `BitmapPixelFormat::Bgra8`.
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }

        let writer = DataWriter::new().context("创建 WinRT DataWriter 失败")?;
        writer
            .WriteBytes(&buf)
            .context("写入 OCR 位图字节失败")?;
        let ibuf = writer.DetachBuffer().context("分离 OCR 缓冲区失败")?;
        let bmp = SoftwareBitmap::CreateCopyFromBuffer(
            &ibuf,
            BitmapPixelFormat::Bgra8,
            w as i32,
            h as i32,
        )
        .context("创建 WinRT SoftwareBitmap 失败")?;

        let ocr_res = engine
            .RecognizeAsync(&bmp)
            .context("启动 Windows OCR 识别失败")?
            .join()
            .context("等待 Windows OCR 识别结果失败")?;

        let lines_vec = ocr_res.Lines().context("读取 OCR 文本行失败")?;
        let total_lines = lines_vec.Size().unwrap_or(0) as usize;

        let (s_left, s_top, s_w, s_h) = src.screen_rect;
        let sw = s_w.max(1) as f64;
        let sh = s_h.max(1) as f64;
        let base_x = src.origin.0 + crop_ox as i32;
        let base_y = src.origin.1 + crop_oy as i32;

        let mut out_lines = Vec::new();
        for i in 0..total_lines {
            let Ok(line) = lines_vec.GetAt(i as u32) else {
                continue;
            };
            let raw_text = line.Text().map(|t| t.to_string()).unwrap_or_default();
            let norm_text = normalize_ocr_text(&raw_text);
            if norm_text.is_empty() {
                continue;
            }
            if let Some(ref needle) = query_lower
                && !norm_text.to_ascii_lowercase().contains(needle)
            {
                continue;
            }

            let Ok(words) = line.Words() else {
                continue;
            };
            let wcount = words.Size().unwrap_or(0) as usize;
            if wcount == 0 {
                continue;
            }

            // Collect word rects; if `query` matches a tighter subset of words on this line,
            // focus the bounding box on those matched words for laser-accurate clicks!
            let mut word_items: Vec<(String, f32, f32, f32, f32)> = Vec::with_capacity(wcount);
            for wi in 0..wcount {
                if let Ok(word) = words.GetAt(wi as u32)
                    && let Ok(rect) = word.BoundingRect()
                {
                    let wt = word.Text().map(|t| t.to_string()).unwrap_or_default();
                    word_items.push((
                        wt,
                        rect.X,
                        rect.Y,
                        rect.X + rect.Width,
                        rect.Y + rect.Height,
                    ));
                }
            }
            if word_items.is_empty() {
                continue;
            }

            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            let mut matched_span = false;
            if let Some(ref needle) = query_lower {
                // Find the smallest contiguous slice of words whose normalized text contains `needle`.
                'outer: for start in 0..word_items.len() {
                    let mut acc = String::new();
                    for end in start..word_items.len() {
                        if !acc.is_empty() {
                            acc.push(' ');
                        }
                        acc.push_str(&word_items[end].0);
                        if normalize_ocr_text(&acc)
                            .to_ascii_lowercase()
                            .contains(needle)
                        {
                            for item in &word_items[start..=end] {
                                x0 = x0.min(item.1);
                                y0 = y0.min(item.2);
                                x1 = x1.max(item.3);
                                y1 = y1.max(item.4);
                            }
                            matched_span = true;
                            break 'outer;
                        }
                    }
                }
            }
            if !matched_span {
                for item in &word_items {
                    x0 = x0.min(item.1);
                    y0 = y0.min(item.2);
                    x1 = x1.max(item.3);
                    y1 = y1.max(item.4);
                }
            }

            let left = base_x + (x0 as f64 * scale).round() as i32;
            let top = base_y + (y0 as f64 * scale).round() as i32;
            let right = base_x + (x1 as f64 * scale).round() as i32;
            let bottom = base_y + (y1 as f64 * scale).round() as i32;

            let nx0 = ((left - s_left) as f64 / sw).clamp(0.0, 1.0);
            let ny0 = ((top - s_top) as f64 / sh).clamp(0.0, 1.0);
            let nx1 = ((right - s_left) as f64 / sw).clamp(0.0, 1.0);
            let ny1 = ((bottom - s_top) as f64 / sh).clamp(0.0, 1.0);

            out_lines.push(OcrLine {
                text: norm_text,
                rect: [left, top, right, bottom],
                norm_rect: [nx0, ny0, (nx1 - nx0).max(0.0), (ny1 - ny0).max(0.0)],
                norm_center: [(nx0 + nx1) * 0.5, (ny0 + ny1) * 0.5],
            });
            if out_lines.len() >= 200 {
                break;
            }
        }

        let matched_lines = out_lines.len();
        Ok(OcrResult {
            hwnd,
            screen_id: src.screen_id,
            language: lang_tag,
            total_lines,
            matched_lines,
            masked_regions: src.masked_regions,
            lines: out_lines,
        })
    })
    .await
    .context("Windows OCR 识别线程中断")?
}
