//! Host-side native single-frame snapshot & change-detection (`OUMCP01`).
//!
//! Captures a single desktop screen or individual window HWND via Win32 GDI/DWM
//! with ZERO video RTP streaming and ZERO GPU encoder allocation, while strictly
//! enforcing OpenUUYC's Sensitive Window Protection (`window_mask`).

use super::protocol::{CropRegion, SnapshotPayload};
use crate::features::host::assist::WindowProtection;
use crate::mcp::video_tap::{
    CaptureOptions, CapturedFrame, ImageFormatChoice, encode_captured_frame, frame_diff_ratio,
};
use crate::platform::windows::window_mask::{self, Tracker};
use anyhow::{Context, Result, bail, ensure};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow, IsWindowVisible};

const PW_RENDERFULLCONTENT: u32 = 2;

struct RawCapture {
    screen_id: i32,
    screen_name: String,
    origin: (i32, i32),
    screen_rect: (i32, i32, u32, u32),
    frame: CapturedFrame,
    masked_regions: usize,
}

pub(crate) struct OcrSourceFrame {
    pub screen_id: i32,
    pub origin: (i32, i32),
    pub screen_rect: (i32, i32, u32, u32),
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub masked_regions: usize,
}

pub(crate) fn capture_for_ocr(
    screen_id: Option<i32>,
    hwnd: Option<u64>,
    policy: Option<&WindowProtection>,
) -> Result<OcrSourceFrame> {
    let mut tracker = Tracker::default();
    let raw = if let Some(h) = hwnd {
        capture_hwnd_raw(h, policy)?
    } else {
        capture_screen_raw(screen_id, policy, &mut tracker)?
    };
    Ok(OcrSourceFrame {
        screen_id: raw.screen_id,
        origin: raw.origin,
        screen_rect: raw.screen_rect,
        width: raw.frame.width,
        height: raw.frame.height,
        rgba: raw.frame.rgba,
        masked_regions: raw.masked_regions,
    })
}

fn capture_screen_raw(
    screen_id: Option<i32>,
    policy: Option<&WindowProtection>,
    tracker: &mut Tracker,
) -> Result<RawCapture> {
    let screens = crate::features::host::capture::screens()?;
    let target = if let Some(id) = screen_id {
        screens
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("未找到屏幕 screen_id={id}"))?
    } else {
        screens
            .iter()
            .find(|s| s.primary)
            .or_else(|| screens.first())
            .ok_or_else(|| anyhow::anyhow!("未检测到可用显示器"))?
    };

    ensure!(
        target.width > 0 && target.height > 0,
        "目标屏幕尺寸无效 ({}x{})",
        target.width,
        target.height
    );

    let mut rgba = capture_rect_gdi(target.left, target.top, target.width, target.height)?;
    let mut masked_regions = 0usize;

    if let Some(pol) = policy
        && let Some(mask) = window_mask::compute_screen_mask(
            target.left,
            target.top,
            target.width,
            target.height,
            pol,
            tracker,
            None,
        )
    {
        masked_regions = mask.pixel_rects.len();
        paint_privacy_masks(&mut rgba, target.width, target.height, &mask.pixel_rects);
    }

    Ok(RawCapture {
        screen_id: target.id,
        screen_name: target.label(),
        origin: (target.left, target.top),
        screen_rect: (target.left, target.top, target.width, target.height),
        frame: CapturedFrame {
            width: target.width,
            height: target.height,
            rgba,
            captured_at: Instant::now(),
            source: "openuuyc_native_snapshot",
        },
        masked_regions,
    })
}

