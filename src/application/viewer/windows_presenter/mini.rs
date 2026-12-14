//! Mini window: the viewer as a small window above the others, picture
//! only. Control is released while it lasts; dragging moves the window, and
//! a double click or its restore button brings back the window as it was.
//! The state belongs to the window, so it outlives the player drawn in it.
use crate::i18n::t;
use crate::platform::graphics::window_hwnd;
use crate::ui::controls::{ViewerCaptionIcon as Icon, viewer_caption_button as icon_button};
use crate::ui::theme;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};
use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, MINMAXINFO, SendMessageW, WM_GETMINMAXINFO, WS_EX_TOPMOST,
};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::window::{Window, WindowButtons, WindowId, WindowLevel};

/// Smallest mini window, in points.
const MINIMUM: (f64, f64) = (240.0, 135.0);
/// Share of the work area's width a first mini window takes.
const SHARE: f64 = 0.25;
/// Gap to the work area's edges, in points.
const MARGIN: f64 = 16.0;

/// The window as it was before it became a mini window.
struct Normal {
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    maximized: bool,
    minimum: Option<LogicalSize<f64>>,
    buttons: WindowButtons,
    topmost: bool,
}

/// Where the last mini window was, for the next one.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    x: i32,
    y: i32,
    /// In points.
    width: f64,
}

fn windows() -> MutexGuard<'static, HashMap<WindowId, Normal>> {
    static WINDOWS: OnceLock<Mutex<HashMap<WindowId, Normal>>> = OnceLock::new();
    WINDOWS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(in crate::application::viewer) fn active(window: &Window) -> bool {
    windows().contains_key(&window.id())
}

/// The smallest size the window takes while it is a mini window.
pub(in crate::application::viewer) fn minimum_size(window: &Window) -> PhysicalSize<u32> {
    LogicalSize::new(MINIMUM.0, MINIMUM.1).to_physical(window.scale_factor())
}

/// `picture` is the presented picture's size, for the window's shape.
pub(in crate::application::viewer) fn enter(window: &Window, picture: Option<(u32, u32)>) {
    if active(window) {
        return;
    }
    if window.fullscreen().is_some() {
        crate::ui::chrome::set_fullscreen(window, None);
    }
    let maximized = window.is_maximized();
    if maximized {
        window.set_maximized(false);
    }
    let scale = window.scale_factor();
    let normal = Normal {
        position: window.outer_position().unwrap_or_default(),
        size: window.inner_size(),
        maximized,
        minimum: minimum(window).map(|size| size.to_logical(scale)),
        buttons: window.enabled_buttons(),
        topmost: topmost(window),
    };
    windows().insert(window.id(), normal);
    crate::ui::chrome::set_compact(window, true);
    // No maximize: dragging to the top edge must not snap it full size.
    window.set_enabled_buttons(WindowButtons::CLOSE | WindowButtons::MINIMIZE);
    window.set_min_inner_size(Some(LogicalSize::new(MINIMUM.0, MINIMUM.1)));
    window.set_window_level(WindowLevel::AlwaysOnTop);
    let (position, size) = placement(window, picture);
    window.set_outer_position(position);
    let _ = window.request_inner_size(size);
}

pub(in crate::application::viewer) fn leave(window: &Window) {
    let Some(normal) = windows().remove(&window.id()) else {
        return;
    };
    remember(window);
    crate::ui::chrome::set_compact(window, false);
    if !normal.topmost {
        window.set_window_level(WindowLevel::Normal);
    }
    window.set_min_inner_size(normal.minimum);
    window.set_enabled_buttons(normal.buttons);
    window.set_outer_position(normal.position);
    let _ = window.request_inner_size(normal.size);
    if normal.maximized {
        window.set_maximized(true);
    }
}

/// A closing window: its place is kept for the next mini window.
pub(in crate::application::viewer) fn forget(window: &Window) {
    if windows().remove(&window.id()).is_some() {
        remember(window);
        crate::ui::chrome::set_compact(window, false);
    }
}

#[derive(Default)]
pub(in crate::application::viewer) struct MiniAction {
    pub(in crate::application::viewer) restore: bool,
    pub(in crate::application::viewer) close: bool,
    pub(in crate::application::viewer) drag: bool,
}

