//! Keyboard ownership follows the focused remote picture, independently for each viewport.
use egui::{Event, Key, Modifiers, Pos2, Rect, ViewportId};
use std::sync::{Arc, Mutex, Weak};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    protocol::{wl_registry, wl_seat::WlSeat, wl_surface::WlSurface},
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
    zwp_keyboard_shortcuts_inhibitor_v1::{
        self as inhibitor, ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
    },
};
use winit::{
    event::{ElementState, WindowEvent},
    keyboard::{KeyCode, NamedKey, PhysicalKey},
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    window::Window,
};
use x11_dl::xlib;

/// The viewer owns keyboard and clipboard input only inside this rectangle.
#[derive(Clone, Copy)]
pub(crate) struct RemoteInputRegion {
    pub rect: Rect,
    pub intercept_shortcuts: bool,
}

type Region = Mutex<Option<RemoteInputRegion>>;

fn region_id(viewport: ViewportId) -> egui::Id {
    egui::Id::new(("remote-input-region", viewport))
}

pub(crate) fn remote_input_region(ctx: &egui::Context, viewport: ViewportId) -> Arc<Region> {
    let region = Arc::new(Mutex::new(None));
    ctx.data_mut(|data| data.insert_temp(region_id(viewport), Arc::downgrade(&region)));
    region
}

fn clipboard_press(
    physical: PhysicalKey,
    logical: &winit::keyboard::Key,
    modifiers: Modifiers,
) -> Option<Event> {
    use winit::keyboard::Key as Logical;
    // Match the physical key egui-winit will report on release, even when the
    // logical shortcut is elsewhere (e.g. Dvorak C on the QWERTY I key).
    let physical_key = match physical {
        PhysicalKey::Code(code) => match code {
            KeyCode::KeyA => Some(Key::A),
            KeyCode::KeyB => Some(Key::B),
            KeyCode::KeyC => Some(Key::C),
            KeyCode::KeyD => Some(Key::D),
            KeyCode::KeyE => Some(Key::E),
            KeyCode::KeyF => Some(Key::F),
            KeyCode::KeyG => Some(Key::G),
            KeyCode::KeyH => Some(Key::H),
            KeyCode::KeyI => Some(Key::I),
            KeyCode::KeyJ => Some(Key::J),
            KeyCode::KeyK => Some(Key::K),
            KeyCode::KeyL => Some(Key::L),
            KeyCode::KeyM => Some(Key::M),
            KeyCode::KeyN => Some(Key::N),
            KeyCode::KeyO => Some(Key::O),
            KeyCode::KeyP => Some(Key::P),
            KeyCode::KeyQ => Some(Key::Q),
            KeyCode::KeyR => Some(Key::R),
            KeyCode::KeyS => Some(Key::S),
            KeyCode::KeyT => Some(Key::T),
            KeyCode::KeyU => Some(Key::U),
            KeyCode::KeyV => Some(Key::V),
            KeyCode::KeyW => Some(Key::W),
            KeyCode::KeyX => Some(Key::X),
            KeyCode::KeyY => Some(Key::Y),
            KeyCode::KeyZ => Some(Key::Z),
            KeyCode::Comma => Some(Key::Comma),
            KeyCode::Period => Some(Key::Period),
            KeyCode::Slash => Some(Key::Slash),
            KeyCode::Semicolon => Some(Key::Semicolon),
            KeyCode::Quote => Some(Key::Quote),
            KeyCode::Minus => Some(Key::Minus),
            KeyCode::Equal => Some(Key::Equals),
            KeyCode::BracketLeft => Some(Key::OpenBracket),
            KeyCode::BracketRight => Some(Key::CloseBracket),
            KeyCode::Backslash => Some(Key::Backslash),
            KeyCode::Backquote => Some(Key::Backtick),
            KeyCode::Cut => Some(Key::Cut),
            KeyCode::Copy => Some(Key::Copy),
            KeyCode::Paste => Some(Key::Paste),
            _ => None,
        },
        PhysicalKey::Unidentified(_) => None,
    };
    // egui-winit falls back to the physical shortcut on non-Latin layouts.
    let key = match logical {
        Logical::Named(NamedKey::Cut) => Key::Cut,
        Logical::Named(NamedKey::Copy) => Key::Copy,
        Logical::Named(NamedKey::Paste) => Key::Paste,
        Logical::Named(_) => return None,
        _ => logical
            .to_text()
            .and_then(Key::from_name)
            .or(physical_key)?,
    };
    match key {
        Key::Cut | Key::Copy | Key::Paste => {}
        Key::C | Key::V | Key::X if modifiers.command => {}
        _ => return None,
    }
    Some(Event::Key {
        key,
        physical_key,
        pressed: true,
        repeat: false,
        modifiers,
    })
}

#[derive(Default)]
pub(crate) struct Capture {
    pointer: Option<Pos2>,
    modifiers: Modifiers,
    requested: bool,
    x11_grabbed: bool,
    wayland: Option<(Wayland, EventQueue<Wayland>)>,
}