fn capture_hwnd_raw(hwnd_u64: u64, policy: Option<&WindowProtection>) -> Result<RawCapture> {
    let hwnd = HWND(hwnd_u64 as isize as *mut std::ffi::c_void);
    ensure!(
        !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool(),
        "目标窗口 HWND 0x{hwnd_u64:x} 无效或已关闭"
    );
    ensure!(
        unsafe { IsWindowVisible(hwnd) }.as_bool() && !unsafe { IsIconic(hwnd) }.as_bool(),
        "目标窗口当前不可见或已最小化"
    );
    if let Some(pol) = policy
        && window_mask::hwnd_matches_protection(hwnd, pol)
    {
        bail!("目标窗口受敏感窗口保护策略限制，拒绝截取");
    }

    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.context("读取窗口坐标失败")?;
    let w = (rect.right - rect.left).max(0) as u32;
    let h = (rect.bottom - rect.top).max(0) as u32;
    ensure!(
        w > 0 && h > 0 && w <= 8192 && h <= 8192,
        "窗口尺寸无效 ({w}x{h})"
    );

    let screens = crate::features::host::capture::screens().unwrap_or_default();
    let (sid, _) = super::host_uia::find_screen_for_rect(&screens, rect);
    let screen_rect = screens
        .iter()
        .find(|s| s.id == sid)
        .map(|s| (s.left, s.top, s.width, s.height))
        .unwrap_or((rect.left, rect.top, w, h));

    let rgba = capture_hwnd_gdi(hwnd, w, h)?;
    Ok(RawCapture {
        screen_id: sid,
        screen_name: format!("HWND:0x{hwnd_u64:x}"),
        origin: (rect.left, rect.top),
        screen_rect,
        frame: CapturedFrame {
            width: w,
            height: h,
            rgba,
            captured_at: Instant::now(),
            source: "openuuyc_hwnd_snapshot",
        },
        masked_regions: 0,
    })
}

fn capture_rect_gdi(left: i32, top: i32, width: u32, height: u32) -> Result<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        ensure!(!screen_dc.is_invalid(), "获取桌面 DC 失败");
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            bail!("创建内存 DC 失败");
        }
        let bmp = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            bail!("创建位图失败");
        }
        let old = SelectObject(mem_dc, bmp.into());
        let blt_res = BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen_dc),
            left,
            top,
            SRCCOPY | CAPTUREBLT,
        );
        let rgba = if blt_res.is_ok() {
            read_bitmap_rgba(mem_dc, bmp, width, height)
        } else {
            Err(anyhow::anyhow!(
                "GDI BitBlt 截屏失败（当前可能位于锁屏/UAC 安全桌面）"
            ))
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        rgba
    }
}

fn capture_hwnd_gdi(hwnd: HWND, width: u32, height: u32) -> Result<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        ensure!(!screen_dc.is_invalid(), "获取桌面 DC 失败");
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            bail!("创建内存 DC 失败");
        }
        let bmp = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            bail!("创建窗口位图失败");
        }
        let old = SelectObject(mem_dc, bmp.into());
        let ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
            || PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(0)).as_bool();
        let rgba = if ok {
            read_bitmap_rgba(mem_dc, bmp, width, height)
        } else {
            Err(anyhow::anyhow!("PrintWindow 截取目标窗口失败"))
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        rgba
    }
}

