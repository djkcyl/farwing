//! The presenter publishes its unobstructed picture. Route winit edges before
//! egui can turn physical keys into text, navigation or clipboard commands.
mod keyboard;
mod pointer;
mod touch;
mod xwayland;

use crate::application::viewer_shortcuts::{self, Action};
use crate::features::remote_input::{
    MouseMode,
    key_route::KeyRoute,
    pointer::{self as shared, MouseTarget},
    window::{Dispatch as KeyDispatch, KeyPress, WindowInput},
};
use crate::i18n::t;
use egui::{Rect, ViewportId};
use farwing_client_core::features::stream_control::controller::handle::StreamControlHandle;
use farwing_client_core::media::geometry::PixelRect;
use std::sync::{Arc, Mutex, Weak};
use tokio_util::sync::DropGuard;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    protocol::{
        wl_registry,
        wl_seat::{self, WlSeat},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
    zwp_keyboard_shortcuts_inhibitor_v1::{
        self as inhibitor, ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
    },
};
use wayland_protocols::wp::{
    pointer_constraints::zv1::client::zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
    relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
};
use winit::{
    dpi::PhysicalPosition,
    event::WindowEvent,
    keyboard::{ModifiersState, PhysicalKey},
    platform::scancode::PhysicalKeyExtScancode,
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    window::Window,
};
use x11_dl::xlib;

#[derive(Clone, Copy)]
struct Picture {
    rect: PixelRect,
    track: i32,
    binding: u64,
    intercept_shortcuts: bool,
}

pub(crate) struct ViewerInput {
    control: StreamControlHandle,
    owner: u64,
    picture: Option<Picture>,
    touches: touch::Touches,
    pub(crate) editing: bool,
    pub(crate) actions: Vec<Action>,
    pub(crate) neutral: bool,
    pub(crate) locked: bool,
}

fn region_id(viewport: ViewportId) -> egui::Id {
    egui::Id::new(("remote-input-region", viewport))
}

impl ViewerInput {
    pub(crate) fn new(
        ctx: &egui::Context,
        viewport: ViewportId,
        control: &StreamControlHandle,
    ) -> Arc<Mutex<Self>> {
        let viewer = Arc::new(Mutex::new(Self {
            control: control.clone(),
            owner: viewport.0.value(),
            picture: None,
            touches: touch::Touches::default(),
            editing: false,
            actions: Vec::new(),
            neutral: true,
            locked: false,
        }));
        ctx.data_mut(|data| data.insert_temp(region_id(viewport), Arc::downgrade(&viewer)));
        viewer
    }

    pub(crate) fn pause(&mut self) {
        self.picture = None;
        self.pause_owner();
    }

    fn pause_owner(&mut self) {
        self.touches = touch::Touches::default();
        self.control.mouse().pause_owner(self.owner);
    }

    pub(crate) fn present(
        &mut self,
        rect: Rect,
        scale: f32,
        track: i32,
        binding: u64,
        intercept_shortcuts: bool,
    ) {
        self.picture = Some(Picture {
            rect: PixelRect {
                left: (rect.left() * scale).round() as i32,
                top: (rect.top() * scale).round() as i32,
                right: (rect.right() * scale).round() as i32,
                bottom: (rect.bottom() * scale).round() as i32,
            },
            track,
            binding,
            intercept_shortcuts,
        });
    }

    fn active(&self) -> Option<Picture> {
        self.picture.filter(|p| {
            self.control.mouse().mode() != MouseMode::View
                && !self.control.mouse().waiting_for_neutral()
                && !self.control.display_input_blocked(p.track, p.binding)
        })
    }

    fn fail(&mut self, message: String) {
        self.pause();
        self.control.mouse().fail(message);
        self.control.reconcile_mouse_failure();
    }
}

#[derive(Default)]
pub(crate) struct Capture {
    viewer: Weak<Mutex<ViewerInput>>,
    pointer: Option<PhysicalPosition<f64>>,
    keys: Keys,
    focused: bool,
    occluded: bool,
    armed: bool,
    grab: Option<pointer::Grab>,
    requested: bool,
    x11_grabbed: bool,
    wayland: Option<(Wayland, EventQueue<Wayland>)>,
}

struct Keys {
    routes: KeyRoute,
    shortcuts: WindowInput,
    modifiers: ModifiersState,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            routes: KeyRoute::new(0),
            shortcuts: WindowInput::default(),
            modifiers: ModifiersState::empty(),
        }
    }
}

