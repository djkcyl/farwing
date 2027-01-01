//! Win32 window manipulation behind the shared borderless chrome: DWM styling,
//! the erase-background subclass, and pointer-captured move/resize.
use super::{hovered_resize_direction, resize_cursor, title_bar_height_pixels, window_hwnd};
use anyhow::Result;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    DC_BRUSH, FillRect, GetDC, GetMonitorInfoW, GetStockObject, HBRUSH, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ReleaseDC, SetDCBrushColor,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, WM_ERASEBKGND, WM_MOVING, WM_NCCALCSIZE, WM_NCDESTROY,
};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::{Fullscreen, ResizeDirection, Window};

const BACKDROP_SUBCLASS: usize = 0x4f555542;
const SUBCLASS_FULLSCREEN: usize = 1 << 0;

fn chromeless_windows() -> &'static Mutex<HashSet<isize>> {
    static WINDOWS: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
    WINDOWS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn is_window_chromeless(window: &Window) -> bool {
    let Ok(hwnd) = window_hwnd(window) else {
        return false;
    };
    chromeless_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(hwnd.0 as isize))
}

pub(crate) fn set_window_chromeless(window: &Window, chromeless: bool) {
    if let Ok(hwnd) = window_hwnd(window) {
        let mut set = chromeless_windows()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if chromeless {
            set.insert(hwnd.0 as isize);
        } else {
            set.remove(&(hwnd.0 as isize));
        }
    }
    configure_dwm_window_chromeless(window, chromeless);
}

pub(crate) fn cancel_pointer_operation(
    moving: &mut WindowMoveState,
    resizing: &mut WindowResizeState,
) {
    moving.owner = None;
    if moving.start.take().is_some() | resizing.start.take().is_some() {
        let _ = unsafe { ReleaseCapture() };
    }
}

/// Windows drives moves and resizes locally with `SetCapture` and receives
/// the matching button release directly, so nothing needs to be synthesised.
pub(crate) fn finish_pointer_handoff(
    _input: &mut egui::RawInput,
    _moving: &mut WindowMoveState,
    _resizing: &mut WindowResizeState,
) -> bool {
    false
}

pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    let chromeless = is_window_chromeless(window);
    // Publish the target before winit synchronously changes styles/bounds.
    // Its undecorated WM_NCCALCSIZE path otherwise clamps an IsZoomed HWND
    // to rcWork even when the requested bounds cover the complete monitor.
    if let Err(error) = prepare_window_background(window, fullscreen.is_some()) {
        tracing::warn!(%error, "prepare fullscreen client area");
    }
    window.set_fullscreen(fullscreen);
    configure_dwm_window_chromeless(window, chromeless);
}

pub(crate) fn configure_dwm_window(window: &Window) {
    configure_dwm_window_chromeless(window, is_window_chromeless(window));
}

fn configure_dwm_window_chromeless(window: &Window, chromeless: bool) {
    if let Err(error) = prepare_window_background(window, window.fullscreen().is_some()) {
        tracing::warn!(%error, "prepare window background");
    }
    let Ok(hwnd) = window_hwnd(window) else {
        return;
    };
    let dark_mode = 1_i32;
    let hide_frame = window.fullscreen().is_some() || chromeless;
    let color = crate::ui::theme::WINDOW_BORDER;
    let border_color = if hide_frame {
        DWMWA_COLOR_NONE
    } else {
        u32::from(color.r()) | (u32::from(color.g()) << 8) | (u32::from(color.b()) << 16)
    };
    let corner = if hide_frame {
        DWMWCP_DONOTROUND
    } else {
        DWMWCP_ROUNDSMALL
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_mode).cast(),
            std::mem::size_of_val(&dark_mode) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border_color).cast(),
            std::mem::size_of_val(&border_color) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

fn prepare_window_background(window: &Window, fullscreen: bool) -> Result<()> {
    let flags = if fullscreen { SUBCLASS_FULLSCREEN } else { 0 };
    anyhow::ensure!(
        unsafe {
            SetWindowSubclass(
                window_hwnd(window)?,
                Some(backdrop_proc),
                BACKDROP_SUBCLASS,
                flags,
            )
            .as_bool()
        },
        "install window background"
    );
    unsafe {
        let hwnd = window_hwnd(window)?;
        let dc = GetDC(Some(hwnd));
        paint_backdrop(hwnd, dc);
        ReleaseDC(Some(hwnd), dc);
    }
    Ok(())
}

