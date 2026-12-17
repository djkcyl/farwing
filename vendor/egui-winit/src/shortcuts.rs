use crate::{Rect, State, ViewportId, Window};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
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
use x11_dl::xlib;

/// The viewer owns keyboard and clipboard input only inside this rectangle.
#[derive(Clone, Copy)]
pub struct RemoteInputRegion {
    pub rect: Rect,
    pub intercept_shortcuts: bool,
}

type Region = Mutex<Option<RemoteInputRegion>>;

fn region_id(viewport: ViewportId) -> egui::Id {
    egui::Id::new(("remote-input-region", viewport))
}

pub fn remote_input_region(ctx: &egui::Context, viewport: ViewportId) -> Arc<Region> {
    let region = Arc::new(Mutex::new(None));
    ctx.data_mut(|data| data.insert_temp(region_id(viewport), Arc::downgrade(&region)));
    region
}

impl State {
    pub(super) fn remote_input(&self) -> Option<RemoteInputRegion> {
        if !self.egui_input.focused {
            return None;
        }
        let pos = self.pointer_pos_in_points?;
        let region = self
            .egui_ctx
            .data(|data| data.get_temp::<Weak<Region>>(region_id(self.viewport_id)))?
            .upgrade()?;
        region.lock().unwrap().filter(|r| r.rect.contains(pos))
    }

    pub(super) fn update_shortcut_capture(&mut self, window: &Window) {
        let enabled = self.remote_input().is_some_and(|r| r.intercept_shortcuts);
        let capture = &mut self.shortcut_capture;
        if let Some((state, queue)) = &mut capture.wayland {
            if let Err(err) = queue.dispatch_pending(state) {
                log::warn!("Wayland shortcut dispatch failed: {err}");
            }
        }
        if capture.requested == enabled {
            return;
        }
        capture.requested = enabled;
        if let Err(err) = capture.update(window) {
            log::warn!("Cannot change local shortcut capture: {err}");
        }
    }
}

#[derive(Default)]
pub(super) struct Capture {
    requested: bool,
    x11_grabbed: bool,
    wayland: Option<(Wayland, EventQueue<Wayland>)>,
}

impl Capture {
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
                #[expect(unsafe_code)]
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
                    #[expect(unsafe_code)]
                    let backend =
                        unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
                    let conn = Connection::from_backend(backend);
                    let mut queue = conn.new_event_queue();
                    conn.display().get_registry(&queue.handle(), ());
                    // The surface is borrowed from this viewport's live Wayland window.
                    #[expect(unsafe_code)]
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
        log::debug!("Wayland shortcut inhibitor: {event:?}");
    }
}