impl Keys {
    fn neutral(&self) -> bool {
        self.routes.neutral() && self.modifiers.is_empty()
    }

    fn key(
        &mut self,
        viewer: &mut ViewerInput,
        key: PhysicalKey,
        down: bool,
        press: KeyPress,
        dispatch: KeyDispatch,
        inside: bool,
    ) -> bool {
        let mouse = viewer.control.mouse();
        let remote = inside && mouse.keyboard_supported();
        let Some(slot) = key_slot(key) else {
            return remote;
        };
        let route = self.routes.key_mut(slot);
        let prior = route.dispatch(down);
        if !down {
            route.blocked = false;
            if let Some(usage) = keyboard::usage(key) {
                mouse.key(viewer.owner, usage, false);
            }
            return prior.consumed;
        }
        if press.synthetic || (press.repeat && !prior.was_down) || (remote && press.suspended) {
            route.blocked = true;
            route.consumed = true;
            return true;
        }
        if prior.was_down {
            if remote
                && prior.consumed
                && !route.blocked
                && let Some(usage) = keyboard::usage(key)
                && mouse.owner_holds_key(viewer.owner, usage)
            {
                mouse.key(viewer.owner, usage, true);
            }
            return prior.consumed;
        }
        if let KeyDispatch::Shortcut(action) = dispatch {
            if matches!(
                action,
                Action::ReleaseMouse | Action::MiniWindow | Action::Close
            ) {
                viewer.pause();
            } else {
                viewer.pause_owner();
            }
            viewer.actions.push(action);
            route.consumed = true;
            self.routes.block_held();
            return true;
        }
        route.consumed = remote;
        route.blocked = !remote;
        if remote && let Some(usage) = keyboard::usage(key) {
            // Never invent a left modifier from the aggregate modifier state.
            // A chord started in local UI stays local until those keys are up.
            use winit::keyboard::KeyCode::*;
            let blocked = [
                ControlLeft,
                ControlRight,
                ShiftLeft,
                ShiftRight,
                AltLeft,
                AltRight,
                SuperLeft,
                SuperRight,
            ]
            .into_iter()
            .filter_map(|key| key_slot(key.into()))
            .any(|slot| self.routes.key(slot).blocked);
            if !blocked {
                mouse.key(viewer.owner, usage, true);
            }
        }
        remote
    }
}

// Linux XKB keycodes fit in 8 bits including the +8 offset. Reserve the
// remaining slots for mouse buttons so they share the neutral barrier.
fn key_slot(key: PhysicalKey) -> Option<u8> {
    u8::try_from(key.to_scancode()?)
        .ok()
        .filter(|s| (1..=247).contains(s))
}

// egui-winit consumes paste even when it found no clipboard text. Only the
// device center needs this fallback; the composer checks attachment permission.
fn preserve_image_paste(
    input: &mut egui::RawInput,
    before: usize,
    logical: &winit::keyboard::Key,
    physical: PhysicalKey,
    modifiers: ModifiersState,
) -> bool {
    use egui::Key;
    use winit::keyboard::{KeyCode, NamedKey};

    if !input.focused || input.events.len() != before {
        return false;
    }
    let ctrl = modifiers.control_key();
    let key = if *logical == NamedKey::Paste || physical == KeyCode::Paste {
        Key::Paste
    } else {
        let logical = logical.to_text().and_then(Key::from_name);
        if !ctrl || !(logical == Some(Key::V) || (logical.is_none() && physical == KeyCode::KeyV)) {
            return false;
        }
        Key::V
    };
    input.events.push(egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers {
            alt: modifiers.alt_key(),
            ctrl,
            shift: modifiers.shift_key(),
            command: ctrl,
            ..Default::default()
        },
    });
    true
}

impl Capture {
    fn over_picture(&self, picture: Picture) -> bool {
        self.pointer
            .is_some_and(|p| shared::in_picture(picture.rect, [p.x as i32, p.y as i32]))
    }

    fn inside(&self, viewer: &ViewerInput) -> bool {
        self.armed
            && viewer.active().is_some_and(|picture| {
                if viewer.control.mouse().relative_mode() {
                    self.locked()
                } else {
                    self.grab.is_none() && self.over_picture(picture)
                }
            })
    }