impl Capture {
    fn region(&self, input: &egui_winit::State, id: ViewportId) -> Option<RemoteInputRegion> {
        if !input.egui_input().focused {
            return None;
        }
        let pos = self.pointer?;
        let region = input
            .egui_ctx()
            .data(|data| data.get_temp::<Weak<Region>>(region_id(id)))?
            .upgrade()?;
        region
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|r| r.rect.contains(pos))
    }

    pub(crate) fn on_event(
        &mut self,
        input: &mut egui_winit::State,
        id: ViewportId,
        window: &Window,
        event: &WindowEvent,
    ) -> bool {
        // egui-winit translates these presses into Cut/Copy/Paste and reads the local
        // clipboard on paste. Keep the physical key for the remote HID path instead.
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = event
            && event.state == ElementState::Pressed
            && self.region(input, id).is_some()
            && let Some(key) =
                clipboard_press(event.physical_key, &event.logical_key, self.modifiers)
        {
            input.egui_input_mut().events.push(key);
            return true;
        }

        let previous = input.egui_input().events.len();
        let response = input.on_window_event(window, event);
        // egui-winit handles text paste. Preserve an otherwise consumed press
        // for the chat composer to request an image from the local clipboard.
        if id == ViewportId::ROOT
            && input.egui_input().focused
            && input.egui_input().events.len() == previous
            && let WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } = event
            && event.state.is_pressed()
            && !event.repeat
        {
            let logical = event.logical_key.to_text().and_then(Key::from_name);
            let paste =
                event.logical_key == NamedKey::Paste || event.physical_key == KeyCode::Paste;
            if paste
                || (self.modifiers.ctrl
                    && (logical == Some(Key::V)
                        || (logical.is_none() && event.physical_key == KeyCode::KeyV)))
            {
                input.egui_input_mut().events.push(Event::Key {
                    key: if paste { Key::Paste } else { Key::V },
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: self.modifiers,
                });
                return true;
            }
        }
        for translated in &input.egui_input().events[previous..] {
            match translated {
                Event::ModifiersChanged(modifiers) => self.modifiers = *modifiers,
                Event::PointerMoved(pos) => self.pointer = Some(*pos),
                Event::PointerGone => self.pointer = None,
                Event::WindowFocused(false) => self.modifiers = Modifiers::NONE,
                _ => {}
            }
        }
        if matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::Focused(_)
        ) {
            self.sync(input, id, window);
        }
        response.repaint
    }

    pub(crate) fn sync(&mut self, input: &egui_winit::State, id: ViewportId, window: &Window) {
        let enabled = self
            .region(input, id)
            .is_some_and(|r| r.intercept_shortcuts);
        if let Some((state, queue)) = &mut self.wayland
            && let Err(error) = queue.dispatch_pending(state)
        {
            tracing::warn!(%error, "Wayland shortcut dispatch failed");
        }
        self.set_enabled(window, enabled);
    }

    pub(crate) fn set_enabled(&mut self, window: &Window, enabled: bool) {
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
    surface: WlSurface,
    enabled: bool,
    seats: Vec<Seat>,
}

struct Seat {
    name: u32,
    seat: WlSeat,
    inhibitor: Option<Inhibitor>,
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
                name,
                interface,
                version,
            } if interface == WlSeat::interface().name => {
                state.seats.push(Seat {
                    name,
                    seat: registry.bind(name, version.min(5), qh, ()),
                    inhibitor: None,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.seats.retain(|seat| seat.name != name)
            }
            _ => return,
        }
        state.sync(qh);
    }
}

delegate_noop!(Wayland: ignore Manager);
delegate_noop!(Wayland: ignore WlSeat);
impl Dispatch<Inhibitor, ()> for Wayland {
    fn event(
        _: &mut Self,
        _: &Inhibitor,
        event: inhibitor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        tracing::debug!(?event, "Wayland shortcut inhibitor");
    }
}

#[test]
fn remote_clipboard_shortcuts_preserve_the_physical_key_across_layouts() {
    let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
    let press = |code: KeyCode, text: &str| {
        clipboard_press(
            code.into(),
            &winit::keyboard::Key::Character(text.into()),
            ctrl,
        )
    };
    // US Dvorak produces C from the physical I key, and J from C.
    assert!(matches!(
        press(KeyCode::KeyI, "c"),
        Some(Event::Key {
            key: Key::C,
            physical_key: Some(Key::I),
            pressed: true,
            ..
        })
    ));
    assert!(press(KeyCode::KeyC, "j").is_none());
    // Russian has no logical V; egui-winit recognizes the shortcut by position.
    assert!(matches!(
        press(KeyCode::KeyV, "м"),
        Some(Event::Key {
            key: Key::V,
            physical_key: Some(Key::V),
            pressed: true,
            ..
        })
    ));
}
