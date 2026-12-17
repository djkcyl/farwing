//! Offscreen BGRA frame renderer for isolated physical displays driven via Direct Display.
//!
//! Uses Win32 GDI DIB sections (`CreateDIBSection` with negative height = top-down BGRA)
//! so both cloud screensaver images and crisp high-DPI Chinese status cards render cleanly
//! without needing an active desktop window or extra font/text crates.
use crate::platform::windows::privacy_screen::{
    DecodedImage, EMERGENCY_HOTKEY_LABEL, ScreensaverBitmaps,
};
use anyhow::{Context, Result, ensure};
use std::{mem::size_of, ptr};
use windows::Win32::{
    Foundation::{COLORREF, RECT},
    Graphics::Gdi::*,
};

#[derive(Clone)]
pub(crate) enum DirectContent {
    EnhancedPrivacy { bitmaps: ScreensaverBitmaps },
    SuperScreen,
}

impl DirectContent {
    pub(crate) fn enhanced_privacy(bitmaps: ScreensaverBitmaps) -> Self {
        Self::EnhancedPrivacy { bitmaps }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Renders a top-down 32bpp BGRA image of exact dimensions `width x height` suitable
/// for uploading directly into a `DXGI_FORMAT_B8G8R8A8_UNORM` primary scanout texture.
pub(crate) fn render_bgra(width: u32, height: u32, content: &DirectContent) -> Result<Vec<u8>> {
    ensure!(
        (16..=16384).contains(&width) && (16..=16384).contains(&height),
        "无效的直驱输出尺寸：{width}x{height}"
    );
    let byte_len = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .context("直驱画面缓冲区大小溢出")?;

    let screen_dc = unsafe { GetDC(None) };
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if !screen_dc.is_invalid() {
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }
    }
    ensure!(!mem_dc.is_invalid(), "创建直驱内存绘制上下文失败");

    struct DcGuard(HDC);
    impl Drop for DcGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
    let _dc_guard = DcGuard(mem_dc);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down BGRA
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
    let dib =
        unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }
            .context("创建直驱 DIB 画布失败")?;
    ensure!(
        !dib.is_invalid() && !bits_ptr.is_null(),
        "直驱 DIB 像素缓冲区无效"
    );

    struct BitmapGuard(HDC, HGDIOBJ, HBITMAP);
    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SelectObject(self.0, self.1);
                let _ = DeleteObject(self.2.into());
            }
        }
    }
    let prev_bmp = unsafe { SelectObject(mem_dc, dib.into()) };
    let _bmp_guard = BitmapGuard(mem_dc, prev_bmp, dib);

    let w = width as i32;
    let h = height as i32;
    let full = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };

    match content {
        DirectContent::EnhancedPrivacy { bitmaps } => {
            let chosen = if height > width {
                bitmaps.vertical.as_ref().or(bitmaps.primary.as_ref())
            } else {
                bitmaps.primary.as_ref().or(bitmaps.vertical.as_ref())
            };
            if let Some(image) = chosen {
                blit_cover_image(mem_dc, w, h, image);
                draw_bottom_hint_pill(
                    mem_dc,
                    w,
                    h,
                    &format!("OpenUUYC 隐私屏运行中 · 按 {EMERGENCY_HOTKEY_LABEL} 立即退出并锁屏"),
                );
            } else {
                draw_status_card(
                    mem_dc,
                    &full,
                    COLORREF(0x00F6823B), // BGR for #3B82F6
                    "关闭显示屏模式运行中",
                    "物理显示器已从系统桌面隔离，远程操作画面不会在此显示",
                    &format!("本机紧急退出：按 {EMERGENCY_HOTKEY_LABEL} 立即退出隐私屏并锁定电脑"),
                );
            }
        }
        DirectContent::SuperScreen => {
            draw_status_card(
                mem_dc,
                &full,
                COLORREF(0x0081B910), // BGR for #10B981
                "超级屏模式运行中",
                "当前系统桌面已切换至虚拟超级屏，物理显示器处于独立隔离状态",
                "退出超级屏或断开远程连接后将自动恢复本机物理显示",
            );
        }
    }

    unsafe {
        let _ = GdiFlush();
    }

    let mut buffer = vec![0u8; byte_len];
    unsafe {
        ptr::copy_nonoverlapping(bits_ptr as *const u8, buffer.as_mut_ptr(), byte_len);
    }
    // Ensure alpha channel is 0xFF (opaque) across every pixel for Direct3D scanout.
    for px in buffer.chunks_exact_mut(4) {
        px[3] = 0xFF;
    }
    Ok(buffer)
}