    pub(crate) fn on_event(
        &mut self,
        input: &mut egui_winit::State,
        id: ViewportId,
        window: &Window,
        event: &WindowEvent,
    ) -> bool {
        match event {
            WindowEvent::Focused(focused) => {
                self.focused = *focused;
                if !focused {
                    self.release(window);
                    self.keys = Keys::default();
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = *occluded;
                if *occluded {
                    self.release(window);
                }
            }
            WindowEvent::ModifiersChanged(mods) => self.keys.modifiers = mods.state(),
            WindowEvent::CursorLeft { .. } => {
                self.pointer = None;
                self.release(window);
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.locked() {
                    return false;
                }
                self.pointer = Some(*position);
            }
            _ => {}
        }
        let viewer = self.viewer.upgrade();
        if let Some(viewer) = viewer {
            let mut viewer = viewer.lock().unwrap_or_else(|e| e.into_inner());
            let inside = self.inside(&viewer);
            match event {
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic,
                    ..
                } if self.focused => {
                    // During a neutral barrier neither the host nor local
                    // navigation should receive a new key over the picture.
                    let waiting = !self.armed
                        && viewer.picture.is_some_and(|p| self.over_picture(p))
                        && viewer.control.mouse().mode() != MouseMode::View;
                    let press = KeyPress {
                        focused: self.focused,
                        editing: viewer.editing,
                        synthetic: *is_synthetic,
                        repeat: event.repeat,
                        suspended: self.occluded || waiting,
                        ..Default::default()
                    };
                    let down = event.state.is_pressed();
                    let dispatch = if down {
                        viewer_shortcuts::shortcut(
                            &mut self.keys.shortcuts,
                            event.physical_key,
                            self.keys.modifiers,
                            press,
                        )
                    } else {
                        KeyDispatch::Pass
                    };
                    if self.keys.key(
                        &mut viewer,
                        event.physical_key,
                        down,
                        press,
                        dispatch,
                        inside || waiting,
                    ) {
                        return true;
                    }
                }
                WindowEvent::Ime(_) if inside && viewer.control.mouse().keyboard_supported() => {
                    return true;
                }
                WindowEvent::CursorMoved { .. } => {
                    self.set_enabled(
                        window,
                        inside && viewer.picture.is_some_and(|p| p.intercept_shortcuts),
                    );
                    self.target(&viewer)
                        .report(viewer.control.mouse(), viewer.owner, None, []);
                }
                WindowEvent::Touch(touch) if self.armed && self.grab.is_none() => {
                    if viewer.touch(*touch) {
                        return true;
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    if self.button(&viewer, *button, state.is_pressed()) {
                        return true;
                    }
                }
                WindowEvent::MouseWheel { delta, .. } if inside => {
                    if let Some(units) = pointer::wheel(*delta, window.scale_factor()) {
                        self.target(&viewer)
                            .wheel(viewer.control.mouse(), viewer.owner, units);
                    }
                    return true;
                }
                _ => {}
            }
        } else if let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = event
            && let Some(slot) = key_slot(event.physical_key)
        {
            let down = event.state.is_pressed();
            let prior = self.keys.routes.key_mut(slot).dispatch(down);
            if !is_synthetic
                && viewer_shortcuts::record_key(
                    input.egui_ctx(),
                    id,
                    event.physical_key,
                    self.keys.modifiers,
                    down && !event.repeat && !prior.was_down,
                    self.keys.routes.neutral(),
                )
            {
                return true;
            }
        }
        let before = input.egui_input().events.len();
        let response = input.on_window_event(window, event);
        if id == ViewportId::ROOT
            && let WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } = event
            && event.state.is_pressed()
            && !event.repeat
            && preserve_image_paste(
                input.egui_input_mut(),
                before,
                &event.logical_key,
                event.physical_key,
                self.keys.modifiers,
            )
        {
            return true;
        }
        response.repaint
    }

    pub(crate) fn release(&mut self, window: &Window) {
        self.armed = false;
        self.keys.routes.deactivate(0);
        self.set_enabled(window, false);
        if let Some(viewer) = self.viewer.upgrade() {
            let mut viewer = viewer.lock().unwrap_or_else(|e| e.into_inner());
            viewer.pause();
            self.unlock(window, &mut viewer, None);
        } else if let Err(error) = self.release_grab(window, None) {
            tracing::warn!(%error, "failed to release pointer grab");
        }
    }

    pub(crate) fn before_frame(&mut self) {
        if let Some(viewer) = self.viewer.upgrade() {
            viewer.lock().unwrap_or_else(|e| e.into_inner()).neutral = self.keys.neutral();
        }
    }