unsafe extern "system" fn backdrop_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        let fullscreen = (data & SUBCLASS_FULLSCREEN) != 0;
        match message {
            WM_MOVING if !fullscreen && lparam.0 != 0 => {
                let mut cursor = POINT::default();
                if GetCursorPos(&raw mut cursor).is_ok() {
                    let rect = &mut *(lparam.0 as *mut RECT);
                    let position =
                        constrain_drag_position(PhysicalPosition::new(rect.left, rect.top), cursor);
                    rect.bottom = rect
                        .bottom
                        .saturating_add(position.y.saturating_sub(rect.top));
                    rect.top = position.y;
                    return LRESULT(1);
                }
            }
            WM_NCCALCSIZE if fullscreen && wparam.0 != 0 => {
                // Keep the proposed full window rectangle as the client area.
                // Normal maximization still delegates to winit's rcWork logic.
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
                paint_backdrop(hwnd, HDC(wparam.0 as _));
                return LRESULT(1);
            }
            WM_NCDESTROY => {
                chromeless_windows()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(hwnd.0 as isize));
                let _ = RemoveWindowSubclass(hwnd, Some(backdrop_proc), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

unsafe fn paint_backdrop(hwnd: HWND, dc: HDC) {
    unsafe {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_ok() {
            let color = crate::ui::theme::BG;
            let old = SetDCBrushColor(
                dc,
                COLORREF(
                    u32::from(color.r())
                        | (u32::from(color.g()) << 8)
                        | (u32::from(color.b()) << 16),
                ),
            );
            FillRect(dc, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
            SetDCBrushColor(dc, old);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowMoveState {
    start: Option<(POINT, PhysicalPosition<i32>)>,
    owner: Option<egui::Id>,
}

impl WindowMoveState {
    pub(crate) fn is_active(&self) -> bool {
        self.start.is_some()
    }

    pub(crate) fn cancel(&mut self) {
        self.owner = None;
        if self.start.take().is_some() {
            let _ = unsafe { ReleaseCapture() };
        }
    }
}

pub(crate) fn constrain_drag_position(
    position: PhysicalPosition<i32>,
    cursor: POINT,
) -> PhysicalPosition<i32> {
    // Follow the pointer's destination monitor, including monitors above the
    // primary display. Work-area coordinates also account for a top taskbar.
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        PhysicalPosition::new(position.x, position.y.max(info.rcWork.top))
    } else {
        position
    }
}

pub(crate) fn update_nonmodal_window_move(
    ctx: &egui::Context,
    window: &Window,
    response: &egui::Response,
    state: &mut WindowMoveState,
) {
    if window.fullscreen().is_some() {
        state.cancel();
        return;
    }
    let primary_down = ctx.input(|input| input.pointer.primary_down());
    if !primary_down && state.is_active() {
        state.cancel();
    }
    if state.owner.is_some_and(|id| id != response.id) {
        return;
    }
    if response.double_clicked() {
        state.cancel();
        if window.is_resizable()
            && window
                .enabled_buttons()
                .contains(winit::window::WindowButtons::MAXIMIZE)
        {
            window.set_maximized(!window.is_maximized());
        }
        return;
    }
    if response.drag_started() {
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&raw mut cursor) }.is_ok()
            && let Ok(mut origin) = window.outer_position()
        {
            if window.is_maximized() {
                let max_width = f64::from(window.outer_size().width.max(1));
                let ratio = (f64::from(cursor.x - origin.x) / max_width).clamp(0.0, 1.0);
                window.set_maximized(false);
                let restored_width = window.outer_size().width.max(1) as i32;
                let max_offset = (restored_width - 120).max(16);
                let offset_x =
                    ((ratio * f64::from(restored_width)).round() as i32).clamp(16, max_offset);
                let caption_center = (title_bar_height_pixels(window) as i32 / 2).max(12);
                origin = constrain_drag_position(
                    PhysicalPosition::new(cursor.x - offset_x, cursor.y - caption_center),
                    cursor,
                );
                window.set_outer_position(origin);
            }
            state.start = Some((cursor, origin));
            state.owner = Some(response.id);
            tracing::debug!(x = origin.x, y = origin.y, "local title drag started");
            if let Ok(hwnd) = window_hwnd(window) {
                unsafe { SetCapture(hwnd) };
            }
        }
    }
    if primary_down && let Some((start_cursor, origin)) = state.start {
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&raw mut cursor) }.is_ok() {
            let started = Instant::now();
            window.set_outer_position(constrain_drag_position(
                PhysicalPosition::new(
                    origin.x.saturating_add(cursor.x - start_cursor.x),
                    origin.y.saturating_add(cursor.y - start_cursor.y),
                ),
                cursor,
            ));
            let elapsed = started.elapsed();
            if elapsed >= Duration::from_millis(50) {
                tracing::warn!(
                    elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                    "moving local viewer HWND blocked"
                );
            }
        }
    }
    if response.drag_stopped() || !primary_down {
        if state.start.is_some() {
            tracing::debug!("local title drag ended");
        }
        state.cancel();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowResizeState {
    start: Option<WindowResizeStart>,
    pub(crate) min_size: Option<PhysicalSize<u32>>,
    pub(crate) requested_render_size: Option<PhysicalSize<u32>>,
}

impl WindowResizeState {
    pub(crate) fn is_active(&self) -> bool {
        self.start.is_some()
    }

    pub(crate) fn cancel(&mut self) {
        if self.start.take().is_some() {
            let _ = unsafe { ReleaseCapture() };
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct WindowResizeStart {
    cursor: POINT,
    origin: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    direction: ResizeDirection,
}

pub(crate) fn update_borderless_resize(
    ui: &mut egui::Ui,
    window: &Window,
    state: &mut WindowResizeState,
    aspect: Option<(u32, u32)>,
) -> bool {
    if !window.is_resizable() || window.is_maximized() || window.fullscreen().is_some() {
        state.cancel();
        return false;
    }
    let ctx = ui.ctx().clone();
    let (primary_pressed, primary_down) =
        ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down()));

    if let Some(start) = state.start {
        if !primary_down {
            state.cancel();
            return false;
        }
        ctx.set_cursor_icon(resize_cursor(start.direction));
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&raw mut cursor) }.is_ok() {
            let dx = cursor.x - start.cursor.x;
            let dy = cursor.y - start.cursor.y;
            if dx != 0 || dy != 0 {
                state.requested_render_size = Some(apply_absolute_resize(
                    window,
                    start,
                    dx,
                    dy,
                    aspect,
                    state.min_size.unwrap_or(PhysicalSize::new(640, 400)),
                ));
            }
        }
        return true;
    }

    if let Some((direction, _)) = hovered_resize_direction(ui, window) {
        if primary_pressed {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&raw mut cursor) }.is_ok()
                && let Ok(origin) = window.outer_position()
            {
                state.start = Some(WindowResizeStart {
                    cursor,
                    origin,
                    size: window.inner_size(),
                    direction,
                });
                ctx.stop_dragging();
                if let Ok(hwnd) = window_hwnd(window) {
                    unsafe { SetCapture(hwnd) };
                }
                return true;
            }
        }
    }
    false
}

