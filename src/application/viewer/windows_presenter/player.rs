//! Playback window UI, local input and repaint orchestration.
use super::chrome::{
    PlayerChromeAction, PlayerTitleBar, borderless_resize, constrain_window_aspect,
    fit_window_to_aspect, player_title_bar, resize_window_one_to_one,
};
use super::connection::WindowsConnectionApp;
use super::screen_windows::ScreenTabBar;
use super::swapchain::fit_rect;
use super::worker::{RenderCommand, RenderWorker};
use crate::application::viewer::connection_tabs::ConnectionTabs;
use crate::application::viewer::windows_ui::{UiPresenter, UiTimingAudit, VideoWindow};
use crate::application::viewer::{
    ConnectionProgressApp, NativeViewerSession, PerformancePanelMode, PrivacyPanelUi,
    StreamControlUi, mutex_lock, show_privacy_panel_window, show_stream_control_window,
};
use crate::application::viewer_shortcuts::Action as ViewerShortcut;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::StreamControlHandle;
use crate::platform::graphics::window_hwnd;
use crate::ui::chrome::{
    WindowMoveState, WindowResizeState, set_fullscreen, title_bar_height_pixels, title_bar_panel,
};
use anyhow::{Result, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

pub(in crate::application::viewer) fn viewer_shortcut(
    modifiers: winit::keyboard::ModifiersState,
    key: winit::keyboard::PhysicalKey,
) -> Option<ViewerShortcut> {
    if crate::application::viewer_shortcuts::suspended() {
        return None;
    }
    crate::application::viewer_shortcuts::match_key(
        crate::application::viewer_shortcuts::physical_key(key)?,
        crate::application::viewer_shortcuts::modifiers(modifiers),
    )
}

pub(in crate::application::viewer) struct ThreadedWindowsApp {
    fullscreen_chrome: crate::application::viewer::fullscreen_chrome::FullscreenChrome,
    drag: Option<crate::application::viewer::windows_drag::WindowDrag>,
    _shortcuts: crate::application::viewer_shortcuts::Watcher,
    pub(in crate::application::viewer) annotation:
        crate::application::viewer::annotation::AnnotationUi,
    pub(in crate::application::viewer) modifiers: winit::keyboard::ModifiersState,
    pub(in crate::application::viewer) mouse:
        crate::application::viewer::windows_mouse::WindowMouse,
    pub(in crate::application::viewer) last_mouse_mode: crate::features::remote_input::MouseMode,
    active_touches: std::collections::BTreeMap<u64, crate::features::remote_input::TouchPoint>,
    fallback_mouse_touch: Option<u64>,
    last_touch_capture_gen: u64,
    pub(super) screen_tabs: ScreenTabBar,
    pub(in crate::application::viewer) close_requested: bool,
    pub(in crate::application::viewer) title: String,
    pub(in crate::application::viewer) performance: PerformanceMonitor,
    pub(in crate::application::viewer) stream_control: StreamControlHandle,
    pub(in crate::application::viewer) stream_control_ui: StreamControlUi,
    pub(in crate::application::viewer) privacy_panel: PrivacyPanelUi,
    pub(in crate::application::viewer) plugin_menu_open: bool,
    pub(in crate::application::viewer) display_transition_visible: bool,
    pub(in crate::application::viewer) bound_screen: u64,
    pub(in crate::application::viewer) shutdown: Arc<AtomicBool>,
    pub(in crate::application::viewer) fatal_error: Arc<Mutex<Option<String>>>,
    pub(in crate::application::viewer) egui_context: egui::Context,
    pub(in crate::application::viewer) egui_winit: egui_winit::State,
    pub(in crate::application::viewer) performance_mode: PerformancePanelMode,
    pub(in crate::application::viewer) intercept_shortcuts: bool,
    pub(in crate::application::viewer) clean_window: bool,
    cursor_in_hot_zone: bool,
    pub(in crate::application::viewer) startup_backdrop: Option<ConnectionProgressApp>,
    pub(in crate::application::viewer) connection_tabs: ConnectionTabs,
    pub(in crate::application::viewer) last_window_size: PhysicalSize<u32>,
    pub(in crate::application::viewer) pending_aspect_size: Option<PhysicalSize<u32>>,
    pub(in crate::application::viewer) last_aspect_video_size: Option<(u32, u32)>,
    display_aspect: Option<(u32, u32)>,
    pub(in crate::application::viewer) window_move: WindowMoveState,
    pub(in crate::application::viewer) window_resize: WindowResizeState,
    pub(in crate::application::viewer) timing_audit: Option<UiTimingAudit>,
    // Field order is the shutdown order: join render, close decoder, destroy child, release UI.
    pub(in crate::application::viewer) renderer: RenderWorker,
    pub(in crate::application::viewer) _session: Arc<NativeViewerSession>,
    pub(in crate::application::viewer) video_window: VideoWindow,
    pub(in crate::application::viewer) ui_presenter: UiPresenter,
    // Only successive video workers use this context; each previous worker is joined first.
    pub(in crate::application::viewer) cpu_device:
        Arc<Mutex<Option<(ID3D11Device, ID3D11DeviceContext)>>>,
}

impl ThreadedWindowsApp {
    fn display_transition_active(&self, window: &Window) -> bool {
        let annotation = self.stream_control.annotation_snapshot();
        annotation.enabled
            || annotation.toggling
            || self
                .fullscreen_chrome
                .owns_pointer(&self.egui_context, self.mouse.grabbed())
            || self
                .stream_control
                .remote_upgrade()
                .is_some_and(|upgrade| upgrade.owns_input(window.id()))
            || self.startup_backdrop.is_some()
            || self.display_transition_visible
            || crate::application::viewer::stream_menu::topology_menu::owns_input(
                &self.egui_context,
            )
            || self.egui_context.memory(|m| m.top_modal_layer().is_some())
            || self.bound_screen != self._session.screen_binding()
            || self
                .stream_control
                .display_input_blocked(self._session.track_index, self.bound_screen)
            || self
                .stream_control
                .pending_display_resolution(self._session.screen_id())
                .is_some()
    }

    fn touch_video_interactive(&self, window: &Window) -> bool {
        let snap = self.stream_control.snapshot();
        snap.ready
            && snap.mouse_mode != crate::features::remote_input::MouseMode::View
            && !self.stream_control.mouse().relative_mode()
            && !self.stream_control_ui.open
            && !self.privacy_panel.open
            && !self.plugin_menu_open
            && !self.display_transition_active(window)
            && !egui::Popup::is_any_open(&self.egui_context)
            && !self.egui_context.any_popup_open()
            && !self.egui_context.text_edit_focused()
            && !self.stream_control.drag_drop().interactive()
            && !self.screen_tabs.is_pending()
    }

    fn touch_passthrough_active(&self, window: &Window) -> bool {
        let snap = self.stream_control.snapshot();
        self.touch_video_interactive(window)
            && self.stream_control.mouse().touch_passthrough()
            && snap.remote_support_touch == Some(true)
            && self
                .stream_control
                .supports_feature(crate::account::feature_ability::Feature::PadTouch)
    }

    fn cancel_active_touches(&mut self, window: &Window) {
        let hwnd_owner = window_hwnd(window).ok().map(|h| h.0 as u64);
        if self.fallback_mouse_touch.take().is_some()
            && let Some(owner) = hwnd_owner
        {
            self.stream_control.mouse().button(owner, 1, false);
        }
        if self.active_touches.is_empty() {
            self.mouse.clear_touch_activity();
            return;
        }
        let points: Vec<_> = self.active_touches.values().copied().collect();
        self.active_touches.clear();
        if let Some(owner) = hwnd_owner {
            self.stream_control.mouse().touch_frame(owner, 4, points);
        }
        self.mouse.clear_touch_activity();
    }

    fn sync_touch_capture_generation(&mut self, window: &Window) {
        let capture_gen = self.mouse.touch_capture_generation();
        if capture_gen != self.last_touch_capture_gen {
            self.last_touch_capture_gen = capture_gen;
            if !self.active_touches.is_empty() || self.fallback_mouse_touch.is_some() {
                self.cancel_active_touches(window);
            }
        }
    }

    fn handle_touch_event(&mut self, window: &Window, touch: &winit::event::Touch) -> bool {
        self.sync_touch_capture_generation(window);
        let Ok(hwnd) = window_hwnd(window) else {
            return false;
        };
        let owner = hwnd.0 as u64;
        let Some(target) = crate::application::viewer::windows_mouse::Target::for_window(
            window,
            &self.stream_control,
            &self.egui_context,
            self._session.track_index,
            &self.renderer.current_video_size,
        ) else {
            if matches!(
                touch.phase,
                winit::event::TouchPhase::Ended | winit::event::TouchPhase::Cancelled
            ) {
                self.cancel_active_touches(window);
            }
            return false;
        };
        if !target.focused() {
            if matches!(
                touch.phase,
                winit::event::TouchPhase::Ended | winit::event::TouchPhase::Cancelled
            ) {
                self.cancel_active_touches(window);
            }
            return false;
        }
        // If UI modals, popups, menus, display transitions, or annotation overlay
        // are active, cancel any in-flight native or fallback mouse touch immediately
        // instead of continuing to forward touch motion to the remote host.
        if !self.touch_video_interactive(window) {
            if !self.active_touches.is_empty() || self.fallback_mouse_touch.is_some() {
                self.cancel_active_touches(window);
            }
            return false;
        }
        // If native touch passthrough is disabled or unsupported by the remote host,
        // winit still consumes WM_POINTER* without calling DefWindowProcW (blocking
        // Windows mouse promotion), so synthesize single-finger remote mouse input
        // directly when touching the video surface.
        if !self.touch_passthrough_active(window) {
            if !self.active_touches.is_empty() {
                self.cancel_active_touches(window);
            }
            let input = self.stream_control.mouse();
            match touch.phase {
                winit::event::TouchPhase::Started => {
                    if !self.touch_video_interactive(window)
                        || self.fallback_mouse_touch.is_some()
                        || input.waiting_for_neutral()
                    {
                        return false;
                    }
                    let Some((screen, nx, ny)) =
                        target.client_mouse_point(touch.location.x, touch.location.y, false)
                    else {
                        return false;
                    };
                    self.fallback_mouse_touch = Some(touch.id);
                    self.mouse.note_touch_activity(true);
                    input.absolute(owner, screen, nx, ny);
                    input.button(owner, 1, true);
                    return true;
                }
                winit::event::TouchPhase::Moved => {
                    if self.fallback_mouse_touch != Some(touch.id) {
                        return false;
                    }
                    if let Some((screen, nx, ny)) =
                        target.client_mouse_point(touch.location.x, touch.location.y, true)
                    {
                        input.absolute(owner, screen, nx, ny);
                    }
                    return true;
                }
                winit::event::TouchPhase::Ended | winit::event::TouchPhase::Cancelled => {
                    if self.fallback_mouse_touch != Some(touch.id) {
                        return false;
                    }
                    self.fallback_mouse_touch = None;
                    if let Some((screen, nx, ny)) =
                        target.client_mouse_point(touch.location.x, touch.location.y, true)
                    {
                        input.absolute(owner, screen, nx, ny);
                    }
                    input.button(owner, 1, false);
                    self.mouse.note_touch_activity(false);
                    return true;
                }
            }
        }
        if self.fallback_mouse_touch.take().is_some() {
            self.stream_control.mouse().button(owner, 1, false);
            self.mouse.clear_touch_activity();
        }
        let pressure = touch
            .force
            .map(|f| (f.normalized() as f32).clamp(0.0, 1.0))
            .unwrap_or(0.5);
        match touch.phase {
            winit::event::TouchPhase::Started => {
                if self.active_touches.len() >= 10 {
                    return false;
                }
                let Some((nx, ny)) =
                    target.client_touch_point(touch.location.x, touch.location.y, false)
                else {
                    return false;
                };
                let was_empty = self.active_touches.is_empty();
                let id = self
                    .active_touches
                    .get(&touch.id)
                    .map(|p| p.id)
                    .unwrap_or_else(|| {
                        (0u32..10)
                            .find(|cand| !self.active_touches.values().any(|p| p.id == *cand))
                            .unwrap_or(0)
                    });
                let new_point = crate::features::remote_input::TouchPoint {
                    id,
                    x: nx,
                    y: ny,
                    radius_x: 0.0,
                    radius_y: 0.0,
                    angle: 0.0,
                    pressure,
                };
                let mut points: Vec<_> = self
                    .active_touches
                    .iter()
                    .filter(|(k, _)| **k != touch.id)
                    .map(|(_, v)| *v)
                    .collect();
                points.push(new_point);
                // Official 4.51 & OpenUUYC host semantics: kind=1 starts a new gesture
                // (cancelling any prior contacts); additional fingers join via kind=2.
                let kind = if was_empty { 1 } else { 2 };
                if !self.stream_control.mouse().touch_frame(owner, kind, points) {
                    return false;
                }
                self.active_touches.insert(touch.id, new_point);
                self.mouse.note_touch_activity(true);
                true
            }
            winit::event::TouchPhase::Moved => {
                let Some(existing) = self.active_touches.get_mut(&touch.id) else {
                    return false;
                };
                if let Some((nx, ny)) =
                    target.client_touch_point(touch.location.x, touch.location.y, true)
                {
                    existing.x = nx;
                    existing.y = ny;
                    existing.pressure = pressure;
                }
                let points: Vec<_> = self.active_touches.values().copied().collect();
                self.stream_control.mouse().touch_frame(owner, 2, points);
                true
            }
            winit::event::TouchPhase::Ended => {
                let Some(mut point) = self.active_touches.remove(&touch.id) else {
                    return false;
                };
                if let Some((nx, ny)) =
                    target.client_touch_point(touch.location.x, touch.location.y, true)
                {
                    point.x = nx;
                    point.y = ny;
                    point.pressure = 0.0;
                }
                // Only emit kind=3 (UP) when the last finger lifts; lifting one finger
                // while others remain held must send kind=2 with the remaining contacts.
                if self.active_touches.is_empty() {
                    self.stream_control
                        .mouse()
                        .touch_frame(owner, 3, vec![point]);
                    self.mouse.note_touch_activity(false);
                } else {
                    let remaining: Vec<_> = self.active_touches.values().copied().collect();
                    self.stream_control.mouse().touch_frame(owner, 2, remaining);
                    self.mouse.note_touch_activity(true);
                }
                true
            }
            winit::event::TouchPhase::Cancelled => {
                if self.active_touches.is_empty() {
                    return false;
                }
                self.cancel_active_touches(window);
                true
            }
        }
    }

    pub(super) fn set_visible(&mut self, window: &Window, visible: bool) {
        if !visible {
            self.cancel_active_touches(window);
            self.stream_control
                .cancel_display_change(self.bound_screen as u32 as i32);
            let minimum = self.window_resize.min_size;
            self.screen_tabs.cancel_drag();
            self.window_move.cancel();
            self.window_resize.cancel();
            self.window_move = Default::default();
            self.window_resize = Default::default();
            self.window_resize.min_size = minimum;
            let _ = self
                .egui_winit
                .on_window_event(window, &WindowEvent::Focused(false));
            self.egui_context.stop_dragging();
            self.annotation.finish();
            self.stream_control.drag_drop().cancel_gesture(true);
            if let Some(drag) = &self.drag {
                drag.geometry(None);
            }
            self.renderer.plugins.disarm();
            self.mouse.release(window);
            if let Ok(hwnd) = window_hwnd(window) {
                crate::application::viewer_shortcuts::set_text_owner(hwnd.0 as u64, false);
                unsafe {
                    if windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                        let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                    }
                }
            }
            self.modifiers = winit::keyboard::ModifiersState::empty();
            self.performance.pause_presentation();
        }
        self.renderer.send(RenderCommand::Occluded(!visible));
    }

    pub(in crate::application::viewer) fn replace_session(
        &mut self,
        window: &Window,
        session: Arc<NativeViewerSession>,
    ) -> Result<()> {
        // One composition target per HWND. Keep UI composition and the video
        // child window; retire the old swap chain before attaching a new track.
        self.stream_control
            .cancel_display_change(self.bound_screen as u32 as i32);
        self.drag.take();
        self.drag = Some(crate::application::viewer::windows_drag::WindowDrag::new(
            window,
            &session.stream_control,
        )?);
        self.annotation.bind(session.stream_control.clone());
        self.stream_control_ui = StreamControlUi::default();
        if !self.stream_control.same_session(&session.stream_control) {
            self.privacy_panel = PrivacyPanelUi::default();
        }
        self.plugin_menu_open = false;
        self.pending_aspect_size = None;
        self.display_transition_visible = false;
        self.egui_context.data_mut(|data| {
            data.remove_temp::<String>(egui::Id::new("display-topology-local-error"));
        });
        self.cancel_active_touches(window);
        self.mouse.release(window);
        self.mouse = crate::application::viewer::windows_mouse::WindowMouse::new(
            window,
            &session.stream_control,
            &self.egui_context,
        );
        self.last_touch_capture_gen = self.mouse.touch_capture_generation();
        self.last_mouse_mode = crate::features::remote_input::MouseMode::View;
        self.renderer.stop();
        self.performance.pause_presentation();
        let size = self
            .video_window
            .resize(window, window.inner_size(), None)?;
        self.renderer = RenderWorker::spawn(
            self.video_window.handle(),
            size,
            &session,
            &self.egui_context,
            Arc::clone(&self.cpu_device),
        )?;
        self.title = session.title.clone();
        self.performance = session.performance.clone();
        self.stream_control = session.stream_control.clone();
        self.shutdown = Arc::clone(&session.shutdown);
        self.fatal_error = Arc::clone(&session.fatal_error);
        self.bound_screen = session.screen_binding();
        self._session = session;
        self.last_aspect_video_size = None;
        Ok(())
    }

    pub(in crate::application::viewer) fn from_session(
        window: &Window,
        session: Arc<NativeViewerSession>,
        connecting: WindowsConnectionApp,
        connection_tabs: ConnectionTabs,
        clean_window: bool,
    ) -> Result<Self> {
        let title = session.title.clone();
        let performance = session.performance.clone();
        let stream_control = session.stream_control.clone();
        let preferences = stream_control.device_preferences();
        let shutdown = Arc::clone(&session.shutdown);
        let fatal_error = Arc::clone(&session.fatal_error);
        crate::ui::chrome::set_window_chromeless(window, clean_window);
        let min_size = super::chrome::video_window_minimum(window);
        window.set_min_inner_size(Some(min_size));
        let video_window = VideoWindow::new(window)?;
        let size = video_window.resize(window, window.inner_size(), None)?;
        let cpu_device = Arc::new(Mutex::new(None));
        let renderer = RenderWorker::spawn(
            video_window.handle(),
            size,
            &session,
            &connecting.egui_context,
            Arc::clone(&cpu_device),
        )?;
        let mouse = crate::application::viewer::windows_mouse::WindowMouse::new(
            window,
            &stream_control,
            &connecting.egui_context,
        );
        let last_touch_capture_gen = mouse.touch_capture_generation();
        let mut window_resize = WindowResizeState::default();
        window_resize.min_size = Some(min_size);
        Ok(Self {
            fullscreen_chrome:
                crate::application::viewer::fullscreen_chrome::FullscreenChrome::default(),
            drag: Some(crate::application::viewer::windows_drag::WindowDrag::new(
                window,
                &stream_control,
            )?),
            _shortcuts: crate::application::viewer_shortcuts::Watcher::new()?,
            annotation: crate::application::viewer::annotation::AnnotationUi::new(
                stream_control.clone(),
                window_hwnd(window)?.0 as u64,
            ),
            mouse,
            last_mouse_mode: crate::features::remote_input::MouseMode::View,
            active_touches: std::collections::BTreeMap::new(),
            fallback_mouse_touch: None,
            last_touch_capture_gen,
            modifiers: winit::keyboard::ModifiersState::empty(),
            screen_tabs: ScreenTabBar::default(),
            close_requested: false,
            title,
            performance,
            stream_control,
            stream_control_ui: StreamControlUi::default(),
            privacy_panel: PrivacyPanelUi::default(),
            plugin_menu_open: false,
            display_transition_visible: false,
            bound_screen: session.screen_binding(),
            shutdown,
            fatal_error,
            egui_context: connecting.egui_context,
            egui_winit: connecting.egui_winit,
            performance_mode: preferences.performance_mode,
            intercept_shortcuts: preferences.intercept_shortcuts,
            clean_window,
            cursor_in_hot_zone: false,
            startup_backdrop: Some(connecting.progress),
            connection_tabs,
            last_window_size: window.inner_size(),
            pending_aspect_size: None,
            last_aspect_video_size: None,
            display_aspect: None,
            window_move: WindowMoveState::default(),
            window_resize,
            timing_audit: connecting.timing_audit,
            renderer,
            _session: session,
            video_window,
            ui_presenter: connecting.presenter,
            cpu_device,
        })
    }

    pub(in crate::application::viewer) fn on_window_event(
        &mut self,
        window: &Window,
        event: &WindowEvent,
        event_loop: &ActiveEventLoop,
    ) -> Result<()> {
        self.sync_touch_capture_generation(window);
        if let WindowEvent::ModifiersChanged(modifiers) = event {
            self.modifiers = modifiers.state();
        }
        if matches!(event, WindowEvent::KeyboardInput {event:key,..}
            if key.state == winit::event::ElementState::Pressed
                && key.physical_key == winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Escape))
            && self.stream_control.drag_drop().interactive()
        {
            self.stream_control.drag_drop().cancel_gesture(false);
            window.request_redraw();
            return Ok(());
        }
        if let WindowEvent::KeyboardInput {
            event: key,
            is_synthetic: false,
            ..
        } = event
            && window.has_focus()
            && (!crate::platform::windows::input::system::own_message()
                || self.stream_control.mouse().accepts_host_input())
            && !self.egui_context.text_edit_focused()
            && key.state == winit::event::ElementState::Pressed
            && let Some(shortcut) = viewer_shortcut(self.modifiers, key.physical_key)
        {
            if !key.repeat {
                self.apply_shortcut(window, shortcut)?;
                window.request_redraw();
                if !self.close_requested {
                    self.refresh_mouse(window, event_loop);
                }
            }
            return Ok(());
        }
        // A touch on the fullscreen ball or strip belongs to the local bar,
        // never to the remote: the whole gesture skips egui and the video.
        if self
            .fullscreen_chrome
            .intercept_touch(&self.egui_context, event)
        {
            window.request_redraw();
            return Ok(());
        }
        if let WindowEvent::Touch(touch) = event
            && self.handle_touch_event(window, touch)
        {
            return Ok(());
        }
        let response =
            crate::ui::windows::on_egui_window_event(&mut self.egui_winit, window, event);
        if let WindowEvent::Focused(focused) = event {
            tracing::debug!(focused, mouse_mode = ?self.stream_control.mouse().mode(),
                "viewer input focus changed");
            if *focused {
                // Present once on focus gain so external DXGI capture hooks can
                // attach even when the remote desktop is currently static (0 FPS).
                self.renderer.send(RenderCommand::Redraw);
            }
        }
        if matches!(
            event,
            WindowEvent::Focused(false) | WindowEvent::Occluded(true)
        ) {
            self.cancel_active_touches(window);
            self.annotation.finish();
            self.renderer.plugins.disarm();
            self.mouse.release(window);
        }
        if matches!(event, WindowEvent::Focused(false)) {
            self.stream_control.drag_drop().cancel_gesture(true);
            self.modifiers = winit::keyboard::ModifiersState::empty();
            if let Ok(hwnd) = window_hwnd(window) {
                crate::application::viewer_shortcuts::set_text_owner(hwnd.0 as u64, false);
            }
        }
        let annotation = self.stream_control.annotation_snapshot();
        let in_hot_zone = if let WindowEvent::CursorMoved { position, .. } = event {
            let size = window.inner_size();
            let scale = window.scale_factor().max(1.0);
            let edge = 14.0 * scale;
            let top = if self.clean_window {
                22.0 * scale
            } else if window.fullscreen().is_some() {
                f64::from(crate::ui::theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE.y) * scale
                    + 8.0 * scale
            } else {
                f64::from(super::title_bar_height_pixels(window)).max(edge)
            };
            !(position.y > top
                && position.x > edge
                && position.x + edge < f64::from(size.width)
                && position.y + edge < f64::from(size.height))
        } else {
            false
        };
        let was_in_hot_zone = self.cursor_in_hot_zone;
        if matches!(event, WindowEvent::CursorMoved { .. }) {
            self.cursor_in_hot_zone = in_hot_zone;
        }
        let pure_video_cursor_move = matches!(
            event,
            WindowEvent::CursorMoved { .. }
                if !in_hot_zone
                    && !was_in_hot_zone
                    && !self.stream_control_ui.open
                    && !self.privacy_panel.open
                    && !self.plugin_menu_open
                    && !annotation.enabled
                    && !annotation.toggling
                    && !self.stream_control.drag_drop().interactive()
                    && !self.display_transition_visible
                    && !self.screen_tabs.is_pending()
                    && !self.window_move.is_active()
                    && !self.window_resize.is_active()
                    && !self.fullscreen_chrome.is_expanded()
                    && !egui::Popup::is_any_open(&self.egui_context)
                    && !self.egui_context.any_popup_open()
                    && (self.clean_window || !self.egui_context.is_pointer_over_egui())
                    && !self
                        .fullscreen_chrome
                        .owns_pointer(&self.egui_context, self.mouse.grabbed())
        );
        if response.repaint
            && !matches!(event, WindowEvent::RedrawRequested)
            && !pure_video_cursor_move
        {
            window.request_redraw();
        }
        match event {
            WindowEvent::ScaleFactorChanged { .. } => {
                let min = super::chrome::video_window_minimum(window);
                window.set_min_inner_size(Some(min));
                self.window_resize.min_size = Some(min);
            }
            WindowEvent::Resized(size) => {
                self.enforce_aspect_after_resize(window, *size);
                self.resize_targets(window, *size)?;
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.draw_ui(window)?,
            WindowEvent::Occluded(occluded) => {
                self.renderer.send(RenderCommand::Occluded(*occluded));
            }
            _ => {}
        }
        let local_motion = matches!(event, WindowEvent::CursorMoved { .. })
            && !crate::platform::windows::input::system::own_message();
        self.refresh_mouse_after_event(window, event_loop, local_motion);
        if let WindowEvent::MouseWheel { delta, .. } = event {
            self.mouse.wheel(*delta);
        }
        Ok(())
    }

    pub(in crate::application::viewer) fn apply_shortcut(
        &mut self,
        window: &Window,
        shortcut: ViewerShortcut,
    ) -> Result<()> {
        self.renderer.plugins.disarm();
        match shortcut {
            ViewerShortcut::ReleaseMouse => {
                self.mouse.release(window);
                if let Err(error) = self
                    .stream_control
                    .set_mouse_mode(crate::features::remote_input::MouseMode::View)
                {
                    self.stream_control.mouse().fail(error.to_string());
                }
            }
            ViewerShortcut::Fullscreen => {
                self.cancel_active_touches(window);
                self.screen_tabs.cancel_drag();
                self.mouse.release(window);
                self.pending_aspect_size = None;
                let minimum = self.window_resize.min_size;
                self.window_move.cancel();
                self.window_resize.cancel();
                self.window_move = WindowMoveState::default();
                self.window_resize = WindowResizeState::default();
                self.window_resize.min_size = minimum;
                self.stream_control_ui.open = false;
                self.privacy_panel.open = false;
                self.plugin_menu_open = false;
                let fullscreen = window
                    .fullscreen()
                    .is_none()
                    .then(|| winit::window::Fullscreen::Borderless(window.current_monitor()));
                set_fullscreen(window, fullscreen);
                self.fullscreen_chrome
                    .sync(self.floating_chrome_mode(window));
                // A maximized window may keep the same outer size. Update
                // the video origin even if no size-change event follows.
                self.resize_targets(window, window.inner_size())?;
            }
            ViewerShortcut::CleanWindow => {
                self.set_clean_window(window, !self.clean_window)?;
            }
            ViewerShortcut::Close => {
                self.mouse.release(window);
                self.close_requested = true;
            }
            ViewerShortcut::Performance => {
                let prefs = self.stream_control.device_preferences();
                if !prefs.performance_always_visible {
                    self.performance_mode =
                        crate::application::viewer::PerformancePanelMode::Compact;
                    self.stream_control
                        .set_performance_mode(self.performance_mode);
                    self.stream_control.set_performance_always_visible(true);
                } else if prefs.performance_mode
                    == crate::application::viewer::PerformancePanelMode::Compact
                {
                    self.performance_mode =
                        crate::application::viewer::PerformancePanelMode::Detailed;
                    self.stream_control
                        .set_performance_mode(self.performance_mode);
                } else {
                    self.performance_mode =
                        crate::application::viewer::PerformancePanelMode::Compact;
                    self.stream_control
                        .set_performance_mode(self.performance_mode);
                    self.stream_control.set_performance_always_visible(false);
                }
            }
            ViewerShortcut::PrevScreen | ViewerShortcut::NextScreen => {
                let delta = if shortcut == ViewerShortcut::PrevScreen {
                    -1
                } else {
                    1
                };
                if self.screen_tabs.select_relative(delta) {
                    self.cancel_active_touches(window);
                    self.screen_tabs.cancel_drag();
                    self.stream_control_ui.open = false;
                    self.privacy_panel.open = false;
                    self.plugin_menu_open = false;
                }
            }
        }
        window.request_redraw();
        Ok(())
    }

    fn sync_device_view_preferences(&mut self, window: &Window) {
        let preferences = self.stream_control.device_preferences();
        self.performance_mode = preferences.performance_mode;
        if self.intercept_shortcuts != preferences.intercept_shortcuts {
            self.mouse.release(window);
            self.intercept_shortcuts = preferences.intercept_shortcuts;
        }
    }

    pub(super) fn refresh_mouse(&mut self, window: &Window, event_loop: &ActiveEventLoop) {
        self.refresh_mouse_after_event(window, event_loop, false);
    }

    fn refresh_mouse_after_event(
        &mut self,
        window: &Window,
        event_loop: &ActiveEventLoop,
        local_motion: bool,
    ) {
        self.sync_device_view_preferences(window);
        let display_aspect = self
            .stream_control
            .display_aspect(self._session.track_index);
        if self.display_aspect != display_aspect {
            self.mouse.release(window);
            self.display_aspect = display_aspect;
            self.renderer
                .send(RenderCommand::DisplayAspect(display_aspect));
            if let Err(error) = self.video_window.resize(
                window,
                window.inner_size(),
                self.current_presentation_size(),
            ) {
                tracing::warn!(%error, "update video surface aspect layout");
            }
        }
        if let Ok(hwnd) = window_hwnd(window) {
            crate::application::viewer::windows_keyboard::finish_lock_releases(hwnd.0 as u64);
        }
        if let Ok(hwnd) = window_hwnd(window)
            && let Some(shortcut) =
                crate::application::viewer::windows_keyboard::take_shortcut(hwnd.0 as u64)
            && window.has_focus()
            && let Err(error) = self.apply_shortcut(window, shortcut)
        {
            self.stream_control.mouse().fail(error.to_string());
        }
        if self.close_requested {
            self.renderer.plugins.disarm();
            self.mouse.release(window);
            return;
        }
        let mode = self.stream_control.mouse().mode();
        if self.last_mouse_mode != crate::features::remote_input::MouseMode::View
            && mode == crate::features::remote_input::MouseMode::View
            && self.stream_control.mouse().error().is_some()
        {
            self.stream_control.reconcile_mouse_failure();
        }
        if self.last_mouse_mode != mode && mode != crate::features::remote_input::MouseMode::View {
            self.stream_control_ui.open = false;
            self.privacy_panel.open = false;
            self.plugin_menu_open = false;
            window.request_redraw();
        }
        self.last_mouse_mode = mode;
        self.sync_touch_capture_generation(window);
        if (!self.touch_passthrough_active(window) && !self.active_touches.is_empty())
            || (!self.touch_video_interactive(window) && self.fallback_mouse_touch.is_some())
        {
            self.cancel_active_touches(window);
        }
        // The visible transition owns the obscured desktop, like a local menu.
        // Release held input while it is shown; the title bar remains interactive.
        let display_transition = self.display_transition_active(window);
        if let Some(drag) = &self.drag {
            let available = !display_transition
                && !self.stream_control_ui.open
                && !self.privacy_panel.open
                && !self.plugin_menu_open
                && !self.screen_tabs.is_pending()
                && !window.is_minimized().unwrap_or(false);
            drag.geometry(
                available
                    .then(|| {
                        crate::application::viewer::windows_mouse::Target::for_window(
                            window,
                            &self.stream_control,
                            &self.egui_context,
                            self._session.track_index,
                            &self.renderer.current_video_size,
                        )
                    })
                    .flatten(),
            );
        }
        if window.has_focus()
            && !window.is_minimized().unwrap_or(false)
            && !display_transition
            && !self.stream_control.drag_drop().interactive()
            && !self.stream_control_ui.open
            && !self.privacy_panel.open
            && !self.plugin_menu_open
            && !self.screen_tabs.is_pending()
            && !egui::Popup::is_any_open(&self.egui_context)
            && !self.egui_context.any_popup_open()
            && !self.egui_context.text_edit_focused()
            && let Err(error) = self.stream_control.restore_input_control()
        {
            self.stream_control.mouse().fail(error.to_string());
        }
        self.renderer.plugins.input_context(
            self.stream_control.mouse().clone(),
            window_hwnd(window).map_or(0, |h| h.0 as u64),
            window.has_focus()
                && !window.is_minimized().unwrap_or(false)
                && !self.plugin_menu_open
                && !self.stream_control_ui.open
                && !self.privacy_panel.open
                && !display_transition
                && !self.screen_tabs.is_pending()
                && !egui::Popup::is_any_open(&self.egui_context)
                && !self.egui_context.any_popup_open()
                && !self.egui_context.text_edit_focused(),
        );
        self.mouse.refresh(
            window,
            &self.egui_context,
            &self.stream_control,
            self._session.track_index,
            &self.renderer.current_video_size,
            self.intercept_shortcuts,
            self.stream_control_ui.open
                || self.privacy_panel.open
                || self.plugin_menu_open
                || self.screen_tabs.is_pending()
                || display_transition,
            local_motion,
            event_loop,
        );
    }

    pub(in crate::application::viewer) fn draw_ui(&mut self, window: &Window) -> Result<()> {
        self.sync_device_view_preferences(window);
        self.egui_context
            .request_repaint_after(Duration::from_millis(500));
        if self.renderer.first_presented.load(Ordering::Acquire) {
            self.startup_backdrop = None;
        }
        let started = Instant::now();
        let input = self.egui_winit.take_egui_input(window);
        let mut view = crate::application::viewer::stream_menu::LocalViewSettings {
            performance_mode: self.performance_mode,
            performance_always_visible: self
                .stream_control
                .device_preferences()
                .performance_always_visible,
            intercept_shortcuts: self.intercept_shortcuts,
            clean_window: self.clean_window,
            send_ctrl_alt_del: false,
        };
        let mut chrome_action = PlayerChromeAction::default();
        let fullscreen = window.fullscreen().is_some();
        let floating_mode = self.floating_chrome_mode(window);
        self.fullscreen_chrome.sync(floating_mode);
        let resize_aspect = self.current_presentation_size();
        let plugin_video_size = self.current_presentation_size();
        let output = self.egui_context.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            if self.clean_window {
                if !fullscreen {
                    let _ = borderless_resize(
                        ui,
                        window,
                        Some((&mut self.window_resize, resize_aspect)),
                    );
                }
                if let Some(loading) = &mut self.startup_backdrop {
                    loading.draw(ui);
                    return;
                }
                self.display_transition_visible = false;
                let resize_active = self.window_resize.is_active();
                let menu_open =
                    self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open;
                let pending = self.window_move.is_active()
                    || self.screen_tabs.is_pending()
                    || self.screen_tabs.error.is_some();
                let windowed_resizable = !fullscreen && !window.is_maximized();
                chrome_action = self.fullscreen_chrome.show(
                    &ctx,
                    self.mouse.grabbed(),
                    menu_open,
                    pending,
                    windowed_resizable,
                    resize_active,
                    |ui, _, inner_width| {
                        super::chrome::show_clean_toolbar(
                            ui,
                            inner_width,
                            PlayerTitleBar {
                                screens: &mut self.screen_tabs,
                                connections: &self.connection_tabs,
                                window,
                                title: &self.title,
                                performance: &self.performance,
                                stream_control: &self.stream_control,
                                stream_control_ui: &mut self.stream_control_ui,
                                privacy_panel: &mut self.privacy_panel,
                                plugin_menu_open: &mut self.plugin_menu_open,
                                annotation_panel_open: self.annotation.is_open(),
                                move_state: (!fullscreen).then_some(&mut self.window_move),
                            },
                        )
                    },
                );
                let top_popover_was_open =
                    self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open;
                let menu_inset = self.fullscreen_chrome.menu_inset(&ctx);
                let menu_top = if !fullscreen && !window.is_maximized() {
                    60.0
                } else {
                    52.0
                };
                if top_popover_was_open || self.fullscreen_chrome.is_expanded() {
                    show_stream_control_window(
                        &ctx,
                        &self.stream_control,
                        &mut self.stream_control_ui,
                        &mut view,
                        &self.renderer.output,
                        self._session.screen_id(),
                        window
                            .current_monitor()
                            .map(|m| (m.size().width, m.size().height)),
                        egui::vec2(-114.0 - menu_inset, menu_top),
                    );
                    show_privacy_panel_window(
                        &ctx,
                        &self.stream_control,
                        &mut self.privacy_panel,
                        window_hwnd(window).ok().map(|h| h.0 as usize),
                        egui::vec2(-148.0 - menu_inset, menu_top),
                    );
                    self.renderer.plugins.window(
                        &ctx,
                        &mut self.plugin_menu_open,
                        crate::application::viewer::stream_menu::menu_style,
                        egui::vec2(-182.0 - menu_inset, menu_top),
                    );
                    if top_popover_was_open
                        && (self.stream_control_ui.open
                            || self.privacy_panel.open
                            || self.plugin_menu_open)
                        && !egui::Popup::is_any_open(&ctx)
                        && !ctx.any_popup_open()
                        && ctx.memory(|m| m.top_modal_layer().is_none())
                        && ctx
                            .input(|i| i.pointer.primary_pressed() || i.pointer.secondary_pressed())
                        && let Some(pos) = ctx.input(|i| i.pointer.interact_pos())
                        && !self
                            .fullscreen_chrome
                            .expanded_rect()
                            .is_some_and(|r| r.contains(pos))
                        && ctx
                            .layer_id_at(pos)
                            .is_none_or(|layer| layer.order == egui::Order::Background)
                    {
                        self.stream_control_ui.open = false;
                        self.privacy_panel.open = false;
                        self.plugin_menu_open = false;
                    }
                    crate::ui::controls::show_notices(&ctx);
                }
                let control_snap = self.stream_control.snapshot();
                let viewing_only = control_snap.mouse_mode
                    == crate::features::remote_input::MouseMode::View
                    && !control_snap.mouse_pending;
                if viewing_only && !resize_active {
                    let rect = ctx.content_rect();
                    let mut drag_rect = if !fullscreen && !window.is_maximized() {
                        rect.shrink(crate::ui::chrome::RESIZE_EDGE_PX)
                    } else {
                        rect
                    };
                    if let Some(bar_rect) = self.fullscreen_chrome.expanded_rect() {
                        drag_rect.min.y = drag_rect.min.y.max(bar_rect.bottom());
                    }
                    if drag_rect.is_positive() {
                        let bg = ui.new_child(egui::UiBuilder::new().max_rect(drag_rect).layer_id(
                            egui::LayerId::new(
                                egui::Order::Background,
                                ui.id().with("clean-window-bg"),
                            ),
                        ));
                        let response = bg.interact(
                            drag_rect,
                            ui.id().with("clean-window-surface"),
                            egui::Sense::click_and_drag(),
                        );
                        let popup_open = egui::Popup::is_any_open(&ctx)
                            || ctx.any_popup_open()
                            || self.stream_control_ui.open
                            || self.privacy_panel.open
                            || self.plugin_menu_open;
                        if !fullscreen && !popup_open {
                            crate::ui::chrome::update_nonmodal_window_move(
                                &ctx,
                                window,
                                &response,
                                &mut self.window_move,
                            );
                        } else if !self.fullscreen_chrome.is_expanded() {
                            self.window_move.cancel();
                        }
                        response.context_menu(|ui| {
                            crate::application::viewer::stream_menu::menu_style(ui);
                            ui.set_width(crate::ui::theme::CONTEXT_MENU_WIDTH);
                            let clean_key = crate::application::viewer_shortcuts::label(
                                ViewerShortcut::CleanWindow,
                            );
                            let exit_detail = if clean_key != "未绑定" {
                                clean_key.as_str()
                            } else {
                                ""
                            };
                            if crate::ui::controls::menu_row(
                                ui,
                                "退出无边框无 UI 模式",
                                exit_detail,
                                None,
                                true,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.toggle_clean_window = true;
                                ui.close();
                            }
                            if crate::ui::controls::menu_row(
                                ui,
                                "画质与串流设置",
                                "",
                                None,
                                true,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.open_stream_settings = true;
                                ui.close();
                            }
                            ui.separator();
                            let one_to_one_enabled = !window.is_maximized()
                                && !fullscreen
                                && self.performance.snapshot().decoded_resolution.is_some();
                            if crate::ui::controls::menu_row(
                                ui,
                                "1:1 实际像素",
                                "",
                                None,
                                one_to_one_enabled,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.one_to_one = true;
                                ui.close();
                            }
                            let fs_key = crate::application::viewer_shortcuts::label(
                                ViewerShortcut::Fullscreen,
                            );
                            let fs_detail = if fs_key != "未绑定" {
                                fs_key.as_str()
                            } else {
                                ""
                            };
                            if crate::ui::controls::menu_row(
                                ui,
                                if fullscreen {
                                    "退出全屏"
                                } else {
                                    "切换全屏"
                                },
                                fs_detail,
                                None,
                                true,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.toggle_fullscreen = true;
                                ui.close();
                            }
                            if crate::ui::controls::menu_row(
                                ui,
                                "开启键鼠控制",
                                "",
                                None,
                                control_snap.ready,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.toggle_mouse = true;
                                ui.close();
                            }
                            ui.separator();
                            let close_key =
                                crate::application::viewer_shortcuts::label(ViewerShortcut::Close);
                            let close_detail = if close_key != "未绑定" {
                                close_key.as_str()
                            } else {
                                ""
                            };
                            if crate::ui::controls::menu_row(
                                ui,
                                "关闭窗口",
                                close_detail,
                                None,
                                true,
                                false,
                            )
                            .clicked()
                            {
                                chrome_action.close = true;
                                ui.close();
                            }
                        });
                    }
                } else if resize_active || !self.fullscreen_chrome.is_expanded() {
                    self.window_move.cancel();
                }
                return;
            }
            if fullscreen {
                let mouse_grabbed = self.mouse.grabbed();
                if self.fullscreen_chrome.dismisses_menu(&ctx) {
                    self.stream_control_ui.open = false;
                    self.privacy_panel.open = false;
                    self.plugin_menu_open = false;
                }
                let menu_open =
                    self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open;
                let pending = self.screen_tabs.is_pending() || self.screen_tabs.error.is_some();
                chrome_action = self.fullscreen_chrome.show(
                    &ctx,
                    mouse_grabbed,
                    menu_open,
                    pending,
                    false,
                    false,
                    |ui, _, _| {
                        player_title_bar(
                            ui,
                            PlayerTitleBar {
                                screens: &mut self.screen_tabs,
                                connections: &self.connection_tabs,
                                window,
                                title: &self.title,
                                performance: &self.performance,
                                stream_control: &self.stream_control,
                                stream_control_ui: &mut self.stream_control_ui,
                                privacy_panel: &mut self.privacy_panel,
                                plugin_menu_open: &mut self.plugin_menu_open,
                                annotation_panel_open: self.annotation.is_open(),
                                move_state: None,
                            },
                        )
                    },
                );
            } else {
                let _ =
                    borderless_resize(ui, window, Some((&mut self.window_resize, resize_aspect)));
                title_bar_panel(
                    ui,
                    "viewer-toolbar",
                    title_bar_height_pixels(window) as f32 / ctx.pixels_per_point(),
                    |ui| {
                        chrome_action = player_title_bar(
                            ui,
                            PlayerTitleBar {
                                screens: &mut self.screen_tabs,
                                connections: &self.connection_tabs,
                                window,
                                title: &self.title,
                                performance: &self.performance,
                                stream_control: &self.stream_control,
                                stream_control_ui: &mut self.stream_control_ui,
                                privacy_panel: &mut self.privacy_panel,
                                plugin_menu_open: &mut self.plugin_menu_open,
                                annotation_panel_open: self.annotation.is_open(),
                                move_state: Some(&mut self.window_move),
                            },
                        );
                    },
                );
            }
            if let Some(loading) = &mut self.startup_backdrop {
                loading.draw(ui);
                return;
            }
            self.display_transition_visible = crate::application::viewer::display_transition::show(
                &ctx,
                &self.stream_control,
                self._session.screen_id(),
                ui.available_rect_before_wrap(),
            );
            let top_popover_was_open =
                self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open;
            let menu_inset = self.fullscreen_chrome.menu_inset(&ctx);
            show_stream_control_window(
                &ctx,
                &self.stream_control,
                &mut self.stream_control_ui,
                &mut view,
                &self.renderer.output,
                self._session.screen_id(),
                window
                    .current_monitor()
                    .map(|m| (m.size().width, m.size().height)),
                egui::vec2(-114.0 - menu_inset, 52.0),
            );
            show_privacy_panel_window(
                &ctx,
                &self.stream_control,
                &mut self.privacy_panel,
                window_hwnd(window).ok().map(|h| h.0 as usize),
                egui::vec2(-148.0 - menu_inset, 52.0),
            );
            self.renderer.plugins.window(
                &ctx,
                &mut self.plugin_menu_open,
                crate::application::viewer::stream_menu::menu_style,
                egui::vec2(-182.0 - menu_inset, 52.0),
            );
            let top_bar_logical = title_bar_height_pixels(window) as f32 / ctx.pixels_per_point();
            if top_popover_was_open
                && (self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open)
                && !egui::Popup::is_any_open(&ctx)
                && !ctx.any_popup_open()
                && ctx.memory(|m| m.top_modal_layer().is_none())
                && ctx.input(|i| i.pointer.primary_pressed() || i.pointer.secondary_pressed())
                && let Some(pos) = ctx.input(|i| i.pointer.interact_pos())
                && pos.y > top_bar_logical
                && ctx
                    .layer_id_at(pos)
                    .is_none_or(|layer| layer.order == egui::Order::Background)
            {
                self.stream_control_ui.open = false;
                self.privacy_panel.open = false;
                self.plugin_menu_open = false;
            }
            let top_popover_open =
                self.stream_control_ui.open || self.privacy_panel.open || self.plugin_menu_open;
            let size = window.inner_size();
            let top = title_bar_height_pixels(window);
            if let Some((w, h)) = plugin_video_size {
                let r = fit_rect(w, h, size.width, size.height.saturating_sub(top));
                let scale = ctx.pixels_per_point();
                self.renderer.plugins.paint(
                    &ctx,
                    size.width as f32 / scale,
                    size.height as f32 / scale,
                    [
                        r.left as f32 / scale,
                        (r.top as f32 + top as f32) / scale,
                        r.right as f32 / scale,
                        (r.bottom as f32 + top as f32) / scale,
                    ],
                );
            }
            let annotation_rect = plugin_video_size.map(|(w, h)| {
                let r = fit_rect(w, h, size.width, size.height.saturating_sub(top));
                let scale = ctx.pixels_per_point();
                egui::Rect::from_min_max(
                    egui::pos2(r.left as f32 / scale, (r.top as f32 + top as f32) / scale),
                    egui::pos2(
                        r.right as f32 / scale,
                        (r.bottom as f32 + top as f32) / scale,
                    ),
                )
            });
            self.annotation.draw(
                ui,
                self._session.screen_id(),
                annotation_rect,
                self.display_transition_visible
                    || self.screen_tabs.is_pending()
                    || top_popover_open
                    || top_popover_was_open
                    || self.stream_control.drag_drop().interactive()
                    || self.egui_context.memory(|m| m.top_modal_layer().is_some())
                    || crate::application::viewer::stream_menu::topology_menu::owns_input(
                        &self.egui_context,
                    )
                    || self
                        .stream_control
                        .remote_upgrade()
                        .is_some_and(|upgrade| upgrade.owns_input(window.id()))
                    || self
                        .stream_control
                        .display_input_blocked(self._session.track_index, self.bound_screen),
                top_popover_open,
                window.has_focus(),
            );
            if let Some(perf_action) = crate::application::viewer::show_performance_overlay(
                &ctx,
                &self.performance,
                &self.stream_control.audio(),
                view.performance_mode,
                view.performance_always_visible,
                annotation_rect.unwrap_or_else(|| ui.available_rect_before_wrap()),
                "performance-grid-d3d11",
            ) {
                match perf_action {
                    crate::application::viewer::hud::PerformanceOverlayAction::Close => {
                        view.performance_always_visible = false;
                    }
                    crate::application::viewer::hud::PerformanceOverlayAction::Compact => {
                        view.performance_mode =
                            crate::application::viewer::PerformancePanelMode::Compact;
                    }
                }
            }
            if let Some(upgrade) = self.stream_control.remote_upgrade() {
                upgrade.show(&ctx, window.id(), &self.stream_control);
            }
            if let Some(drag) = &self.drag {
                drag.show(&ctx);
            }
            crate::ui::controls::show_notices(&ctx);
            if window.has_focus()
                && !self.stream_control_ui.open
                && !self.privacy_panel.open
                && !self.plugin_menu_open
            {
                crate::application::viewer::polling_warning::show(
                    &ctx,
                    self.stream_control.mouse(),
                    ui.available_rect_before_wrap(),
                );
            }
        });
        if self.performance_mode != view.performance_mode {
            self.stream_control
                .set_performance_mode(view.performance_mode);
            self.performance_mode = view.performance_mode;
        }
        self.stream_control
            .set_performance_always_visible(view.performance_always_visible);
        if self.intercept_shortcuts != view.intercept_shortcuts {
            self.mouse.release(window);
            self.intercept_shortcuts = view.intercept_shortcuts;
            self.stream_control
                .set_intercept_shortcuts(view.intercept_shortcuts);
        }
        if view.send_ctrl_alt_del && window.has_focus() {
            self.mouse.release(window);
            let result = window_hwnd(window)
                .and_then(|hwnd| self.stream_control.mouse().send_ctrl_alt_del(hwnd.0 as u64));
            match result {
                Ok(()) => {
                    self.stream_control_ui.local_error = None;
                    self.stream_control_ui.open = false;
                }
                Err(error) => self.stream_control_ui.local_error = Some(error.to_string()),
            }
            window.request_redraw();
        }
        if let Ok(hwnd) = window_hwnd(window) {
            crate::application::viewer_shortcuts::set_text_owner(
                hwnd.0 as u64,
                self.egui_context.text_edit_focused()
                    || crate::plugins::capturing_shortcut(&self.egui_context),
            );
        }
        let (renderer_output, platform_output, viewports) = egui_directx11::split_output(output);
        let immediate = viewports
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.repaint_delay.is_zero());
        chrome_action.close |= viewports
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| {
                viewport
                    .commands
                    .iter()
                    .any(|cmd| matches!(cmd, egui::ViewportCommand::Close))
            });
        crate::ui::windows::handle_egui_platform_output(
            &mut self.egui_winit,
            window,
            platform_output,
        );
        let layout_elapsed = started.elapsed();
        let presented = self.ui_presenter.render_or_recover(
            window,
            &self.egui_context,
            renderer_output,
            true,
        )?;
        if let Some(audit) = UiTimingAudit::active(&mut self.timing_audit, started) {
            audit.record(
                started,
                layout_elapsed,
                started.elapsed().saturating_sub(layout_elapsed),
                immediate,
                presented.presented(),
            );
        }
        if let Some(size) = self.window_resize.requested_render_size.take() {
            self.resize_targets(window, size)?;
        }
        let current_video_size = self.current_presentation_size();
        if current_video_size != self.last_aspect_video_size {
            self.video_window
                .resize(window, window.inner_size(), current_video_size)?;
            if current_video_size.is_some() {
                self.fit_window_to_current_aspect(window);
            }
        }
        self.last_aspect_video_size = current_video_size;
        if chrome_action.toggle_fullscreen
            || (chrome_action.exit_fullscreen && window.fullscreen().is_some())
        {
            self.apply_shortcut(window, ViewerShortcut::Fullscreen)?;
        }
        if chrome_action.open_stream_settings {
            self.set_clean_window(window, false)?;
            self.stream_control_ui.open = true;
            window.request_redraw();
        } else if chrome_action.toggle_clean_window {
            self.set_clean_window(window, !self.clean_window)?;
        } else if view.clean_window != self.clean_window {
            self.set_clean_window(window, view.clean_window)?;
        }
        if chrome_action.close {
            self.mouse.release(window);
            self.close_requested = true;
        }
        if chrome_action.toggle_annotation {
            self.mouse.release(window);
            self.renderer.plugins.disarm();
            self.stream_control_ui.open = false;
            self.privacy_panel.open = false;
            self.plugin_menu_open = false;
            if !self.stream_control.annotation_snapshot().supported
                && !self.stream_control.annotation_snapshot().enabled
                && let Some(upgrade) = self.stream_control.remote_upgrade()
            {
                upgrade.prompt(window.id(), "批注");
            } else {
                self.annotation.toggle();
            }
            window.request_redraw();
        }
        if chrome_action.toggle_mouse {
            let state = self.stream_control.snapshot();
            let mode = if state.mouse_mode != crate::features::remote_input::MouseMode::View
                || state.mouse_pending
            {
                self.mouse.release(window);
                crate::features::remote_input::MouseMode::View
            } else {
                state.mouse_preference
            };
            if mode != crate::features::remote_input::MouseMode::View {
                crate::ui::controls::clear_notice(&self.egui_context, "remote-input-error");
            }
            if let Err(error) = self.stream_control.set_mouse_mode(mode) {
                self.stream_control.mouse().fail(error.to_string());
            }
            window.request_redraw();
        }
        if chrome_action.one_to_one {
            self.resize_window_one_to_one(window);
        }
        if let Some(error) = mutex_lock(&self.fatal_error).clone() {
            bail!(error);
        }
        Ok(())
    }

    fn floating_chrome_mode(
        &self,
        window: &Window,
    ) -> crate::application::viewer::fullscreen_chrome::FloatingChromeMode {
        if self.clean_window && self.startup_backdrop.is_none() {
            crate::application::viewer::fullscreen_chrome::FloatingChromeMode::Clean
        } else if !self.clean_window && window.fullscreen().is_some() {
            crate::application::viewer::fullscreen_chrome::FloatingChromeMode::Fullscreen
        } else {
            crate::application::viewer::fullscreen_chrome::FloatingChromeMode::Off
        }
    }

    pub(in crate::application::viewer) fn set_clean_window(
        &mut self,
        window: &Window,
        enabled: bool,
    ) -> Result<()> {
        if self.clean_window == enabled {
            return Ok(());
        }
        let old_top = title_bar_height_pixels(window);
        self.clean_window = enabled;
        self.cancel_active_touches(window);
        self.screen_tabs.cancel_drag();
        self.mouse.release(window);
        self.pending_aspect_size = None;
        self.window_move.cancel();
        self.window_resize.cancel();
        if enabled {
            self.stream_control_ui.open = false;
            self.privacy_panel.open = false;
            self.plugin_menu_open = false;
            self.display_transition_visible = false;
            self.annotation.finish();
            egui::Popup::close_all(&self.egui_context);
        }
        self.fullscreen_chrome
            .sync(self.floating_chrome_mode(window));
        crate::ui::chrome::set_window_chromeless(window, enabled);
        let min_size = super::chrome::video_window_minimum(window);
        window.set_min_inner_size(Some(min_size));
        self.window_resize.min_size = Some(min_size);
        if !window.is_maximized() && window.fullscreen().is_none() {
            if self.current_presentation_size().is_some() {
                self.fit_window_to_current_aspect(window);
            } else {
                let current = window.inner_size();
                let new_top = title_bar_height_pixels(window);
                let target_height = if enabled {
                    current.height.saturating_sub(old_top).max(min_size.height)
                } else {
                    current.height.saturating_add(new_top).max(min_size.height)
                };
                let target = PhysicalSize::new(current.width.max(min_size.width), target_height);
                if target != current {
                    let _ = window.request_inner_size(target);
                }
                super::chrome::fit_window_in_work_area(window, false);
            }
        }
        self.resize_targets(window, window.inner_size())?;
        window.request_redraw();
        Ok(())
    }

    pub(in crate::application::viewer) fn resize_targets(
        &mut self,
        window: &Window,
        size: PhysicalSize<u32>,
    ) -> Result<()> {
        self.ui_presenter.resize(size)?;
        let video_size =
            self.video_window
                .resize(window, size, self.current_presentation_size())?;
        self.renderer.send(RenderCommand::Resize(
            if size.width == 0 || size.height == 0 {
                PhysicalSize::new(0, 0)
            } else {
                video_size
            },
        ));
        Ok(())
    }

    pub(in crate::application::viewer) fn current_presentation_size(&self) -> Option<(u32, u32)> {
        mutex_lock(&self.renderer.current_video_size).map(|(width, height, rotation)| {
            let size = if rotation == 90 || rotation == 270 {
                (height, width)
            } else {
                (width, height)
            };
            self.display_aspect.unwrap_or(size)
        })
    }

    pub(in crate::application::viewer) fn enforce_aspect_after_resize(
        &mut self,
        window: &Window,
        size: PhysicalSize<u32>,
    ) {
        constrain_window_aspect(
            window,
            size,
            self.current_presentation_size(),
            &mut self.last_window_size,
            &mut self.pending_aspect_size,
        );
    }

    pub(in crate::application::viewer) fn fit_window_to_current_aspect(&mut self, window: &Window) {
        if let Some(video_size) = self.current_presentation_size() {
            fit_window_to_aspect(window, video_size, &mut self.pending_aspect_size);
        }
    }

    pub(in crate::application::viewer) fn resize_window_one_to_one(&mut self, window: &Window) {
        let video_size = mutex_lock(&self.renderer.current_video_size).map(|(w, h, rotation)| {
            let size = if matches!(rotation, 90 | 270) {
                (h, w)
            } else {
                (w, h)
            };
            crate::media::geometry::DisplayAspect::size(size, self.display_aspect)
        });
        if let Some(video_size) = video_size {
            resize_window_one_to_one(window, video_size, &mut self.pending_aspect_size);
        }
    }
}

impl Drop for ThreadedWindowsApp {
    fn drop(&mut self) {
        self.mouse.clear_touch_activity();
        self.stream_control
            .cancel_display_change(self.bound_screen as u32 as i32);
        self.renderer.stop();
        self.performance.pause_presentation();
    }
}