    pub(crate) fn sync(&mut self, input: &egui_winit::State, id: ViewportId, window: &Window) {
        let next = input
            .egui_ctx()
            .data(|data| data.get_temp::<Weak<Mutex<ViewerInput>>>(region_id(id)))
            .unwrap_or_default();
        if !self.viewer.ptr_eq(&next) {
            self.release(window);
            self.viewer = next;
        }
        self.dispatch_wayland(window);
        let Some(viewer) = self.viewer.upgrade() else {
            if self.grab.is_some() || self.requested {
                self.release(window);
            }
            return;
        };
        let mut viewer = viewer.lock().unwrap_or_else(|e| e.into_inner());
        let picture = viewer.active().filter(|_| self.focused && !self.occluded);
        if picture.is_none() {
            self.armed = false;
            self.keys.routes.block_held();
            viewer.pause_owner();
        } else if self.keys.neutral() {
            self.armed = true;
        }
        if viewer.control.mouse().relative_mode() {
            if !viewer.touches.is_empty() {
                viewer.pause_owner();
            }
        } else if self.armed {
            viewer.touches.update_overlays(
                input.egui_ctx(),
                egui_winit::pixels_per_point(input.egui_ctx(), window),
            );
        }
        self.sync_pointer(window, &mut viewer, picture);
        self.set_enabled(
            window,
            self.inside(&viewer) && picture.is_some_and(|p| p.intercept_shortcuts),
        );
    }

    pub(crate) fn dispatch_wayland(&mut self, window: &Window) {
        if let Some((state, queue)) = &mut self.wayland {
            let was = state.lock.as_ref().and_then(|lock| lock.confirmed);
            if let Err(error) = queue.dispatch_pending(state) {
                tracing::warn!(%error, "Wayland input dispatch failed");
                self.release(window);
            } else if was != state.lock.as_ref().and_then(|lock| lock.confirmed) {
                window.request_redraw();
            }
        }
    }

    fn set_enabled(&mut self, window: &Window, enabled: bool) {
        if self.requested == enabled {
            return;
        }
        self.requested = enabled;
        if let Err(error) = self.update(window) {
            tracing::warn!(%error, "cannot change local shortcut capture");
        }
    }

    fn update(&mut self, window: &Window) -> Result<(), Box<dyn std::error::Error>> {
        match (
            window.display_handle()?.as_raw(),
            window.window_handle()?.as_raw(),
        ) {
            (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(handle)) => {
                let x = xlib::Xlib::open()?;
                let display = display.display.ok_or("missing X display")?.as_ptr().cast();
                // Use winit's own connection so grabbed keys still reach its event loop.
                // The window borrows both handles for the duration of these calls.
                unsafe {
                    if self.requested {
                        let mut focus = 0;
                        let mut revert = 0;
                        (x.XGetInputFocus)(display, &mut focus, &mut revert);
                        if focus != handle.window {
                            return Err("X11 keyboard focus moved to another window".into());
                        }
                        let status = (x.XGrabKeyboard)(
                            display,
                            handle.window,
                            xlib::False,
                            xlib::GrabModeAsync,
                            xlib::GrabModeAsync,
                            xlib::CurrentTime,
                        );
                        if status != xlib::GrabSuccess {
                            return Err(format!("XGrabKeyboard returned {status}").into());
                        }
                        self.x11_grabbed = true;
                    } else if self.x11_grabbed {
                        (x.XUngrabKeyboard)(display, xlib::CurrentTime);
                        (x.XFlush)(display);
                        self.x11_grabbed = false;
                    }
                }
            }
            (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(handle)) => {
                if self.wayland.is_none() {
                    // winit owns the display for the lifetime of the event loop. Our queue and
                    // proxies belong to this viewport; never disconnect the shared display.
                    let backend =
                        unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
                    let conn = Connection::from_backend(backend);
                    let mut queue = conn.new_event_queue();
                    conn.display().get_registry(&queue.handle(), ());
                    // The surface is borrowed from this viewport's live Wayland window.
                    let id = unsafe {
                        ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast())
                    }?;
                    let mut state = Wayland {
                        surface: WlSurface::from_id(&conn, id)?,
                        enabled: false,
                        manager: None,
                        relative_pointer: None,
                        constraints: None,
                        lock: None,
                        seats: Vec::new(),
                    };
                    queue.roundtrip(&mut state)?;
                    self.wayland = Some((state, queue));
                }
                let (state, queue) = self.wayland.as_mut().unwrap();
                state.enabled = self.requested;
                state.sync(&queue.handle());
                queue.flush()?;
                if state.manager.is_none() && self.requested {
                    return Err(
                        "compositor does not advertise keyboard-shortcuts-inhibit-v1".into(),
                    );
                }
            }
            _ => return Err("unsupported window backend".into()),
        }
        Ok(())
    }
}

