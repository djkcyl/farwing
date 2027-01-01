//! Window manipulation for X11 and Wayland behind the shared borderless chrome.
//!
//! Wayland gives a client no way to place its own window, so moving and
//! resizing are handed to the compositor through winit's drag requests. The
//! gesture then runs outside the application, which is why there is no cursor
//! tracking or pointer capture here.
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use winit::dpi::PhysicalSize;
use winit::window::{Fullscreen, ResizeDirection, Window, WindowId};

fn chromeless_windows() -> &'static Mutex<HashSet<WindowId>> {
    static WINDOWS: OnceLock<Mutex<HashSet<WindowId>>> = OnceLock::new();
    WINDOWS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn is_window_chromeless(window: &Window) -> bool {
    chromeless_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&window.id())
}

pub(crate) fn set_window_chromeless(window: &Window, chromeless: bool) {
    let mut set = chromeless_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if chromeless {
        set.insert(window.id());
    } else {
        set.remove(&window.id());
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowMoveState {
    /// Set once a title drag has been handed to the window manager so egui's
    /// local pointer/drag state can be released on the next input pass.
    handed_off: bool,
}

impl WindowMoveState {
    pub(crate) fn is_active(&self) -> bool {
        self.handed_off
    }

    pub(crate) fn cancel(&mut self) {
        self.handed_off = false;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WindowResizeState {
    handed_off: bool,
    pub(crate) min_size: Option<PhysicalSize<u32>>,
    /// The compositor decides the new size, so nothing is requested up front.
    pub(crate) requested_render_size: Option<PhysicalSize<u32>>,
}

impl WindowResizeState {
    pub(crate) fn is_active(&self) -> bool {
        self.handed_off
    }

    pub(crate) fn cancel(&mut self) {
        self.handed_off = false;
    }
}

pub(crate) fn cancel_pointer_operation(
    moving: &mut WindowMoveState,
    resizing: &mut WindowResizeState,
) {
    moving.handed_off = false;
    resizing.handed_off = false;
}

/// Completes a compositor move/resize handoff by synthesising the primary
/// button release that X11/Wayland window managers consume during their grab.
///
/// Without this, egui keeps `pointer.down[Primary]` and `dragged_id` stuck on
/// the title bar or resize border after the grab ends, preventing subsequent
/// drags (such as moving a window right after resizing or dragging it once).
pub(crate) fn finish_pointer_handoff(
    input: &mut egui::RawInput,
    moving: &mut WindowMoveState,
    resizing: &mut WindowResizeState,
) -> bool {
    let handed_off =
        std::mem::take(&mut moving.handed_off) | std::mem::take(&mut resizing.handed_off);
    if !handed_off {
        return false;
    }
    // Move far offscreen before releasing so a border resize (which senses
    // drag without click and starts before exceeding max_click_dist) cannot
    // record a spurious click or double-click anchor.
    const OFFSCREEN: egui::Pos2 = egui::pos2(-1.0e6, -1.0e6);
    input.events.push(egui::Event::PointerMoved(OFFSCREEN));
    input.events.push(egui::Event::PointerButton {
        pos: OFFSCREEN,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::default(),
    });
    input.events.push(egui::Event::PointerGone);
    true
}

fn record_compositor_handoff(ctx: &egui::Context, handed_off: &mut bool) {
    ctx.stop_dragging();
    *handed_off = true;
}

/// The window manager sizes a fullscreen window itself; nothing to prepare.
pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    window.set_fullscreen(fullscreen);
    configure_dwm_window(window);
}

/// The desktop environment owns titlebar styling; only the icon is ours.
pub(crate) fn configure_dwm_window(window: &Window) {
    window.set_window_icon(Some(crate::ui::branding::window_icon()));
}

pub(crate) fn update_nonmodal_window_move(
    ctx: &egui::Context,
    window: &Window,
    response: &egui::Response,
    state: &mut WindowMoveState,
) {
    if window.fullscreen().is_some() {
        state.handed_off = false;
        return;
    }
    if response.double_clicked() {
        state.handed_off = false;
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
        if !window.has_focus() {
            tracing::debug!("skipping compositor title drag on unfocused window");
            return;
        }
        // Let the X11/Wayland WM unmaximize a maximized window natively during
        // the move grab; calling set_maximized(false) synchronously before
        // drag_window() races with _NET_WM_MOVERESIZE on Mutter and aborts the
        // move after shrinking the window.
        match window.drag_window() {
            Ok(()) => {
                record_compositor_handoff(ctx, &mut state.handed_off);
                tracing::debug!("compositor title drag started");
            }
            Err(error) => tracing::debug!(%error, "compositor refused a window move"),
        }
    }
}

pub(crate) fn begin_borderless_resize(
    ctx: &egui::Context,
    window: &Window,
    direction: ResizeDirection,
    state: &mut WindowResizeState,
) -> bool {
    if !window.has_focus() {
        tracing::debug!("skipping compositor resize on unfocused window");
        return false;
    }
    match window.drag_resize_window(direction) {
        Ok(()) => {
            record_compositor_handoff(ctx, &mut state.handed_off);
            true
        }
        Err(error) => {
            tracing::debug!(%error, "compositor refused a window resize");
            false
        }
    }
}

pub(crate) fn update_borderless_resize(
    ui: &mut egui::Ui,
    window: &Window,
    state: &mut WindowResizeState,
    _aspect: Option<(u32, u32)>,
) -> bool {
    if !window.is_resizable() || window.is_maximized() || window.fullscreen().is_some() {
        state.cancel();
        return false;
    }
    if let Some((direction, _)) = super::hovered_resize_direction(ui, window)
        && ui.ctx().input(|i| i.pointer.primary_pressed())
    {
        return begin_borderless_resize(ui.ctx(), window, direction, state);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        moving: &mut WindowMoveState,
        resizing: &mut WindowResizeState,
    ) -> (bool, bool, bool) {
        let mut title_drag_started = false;
        let mut resize_drag_started = false;
        let mut title_clicked = false;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let resize = ui.interact(
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 6.0)),
                ui.id().with(("resize", 0usize)),
                egui::Sense::drag(),
            );
            if resize.drag_started() {
                resize_drag_started = true;
                record_compositor_handoff(ui.ctx(), &mut resizing.handed_off);
            }
            let title = ui.interact(
                egui::Rect::from_min_size(egui::pos2(0.0, 6.0), egui::vec2(800.0, 36.0)),
                ui.id().with("window-title-drag"),
                egui::Sense::click_and_drag(),
            );
            if title.clicked() {
                title_clicked = true;
            }
            if title.drag_started() {
                title_drag_started = true;
                record_compositor_handoff(ui.ctx(), &mut moving.handed_off);
            }
        });
        output.textures_delta.clear();
        (title_drag_started, resize_drag_started, title_clicked)
    }

    #[test]
    fn repeated_title_drag_works_when_wm_swallows_button_release() {
        let ctx = egui::Context::default();
        let mut moving = WindowMoveState::default();
        let mut resizing = WindowResizeState::default();
        let mut queued = egui::RawInput::default();

        // Prime widget rects.
        frame(&ctx, 0.0, Vec::new(), &mut moving, &mut resizing);

        // First drag on the title bar.
        frame(
            &ctx,
            0.1,
            vec![
                egui::Event::PointerMoved(egui::pos2(200.0, 20.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(200.0, 20.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            &mut moving,
            &mut resizing,
        );
        let (started, _, _) = frame(
            &ctx,
            0.2,
            vec![egui::Event::PointerMoved(egui::pos2(220.0, 20.0))],
            &mut moving,
            &mut resizing,
        );
        assert!(started, "first title drag should start");
        assert!(finish_pointer_handoff(
            &mut queued,
            &mut moving,
            &mut resizing
        ));

        // WM grabs pointer and only delivers CursorLeft (PointerGone), swallowing ButtonRelease.
        queued.events.push(egui::Event::PointerGone);
        let (_, _, clicked) = frame(
            &ctx,
            0.3,
            std::mem::take(&mut queued.events),
            &mut moving,
            &mut resizing,
        );
        assert!(!clicked, "handoff release must not synthesise a click");
        assert!(ctx.dragged_id().is_none());
        assert!(!ctx.input(|i| i.pointer.primary_down()));

        // Second drag on the title bar must start cleanly without an extra click.
        frame(
            &ctx,
            0.4,
            vec![
                egui::Event::PointerMoved(egui::pos2(240.0, 20.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(240.0, 20.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            &mut moving,
            &mut resizing,
        );
        let (started_again, _, _) = frame(
            &ctx,
            0.5,
            vec![egui::Event::PointerMoved(egui::pos2(260.0, 20.0))],
            &mut moving,
            &mut resizing,
        );
        assert!(
            started_again,
            "second title drag must start after swallowed release"
        );
    }

    #[test]
    fn title_drag_works_immediately_after_border_resize_without_button_release() {
        let ctx = egui::Context::default();
        let mut moving = WindowMoveState::default();
        let mut resizing = WindowResizeState::default();
        let mut queued = egui::RawInput::default();

        frame(&ctx, 0.0, Vec::new(), &mut moving, &mut resizing);

        // User shrinks window by dragging top edge; WM swallows ButtonRelease.
        let (_, resize_started, _) = frame(
            &ctx,
            0.1,
            vec![
                egui::Event::PointerMoved(egui::pos2(200.0, 2.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(200.0, 2.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            &mut moving,
            &mut resizing,
        );
        assert!(resize_started, "border resize should start");
        assert!(finish_pointer_handoff(
            &mut queued,
            &mut moving,
            &mut resizing
        ));

        queued.events.push(egui::Event::PointerGone);
        let (_, _, clicked) = frame(
            &ctx,
            0.2,
            std::mem::take(&mut queued.events),
            &mut moving,
            &mut resizing,
        );
        assert!(!clicked);
        assert!(ctx.dragged_id().is_none());
        assert!(!ctx.input(|i| i.pointer.primary_down()));

        // Immediately dragging the shrunk window's title bar must work.
        frame(
            &ctx,
            0.3,
            vec![
                egui::Event::PointerMoved(egui::pos2(200.0, 20.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(200.0, 20.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            &mut moving,
            &mut resizing,
        );
        let (title_started, _, _) = frame(
            &ctx,
            0.4,
            vec![egui::Event::PointerMoved(egui::pos2(220.0, 20.0))],
            &mut moving,
            &mut resizing,
        );
        assert!(
            title_started,
            "title drag must start right after shrinking via border resize"
        );
    }
}