fn apply_absolute_resize(
    window: &Window,
    start: WindowResizeStart,
    dx: i32,
    dy: i32,
    aspect: Option<(u32, u32)>,
    min_size: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    let west = matches!(
        start.direction,
        ResizeDirection::West | ResizeDirection::NorthWest | ResizeDirection::SouthWest
    );
    let east = matches!(
        start.direction,
        ResizeDirection::East | ResizeDirection::NorthEast | ResizeDirection::SouthEast
    );
    let north = matches!(
        start.direction,
        ResizeDirection::North | ResizeDirection::NorthEast | ResizeDirection::NorthWest
    );
    let south = matches!(
        start.direction,
        ResizeDirection::South | ResizeDirection::SouthEast | ResizeDirection::SouthWest
    );
    let mut width = start.size.width as i32
        + if east {
            dx
        } else if west {
            -dx
        } else {
            0
        };
    let mut height = start.size.height as i32
        + if south {
            dy
        } else if north {
            -dy
        } else {
            0
        };
    let min_width = min_size.width as i32;
    let min_height = min_size.height as i32;
    width = width.max(min_width);
    height = height.max(min_height);

    if let Some((video_width, video_height)) = aspect {
        let title_height = title_bar_height_pixels(window) as i32;
        let horizontal_only = (west || east) && !north && !south;
        let vertical_only = (north || south) && !west && !east;
        let width_drives = horizontal_only
            || (!vertical_only
                && i64::from(dx.abs()) * i64::from(video_height)
                    >= i64::from(dy.abs()) * i64::from(video_width));
        if width_drives {
            height = ((i64::from(width) * i64::from(video_height) + i64::from(video_width) / 2)
                / i64::from(video_width)) as i32
                + title_height;
            height = height.max(min_height);
        } else {
            let content_height = (height - title_height).max(1);
            width = ((i64::from(content_height) * i64::from(video_width)
                + i64::from(video_height) / 2)
                / i64::from(video_height)) as i32;
            width = width.max(min_width);
        }
    }

    let left = if west {
        start.origin.x + start.size.width as i32 - width
    } else {
        start.origin.x
    };
    let top = if north {
        start.origin.y + start.size.height as i32 - height
    } else {
        start.origin.y
    };
    window.set_outer_position(PhysicalPosition::new(left, top));
    let target = PhysicalSize::new(width as u32, height as u32);
    let _ = window.request_inner_size(target);
    target
}