struct Wayland {
    manager: Option<Manager>,
    relative_pointer: Option<u32>,
    constraints: Option<ZwpPointerConstraintsV1>,
    lock: Option<pointer::Lock>,
    surface: WlSurface,
    enabled: bool,
    seats: Vec<Seat>,
}

struct Seat {
    name: u32,
    seat: WlSeat,
    has_pointer: bool,
    inhibitor: Option<Inhibitor>,
    xwayland: Option<DropGuard>,
}

impl Wayland {
    fn sync(&mut self, qh: &QueueHandle<Self>) {
        for seat in &mut self.seats {
            if self.enabled
                && let Some(manager) = &self.manager
            {
                seat.inhibitor.get_or_insert_with(|| {
                    manager.inhibit_shortcuts(&self.surface, &seat.seat, qh, ())
                });
            } else if let Some(inhibitor) = seat.inhibitor.take() {
                seat.xwayland = None;
                inhibitor.destroy();
            }
        }
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        if self.seat.version() >= 5 {
            self.seat.release();
        }
    }
}

impl Drop for Wayland {
    fn drop(&mut self) {
        self.lock.take();
        if let Some(constraints) = self.constraints.take() {
            constraints.destroy();
        }
        self.seats.clear();
        if let Some(manager) = self.manager.take() {
            manager.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Wayland {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == Manager::interface().name => {
                state.manager = Some(registry.bind(name, 1, qh, ()));
            }
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == ZwpPointerConstraintsV1::interface().name => {
                state.constraints = Some(registry.bind(name, 1, qh, ()));
            }
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == ZwpRelativePointerManagerV1::interface().name => {
                state.relative_pointer = Some(name);
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlSeat::interface().name => {
                state.seats.push(Seat {
                    name,
                    seat: registry.bind(name, version.min(5), qh, ()),
                    has_pointer: false,
                    inhibitor: None,
                    xwayland: None,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                if state.relative_pointer == Some(name) {
                    state.relative_pointer = None;
                }
                state.seats.retain(|seat| seat.name != name)
            }
            _ => return,
        }
        state.sync(qh);
    }
}

delegate_noop!(Wayland: ignore Manager);
delegate_noop!(Wayland: ignore ZwpPointerConstraintsV1);

impl Dispatch<WlSeat, ()> for Wayland {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: wayland_client::WEnum::Value(capabilities),
        } = event
            && let Some(entry) = state.seats.iter_mut().find(|s| s.seat == *seat)
        {
            entry.has_pointer = capabilities.contains(wl_seat::Capability::Pointer);
        }
    }
}

impl Dispatch<Inhibitor, ()> for Wayland {
    fn event(
        state: &mut Self,
        inhibitor: &Inhibitor,
        event: inhibitor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        tracing::debug!(?event, "Wayland shortcut inhibitor");
        let Some(seat) = state
            .seats
            .iter_mut()
            .find(|s| s.inhibitor.as_ref() == Some(inhibitor))
        else {
            return;
        };
        match event {
            inhibitor::Event::Active if seat.xwayland.is_none() => {
                seat.xwayland = xwayland::capture();
            }
            inhibitor::Event::Inactive => seat.xwayland = None,
            _ => {}
        }
    }
}

#[test]
fn native_keys_stay_with_the_first_owner_until_release() {
    use farwing_client_core::{
        diagnostics::performance::PerformanceMonitor,
        features::stream_control::controller::handle::ControlEndpoints,
        media::{ConnectionMediaOptions, LocalDisplayInfo},
        protocol::peer,
    };
    use winit::keyboard::KeyCode::*;

    let profile = ConnectionMediaOptions::default()
        .resolve(LocalDisplayInfo::FALLBACK)
        .unwrap();
    let (control, _, _) = StreamControlHandle::new(
        profile,
        PerformanceMonitor::new(""),
        ControlEndpoints::watching(),
        peer::hello(&[]),
    );
    let mouse = control.mouse();
    mouse.set_keyboard_platform(farwing_protocol::Platform::Windows);
    mouse.set_ready(true);
    mouse.enable(MouseMode::Local, false).unwrap();
    mouse.confirm_neutral(mouse.activation_generation());
    let input = ViewerInput::new(&egui::Context::default(), ViewportId::ROOT, &control);
    let mut viewer = input.lock().unwrap();
    let owner = viewer.owner;
    let mut keys = Keys::default();
    let press = KeyPress::default();
    let pass = KeyDispatch::Pass;
    for key in [ControlLeft, ControlRight] {
        assert!(keys.key(&mut viewer, key.into(), true, press, pass, true));
    }
    assert!(keys.key(&mut viewer, ControlLeft.into(), false, press, pass, false));
    assert!(!mouse.owner_holds_key(owner, 0x700e0));
    assert!(mouse.owner_holds_key(owner, 0x700e4));
    for (key, usage) in [(KeyC, 0x70006), (KeyX, 0x7001b), (KeyV, 0x70019)] {
        assert!(keys.key(&mut viewer, key.into(), true, press, pass, true));
        assert!(mouse.owner_holds_key(owner, usage));
        assert!(keys.key(&mut viewer, key.into(), false, press, pass, false));
        assert!(!mouse.owner_holds_key(owner, usage));
    }
    let shortcut = KeyDispatch::Shortcut(Action::ReleaseMouse);
    assert!(keys.key(&mut viewer, KeyZ.into(), true, press, shortcut, true));
    assert!(keys.key(&mut viewer, KeyZ.into(), true, press, shortcut, true));
    assert_eq!(viewer.actions, [Action::ReleaseMouse]);
    assert!(!mouse.owner_holds_key(owner, 0x700e4));
    assert!(!mouse.owner_holds_key(owner, 0x7001d));
    assert!(!keys.neutral());
    for key in [KeyZ, ControlRight] {
        assert!(keys.key(&mut viewer, key.into(), false, press, pass, true));
    }
    assert!(keys.neutral());

    // Local paste, focus snapshots and orphaned repeats must not start a
    // remote press after the pointer or control moves back into the picture.
    assert!(!keys.key(&mut viewer, KeyV.into(), true, press, pass, false));
    assert!(!keys.key(&mut viewer, KeyV.into(), true, press, pass, true));
    assert!(!mouse.owner_holds_key(owner, 0x70019));
    assert!(!keys.key(&mut viewer, KeyV.into(), false, press, pass, true));
    for inherited in [
        KeyPress {
            synthetic: true,
            ..press
        },
        KeyPress {
            repeat: true,
            ..press
        },
        KeyPress {
            suspended: true,
            ..press
        },
    ] {
        assert!(keys.key(&mut viewer, Numpad1.into(), true, inherited, pass, true));
        assert!(!mouse.owner_holds_key(owner, 0x70059));
        assert!(!keys.neutral());
        assert!(keys.key(&mut viewer, Numpad1.into(), false, press, pass, true));
        assert!(keys.neutral());
    }
}

#[test]
fn local_image_paste_respects_text_focus_and_keyboard_layout() {
    use egui::{Event, Key};
    use winit::keyboard::{Key as NativeKey, KeyCode, NamedKey};

    let mut input = egui::RawInput {
        focused: true,
        ..Default::default()
    };
    let paste = |input: &mut egui::RawInput, logical: &str, physical: KeyCode| {
        preserve_image_paste(
            input,
            0,
            &NativeKey::Character(logical.into()),
            physical.into(),
            ModifiersState::CONTROL,
        )
    };
    input.events.push(Event::Paste("text".into()));
    assert!(!paste(&mut input, "v", KeyCode::KeyV));
    assert_eq!(input.events.len(), 1);
    input.events.clear();
    input.focused = false;
    assert!(!paste(&mut input, "v", KeyCode::KeyV));
    input.focused = true;
    assert!(!paste(&mut input, "k", KeyCode::KeyV));
    assert!(paste(&mut input, "v", KeyCode::KeyW));
    assert!(
        matches!(input.events.pop(), Some(Event::Key { key: Key::V, modifiers, .. }) if modifiers.command && modifiers.ctrl)
    );
    assert!(paste(&mut input, "м", KeyCode::KeyV));
    input.events.clear();
    assert!(preserve_image_paste(
        &mut input,
        0,
        &NativeKey::Named(NamedKey::Paste),
        KeyCode::Paste.into(),
        ModifiersState::empty()
    ));
    assert!(matches!(
        input.events.pop(),
        Some(Event::Key {
            key: Key::Paste,
            ..
        })
    ));
}