/// The whole window moves it; restore and close show while the pointer is
/// over it. Draw before the resize edges so those keep the borders.
pub(in crate::application::viewer) fn show(ui: &mut egui::Ui) -> MiniAction {
    let ctx = ui.ctx().clone();
    let mut action = MiniAction::default();
    let response = ui.interact(
        ctx.content_rect(),
        ui.id().with("mini-window-move"),
        egui::Sense::click_and_drag(),
    );
    action.restore = response.double_clicked();
    action.drag = response.drag_started();
    if ctx.input(|input| input.pointer.hover_pos().is_some()) {
        egui::Area::new(egui::Id::new("mini-window-controls"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-8.0, 8.0))
            .movable(false)
            .show(&ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme::BG)
                    .corner_radius(theme::PANEL_RADIUS)
                    .inner_margin(egui::Margin::same(4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            action.restore |=
                                icon_button(ui, Icon::Restore, false, t().viewer.exit_mini_window)
                                    .clicked();
                            action.close =
                                icon_button(ui, Icon::Close, false, t().common.close).clicked();
                        });
                    });
            });
    }
    action
}

fn placement(
    window: &Window,
    picture: Option<(u32, u32)>,
) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let scale = window.scale_factor();
    let work = super::chrome::monitor_work_area(window);
    let (left, right, bottom) = work.map_or((0, 1920, 1080), |r| (r.left, r.right, r.bottom));
    let work_width = f64::from((right - left).max(1));
    let saved = load();
    let smallest = MINIMUM.0 * scale;
    let width = saved
        .as_ref()
        .map_or(work_width * SHARE, |saved| saved.width * scale)
        .clamp(smallest, (work_width * 0.75).max(smallest));
    let (picture_width, picture_height) = picture.unwrap_or((16, 9));
    let height = (width * f64::from(picture_height) / f64::from(picture_width.max(1)))
        .max(MINIMUM.1 * scale);
    let size = PhysicalSize::new(width.round() as u32, height.round() as u32);
    let position = saved
        .and_then(|saved| on_screen(PhysicalPosition::new(saved.x, saved.y), size))
        .unwrap_or_else(|| {
            let margin = (MARGIN * scale).round() as i32;
            PhysicalPosition::new(
                right - size.width as i32 - margin,
                bottom - size.height as i32 - margin,
            )
        });
    (position, size)
}

/// `position` moved inside the work area its window's centre is on; none
/// when that centre is on no screen (a monitor since unplugged).
fn on_screen(
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
) -> Option<PhysicalPosition<i32>> {
    let centre = POINT {
        x: position.x + size.width as i32 / 2,
        y: position.y + size.height as i32 / 2,
    };
    let monitor = unsafe { MonitorFromPoint(centre, MONITOR_DEFAULTTONULL) };
    if monitor.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let work = info.rcWork;
    Some(PhysicalPosition::new(
        position
            .x
            .min(work.right - size.width as i32)
            .max(work.left),
        position
            .y
            .min(work.bottom - size.height as i32)
            .max(work.top),
    ))
}

/// The window's own minimum size; winit answers this message itself.
fn minimum(window: &Window) -> Option<PhysicalSize<u32>> {
    let hwnd = window_hwnd(window).ok()?;
    let mut info = MINMAXINFO::default();
    unsafe {
        SendMessageW(
            hwnd,
            WM_GETMINMAXINFO,
            Some(WPARAM(0)),
            Some(LPARAM(&raw mut info as isize)),
        );
    }
    let size = info.ptMinTrackSize;
    (size.x > 0 && size.y > 0).then(|| PhysicalSize::new(size.x as u32, size.y as u32))
}

fn topmost(window: &Window) -> bool {
    window_hwnd(window).is_ok_and(|hwnd| {
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        style as u32 & WS_EX_TOPMOST.0 != 0
    })
}

fn path() -> Option<std::path::PathBuf> {
    crate::product::local_data_dir()
        .ok()
        .map(|directory| directory.join("mini-window.json"))
}

fn load() -> Option<Saved> {
    let bytes = std::fs::read(path()?).ok()?;
    serde_json::from_slice(&bytes)
        .ok()
        .filter(|saved: &Saved| saved.width.is_finite() && saved.width > 0.0)
}

fn remember(window: &Window) {
    let (Ok(position), Some(path)) = (window.outer_position(), path()) else {
        return;
    };
    let saved = Saved {
        x: position.x,
        y: position.y,
        width: f64::from(window.inner_size().width) / window.scale_factor(),
    };
    let result = serde_json::to_vec(&saved)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory)?;
            }
            std::fs::write(&path, bytes)
        });
    if let Err(error) = result {
        tracing::debug!(%error, "mini window place not saved");
    }
}
