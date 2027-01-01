//! UI composition stays on the window thread and never submits a video frame.
//! UU hands a separate native video window to streamer. DirectComposition gives
//! our egui UI the equivalent independent layer above that child window.

use anyhow::{Context, Result};
use std::cell::Cell;
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, FillRect, GetStockObject, HBRUSH, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;
use winit::dpi::PhysicalSize;
use winit::window::Window;

use super::windows_presenter::{fit_rect, title_bar_height_pixels};
pub(super) use crate::platform::graphics::UiPresenter;
use crate::platform::graphics::window_hwnd;
pub(super) use crate::ui::gfx::UiTimingAudit;

fn video_window_class() -> Result<()> {
    static REGISTERED: std::sync::OnceLock<std::result::Result<(), u32>> =
        std::sync::OnceLock::new();
    let module = unsafe { GetModuleHandleW(None) }?;
    let result = REGISTERED.get_or_init(|| unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(video_window_proc),
            hInstance: module.into(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("OpenUUYC.VideoSurface"),
            ..Default::default()
        };
        if RegisterClassW(&class) != 0 {
            Ok(())
        } else {
            Err(GetLastError().0)
        }
    });
    result.map_err(|code| anyhow::anyhow!("register native video surface: Windows error {code}"))
}

unsafe extern "system" fn video_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if matches!(message, WM_ERASEBKGND | WM_PRINTCLIENT) {
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                FillRect(
                    HDC(wparam.0 as _),
                    &rect,
                    HBRUSH(GetStockObject(BLACK_BRUSH).0),
                );
            }
            return LRESULT(1);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

pub(super) struct VideoWindow {
    backdrop: HWND,
    surface: HWND,
    last_backdrop: Cell<Option<(i32, i32, i32, i32)>>,
    last_surface: Cell<Option<(i32, i32, i32, i32)>>,
}

impl VideoWindow {
    pub(super) fn new(parent: &Window) -> Result<Self> {
        video_window_class()?;
        let module = unsafe { GetModuleHandleW(None)? };
        // A disabled child is skipped by hit testing, so the parent continues
        // to receive all local UI input, including menus drawn above the video.
        // The outer backdrop paints pure black letterbox bars while the inner
        // surface matches the aspect-fitted video rectangle so the DXGI swap
        // chain can stay at native pre-window-scale resolution via DXGI_SCALING_STRETCH.
        let backdrop = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("OpenUUYC.VideoSurface"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_DISABLED | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(window_hwnd(parent)?),
                None,
                Some(module.into()),
                None,
            )
        }
        .context("create native video letterbox backdrop window")?;
        let surface = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("OpenUUYC.VideoSurface"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_DISABLED | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                Some(backdrop),
                None,
                Some(module.into()),
                None,
            )
        } {
            Ok(hwnd) => hwnd,
            Err(error) => {
                unsafe {
                    let _ = DestroyWindow(backdrop);
                }
                return Err(error).context("create native video surface child window");
            }
        };
        let child = Self {
            backdrop,
            surface,
            last_backdrop: Cell::new(None),
            last_surface: Cell::new(None),
        };
        child.resize(parent, parent.inner_size(), None)?;
        tracing::info!(
            parent = window_hwnd(parent)?.0 as usize,
            backdrop = backdrop.0 as usize,
            video = surface.0 as usize,
            "created independent UI and video presentation targets"
        );
        Ok(child)
    }

    pub(super) fn handle(&self) -> isize {
        self.surface.0 as isize
    }

    pub(super) fn resize(
        &self,
        parent: &Window,
        size: PhysicalSize<u32>,
        aspect: Option<(u32, u32)>,
    ) -> Result<PhysicalSize<u32>> {
        let top = title_bar_height_pixels(parent);
        let avail_w = size.width.max(1);
        let avail_h = size.height.saturating_sub(top).max(1);
        let backdrop_rect = (0, top as i32, avail_w as i32, avail_h as i32);
        if self.last_backdrop.get() != Some(backdrop_rect) {
            unsafe {
                SetWindowPos(
                    self.backdrop,
                    None,
                    backdrop_rect.0,
                    backdrop_rect.1,
                    backdrop_rect.2,
                    backdrop_rect.3,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
            }
            .context("resize native video letterbox backdrop window")?;
            self.last_backdrop.set(Some(backdrop_rect));
        }
        let fitted = match aspect {
            Some((w, h)) if w > 0 && h > 0 => fit_rect(w, h, avail_w, avail_h),
            _ => RECT {
                left: 0,
                top: 0,
                right: avail_w as i32,
                bottom: avail_h as i32,
            },
        };
        let surface_rect = (
            fitted.left,
            fitted.top,
            (fitted.right - fitted.left).max(1),
            (fitted.bottom - fitted.top).max(1),
        );
        if self.last_surface.get() != Some(surface_rect) {
            unsafe {
                SetWindowPos(
                    self.surface,
                    None,
                    surface_rect.0,
                    surface_rect.1,
                    surface_rect.2,
                    surface_rect.3,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
            }
            .context("resize native video child window")?;
            self.last_surface.set(Some(surface_rect));
        }
        Ok(PhysicalSize::new(avail_w, avail_h))
    }
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        // The owner drops/join()s Video Render before destroying this HWND.
        // Destroying the backdrop child also destroys its child video surface.
        if let Err(error) = unsafe { DestroyWindow(self.backdrop) } {
            tracing::debug!(%error, "destroy video child window");
        }
    }
}