fn blit_cover_image(dc: HDC, dst_w: i32, dst_h: i32, img: &DecodedImage) {
    if img.width == 0
        || img.height == 0
        || img.bgra.len() < (img.width as usize * img.height as usize * 4)
    {
        return;
    }
    let src_w = img.width as f64;
    let src_h = img.height as f64;
    let dst_aspect = f64::from(dst_w) / f64::from(dst_h);
    let src_aspect = src_w / src_h;

    let (crop_x, crop_y, crop_w, crop_h) = if src_aspect > dst_aspect {
        let cw = (src_h * dst_aspect).round().clamp(1.0, src_w);
        (
            ((src_w - cw) * 0.5).round() as i32,
            0,
            cw as i32,
            img.height as i32,
        )
    } else {
        let ch = (src_w / dst_aspect).round().clamp(1.0, src_h);
        (
            0,
            ((src_h - ch) * 0.5).round() as i32,
            img.width as i32,
            ch as i32,
        )
    };

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: img.width as i32,
            biHeight: -(img.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let _ = SetStretchBltMode(dc, HALFTONE);
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        let _ = StretchDIBits(
            dc,
            0,
            0,
            dst_w,
            dst_h,
            crop_x,
            crop_y,
            crop_w,
            crop_h,
            Some(img.bgra.as_ptr() as *const core::ffi::c_void),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

fn create_ui_font(height_px: i32, weight: i32) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    let mut lf = LOGFONTW {
        lfHeight: -height_px.max(12),
        lfWeight: weight,
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    let copy_len = face.len().min(lf.lfFaceName.len());
    lf.lfFaceName[..copy_len].copy_from_slice(&face[..copy_len]);
    unsafe { CreateFontIndirectW(&lf) }
}

fn fill_solid_rect(dc: HDC, rect: &RECT, color: COLORREF) {
    let brush = unsafe { CreateSolidBrush(color) };
    if !brush.is_invalid() {
        unsafe {
            let _ = FillRect(dc, rect, brush);
            let _ = DeleteObject(brush.into());
        }
    }
}

fn draw_centered_text(dc: HDC, rect: &RECT, font: HFONT, color: COLORREF, text: &str) {
    let prev_font = unsafe { SelectObject(dc, font.into()) };
    unsafe {
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, color);
        let mut r = *rect;
        let mut buf = wide(text);
        let len = buf.len().saturating_sub(1) as i32;
        let _ = DrawTextW(
            dc,
            &mut buf[..len as usize],
            &mut r,
            DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX,
        );
        let _ = SelectObject(dc, prev_font);
    }
}

fn draw_bottom_hint_pill(dc: HDC, w: i32, h: i32, text: &str) {
    let scale = (f64::from(h) / 1080.0).clamp(0.65, 2.5);
    let pill_h = (44.0 * scale).round() as i32;
    let margin_bottom = (36.0 * scale).round() as i32;
    let pill_w = ((w as f64) * 0.62).clamp(420.0 * scale, (w - 48).max(200) as f64) as i32;
    let left = (w - pill_w) / 2;
    let top = (h - margin_bottom - pill_h).max(8);
    let rect = RECT {
        left,
        top,
        right: left + pill_w,
        bottom: top + pill_h,
    };
    fill_solid_rect(dc, &rect, COLORREF(0x001E1712)); // deep dark slate
    let font = create_ui_font((18.0 * scale).round() as i32, FW_NORMAL.0 as i32);
    if !font.is_invalid() {
        draw_centered_text(dc, &rect, font, COLORREF(0x00E6EDF3), text);
        unsafe {
            let _ = DeleteObject(font.into());
        }
    }
}

fn draw_status_card(
    dc: HDC,
    full: &RECT,
    accent: COLORREF,
    title: &str,
    subtitle: &str,
    hint: &str,
) {
    let w = full.right - full.left;
    let h = full.bottom - full.top;
    // Background: deep matte charcoal (#0B0E14 -> BGR 0x00140E0B)
    fill_solid_rect(dc, full, COLORREF(0x00140E0B));

    let scale = (f64::from(h.min(w)) / 1080.0).clamp(0.6, 2.5);
    let card_w = (760.0 * scale).round().min((w - 64).max(240) as f64) as i32;
    let card_h = (280.0 * scale).round().min((h - 64).max(160) as f64) as i32;
    let left = (w - card_w) / 2;
    let top = (h - card_h) / 2;

    // Subtle border + card surface (#141923)
    let border_rect = RECT {
        left: left - 2,
        top: top - 2,
        right: left + card_w + 2,
        bottom: top + card_h + 2,
    };
    fill_solid_rect(dc, &border_rect, COLORREF(0x00332922));
    let card_rect = RECT {
        left,
        top,
        right: left + card_w,
        bottom: top + card_h,
    };
    fill_solid_rect(dc, &card_rect, COLORREF(0x00231914));

    // Top accent bar
    let accent_h = (5.0 * scale).round().max(3.0) as i32;
    let accent_rect = RECT {
        left,
        top,
        right: left + card_w,
        bottom: top + accent_h,
    };
    fill_solid_rect(dc, &accent_rect, accent);

    let pad_x = (40.0 * scale).round() as i32;
    let title_rect = RECT {
        left: left + pad_x,
        top: top + (44.0 * scale).round() as i32,
        right: left + card_w - pad_x,
        bottom: top + (108.0 * scale).round() as i32,
    };
    let sub_rect = RECT {
        left: left + pad_x,
        top: top + (116.0 * scale).round() as i32,
        right: left + card_w - pad_x,
        bottom: top + (182.0 * scale).round() as i32,
    };
    let hint_rect = RECT {
        left: left + pad_x,
        top: top + (198.0 * scale).round() as i32,
        right: left + card_w - pad_x,
        bottom: top + card_h - (24.0 * scale).round() as i32,
    };

    let title_font = create_ui_font((34.0 * scale).round() as i32, FW_SEMIBOLD.0 as i32);
    let sub_font = create_ui_font((20.0 * scale).round() as i32, FW_NORMAL.0 as i32);
    let hint_font = create_ui_font((17.0 * scale).round() as i32, FW_NORMAL.0 as i32);

    if !title_font.is_invalid() {
        draw_centered_text(dc, &title_rect, title_font, COLORREF(0x00F8F5F0), title);
        unsafe {
            let _ = DeleteObject(title_font.into());
        }
    }
    if !sub_font.is_invalid() {
        draw_centered_text(dc, &sub_rect, sub_font, COLORREF(0x00C8B8A8), subtitle);
        unsafe {
            let _ = DeleteObject(sub_font.into());
        }
    }
    if !hint_font.is_invalid() {
        draw_centered_text(dc, &hint_rect, hint_font, COLORREF(0x009B8C7E), hint);
        unsafe {
            let _ = DeleteObject(hint_font.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn renders_super_screen_and_enhanced_privacy_status_cards() {
        let super_buf = render_bgra(1280, 720, &DirectContent::SuperScreen).unwrap();
        assert_eq!(super_buf.len(), 1280 * 720 * 4);
        assert!(super_buf.chunks_exact(4).all(|px| px[3] == 0xFF));
        // Card and accent must produce non-uniform pixels.
        assert!(super_buf.chunks_exact(4).any(|px| px != &super_buf[0..4]));

        let privacy_buf = render_bgra(
            1920,
            1080,
            &DirectContent::enhanced_privacy(ScreensaverBitmaps::default()),
        )
        .unwrap();
        assert_eq!(privacy_buf.len(), 1920 * 1080 * 4);
        assert!(
            privacy_buf
                .chunks_exact(4)
                .any(|px| px != &privacy_buf[0..4])
        );
    }

    #[test]
    fn renders_cover_cropped_screensaver_image() {
        let img = Arc::new(DecodedImage {
            width: 64,
            height: 64,
            bgra: vec![0x20, 0x80, 0xE0, 0xFF].repeat(64 * 64),
        });
        let buf = render_bgra(
            640,
            360,
            &DirectContent::enhanced_privacy(ScreensaverBitmaps {
                primary: Some(img),
                vertical: None,
            }),
        )
        .unwrap();
        assert_eq!(buf.len(), 640 * 360 * 4);
        // Top-left pixel should reflect our source orange-ish BGRA color.
        assert_eq!(buf[0], 0x20);
        assert_eq!(buf[1], 0x80);
        assert_eq!(buf[2], 0xE0);
        assert_eq!(buf[3], 0xFF);
    }
}