unsafe fn read_bitmap_rgba(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    bmp: windows::Win32::Graphics::Gdi::HBITMAP,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("图像缓冲区尺寸溢出")?;
    let mut buf = vec![0u8; byte_len];
    let lines = unsafe {
        GetDIBits(
            hdc,
            bmp,
            0,
            height,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    ensure!(lines > 0, "GetDIBits 读取像素失败");
    // Convert BGRA -> RGBA in place.
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    Ok(buf)
}

fn paint_privacy_masks(rgba: &mut [u8], width: u32, height: u32, rects: &[window_mask::RectI]) {
    let w = width as usize;
    let h = height as usize;
    for r in rects {
        let x0 = r.left.clamp(0, width as i32) as usize;
        let y0 = r.top.clamp(0, height as i32) as usize;
        let x1 = r.right.clamp(0, width as i32) as usize;
        let y1 = r.bottom.clamp(0, height as i32) as usize;
        for y in y0..y1.min(h) {
            let row_start = y * w * 4;
            for x in x0..x1.min(w) {
                let idx = row_start + x * 4;
                rgba[idx] = 18;
                rgba[idx + 1] = 22;
                rgba[idx + 2] = 29;
                rgba[idx + 3] = 255;
            }
        }
    }
}

fn to_capture_options(
    region: Option<CropRegion>,
    max_width: Option<u32>,
    format: &str,
    quality: u8,
    grid_overlay: bool,
) -> CaptureOptions {
    CaptureOptions {
        format: if format.eq_ignore_ascii_case("png") {
            ImageFormatChoice::Png
        } else {
            ImageFormatChoice::Jpeg
        },
        quality: if quality == 0 {
            82
        } else {
            quality.clamp(30, 98)
        },
        max_width: Some(max_width.unwrap_or(1280).clamp(320, 3840)),
        max_height: None,
        region: region.map(|r| (r.x, r.y, r.width, r.height)),
        grid_overlay,
        min_timestamp: None,
        timeout: Duration::from_secs(10),
    }
}

pub(crate) async fn handle_snapshot(
    screen_id: Option<i32>,
    hwnd: Option<u64>,
    region: Option<CropRegion>,
    max_width: Option<u32>,
    format: String,
    quality: u8,
    grid_overlay: bool,
    policy: Option<WindowProtection>,
) -> Result<SnapshotPayload> {
    crate::spawn_blocking_erased(move || {
        let mut tracker = Tracker::default();
        let raw = if let Some(h) = hwnd {
            capture_hwnd_raw(h, policy.as_ref())?
        } else {
            capture_screen_raw(screen_id, policy.as_ref(), &mut tracker)?
        };
        let opts = to_capture_options(region, max_width, &format, quality, grid_overlay);
        let encoded = encode_captured_frame(&raw.frame, &opts)?;
        Ok(SnapshotPayload {
            screen_id: raw.screen_id,
            screen_name: raw.screen_name,
            frame_width: encoded.source_width,
            frame_height: encoded.source_height,
            output_width: encoded.output_width,
            output_height: encoded.output_height,
            crop_origin: [encoded.crop_origin.0, encoded.crop_origin.1],
            crop_size: [encoded.crop_size.0, encoded.crop_size.1],
            mime_type: encoded.mime_type.to_owned(),
            base64_data: encoded.base64_data,
            masked_regions: raw.masked_regions,
            changed: None,
            diff_ratio: None,
        })
    })
    .await
    .context("原生截屏线程中断")?
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_wait_screen_change(
    screen_id: Option<i32>,
    region: Option<CropRegion>,
    threshold: f64,
    timeout_ms: u64,
    max_width: Option<u32>,
    format: String,
    quality: u8,
    grid_overlay: bool,
    policy: Option<WindowProtection>,
    cancel: CancellationToken,
) -> Result<SnapshotPayload> {
    let threshold = threshold.clamp(0.001, 1.0);
    let timeout = Duration::from_millis(timeout_ms.clamp(200, 60_000));
    let reg_tuple = region.map(|r| (r.x, r.y, r.width, r.height));

    crate::spawn_blocking_erased(move || {
        let mut tracker = Tracker::default();
        let baseline = capture_screen_raw(screen_id, policy.as_ref(), &mut tracker)?;
        let deadline = Instant::now() + timeout;
        let mut latest = baseline;
        let baseline_frame = latest.frame.clone();
        let mut changed = false;
        let mut diff_ratio = 0.0;

        while Instant::now() < deadline {
            if cancel.is_cancelled() {
                bail!("等待画面变化已取消");
            }
            std::thread::sleep(Duration::from_millis(140));
            if cancel.is_cancelled() {
                bail!("等待画面变化已取消");
            }
            if let Ok(cur) = capture_screen_raw(screen_id, policy.as_ref(), &mut tracker) {
                diff_ratio = frame_diff_ratio(&baseline_frame, &cur.frame, reg_tuple);
                latest = cur;
                if diff_ratio >= threshold {
                    changed = true;
                    break;
                }
            }
        }

        let opts = to_capture_options(region, max_width, &format, quality, grid_overlay);
        let encoded = encode_captured_frame(&latest.frame, &opts)?;
        Ok(SnapshotPayload {
            screen_id: latest.screen_id,
            screen_name: latest.screen_name,
            frame_width: encoded.source_width,
            frame_height: encoded.source_height,
            output_width: encoded.output_width,
            output_height: encoded.output_height,
            crop_origin: [encoded.crop_origin.0, encoded.crop_origin.1],
            crop_size: [encoded.crop_size.0, encoded.crop_size.1],
            mime_type: encoded.mime_type.to_owned(),
            base64_data: encoded.base64_data,
            masked_regions: latest.masked_regions,
            changed: Some(changed),
            diff_ratio: Some(diff_ratio),
        })
    })
    .await
    .context("远端画面变化等待线程中断")?
}
