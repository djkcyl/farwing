use super::{
    Capture, MouseTarget, PhysicalPosition, Picture, ViewerInput, Wayland, Window, shared, t,
    viewer_shortcuts,
};
use crate::features::remote_input::BUTTONS;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, protocol::wl_pointer::WlPointer,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::Lifetime,
};
use winit::{
    event::{DeviceEvent, MouseButton, MouseScrollDelta},
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
};
use x11_dl::xlib;

// Winit emits relative motion even without a lock, and ignores the Wayland
// locked/unlocked events. Keep this constraint on our existing surface queue.
pub(super) struct Lock {
    pointer: WlPointer,
    constraint: ZwpLockedPointerV1,
    pub(super) confirmed: Option<bool>,
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.constraint.destroy();
        if self.pointer.version() >= 3 {
            self.pointer.release();
        }
    }
}

delegate_noop!(Wayland: ignore WlPointer);

impl Dispatch<ZwpLockedPointerV1, ()> for Wayland {
    fn event(
        state: &mut Self,
        constraint: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(lock) = state
            .lock
            .as_mut()
            .filter(|lock| lock.constraint == *constraint)
        {
            lock.confirmed = Some(matches!(event, zwp_locked_pointer_v1::Event::Locked));
        }
    }
}

pub(super) struct Grab {
    origin: PhysicalPosition<f64>,
    fraction: [f64; 2],
}

impl Grab {
    fn motion(&mut self, (x, y): (f64, f64)) -> [i32; 2] {
        let mut delta = [0; 2];
        for (axis, value) in [x, y].into_iter().enumerate() {
            self.fraction[axis] += value;
            delta[axis] = self.fraction[axis].trunc() as i32;
            self.fraction[axis] -= f64::from(delta[axis]);
        }
        delta
    }
}

pub(super) fn wheel(delta: MouseScrollDelta, scale: f64) -> Option<[i32; 2]> {
    // Both XInput2 and Wayland reverse horizontal scroll in winit. Keep
    // touchpad distance in logical pixels, independent of the monitor DPI.
    match delta {
        MouseScrollDelta::LineDelta(x, y) => shared::wheel_units(-x, y),
        MouseScrollDelta::PixelDelta(p) => {
            let p = p.to_logical::<f32>(scale);
            shared::wheel_units(-p.x / 120.0, p.y / 120.0)
        }
    }
}

// winit's Confined uses owner_events=True. On Xorg that delivers each raw
// motion twice when the grabbing client also selects XI_RawMotion on root.
// Use the same X connection as winit, with just one raw path while grabbed.
fn x11_grab(window: &Window, enable: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(handle)) = (
        window.display_handle()?.as_raw(),
        window.window_handle()?.as_raw(),
    ) else {
        return Err("missing X11 window".into());
    };
    let display = display.display.ok_or("missing X display")?.as_ptr().cast();
    let x = xlib::Xlib::open()?;
    // Both handles are borrowed from the live window on the event-loop thread.
    unsafe {
        if enable {
            let status = (x.XGrabPointer)(
                display,
                handle.window,
                xlib::False,
                0,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                handle.window,
                0,
                xlib::CurrentTime,
            );
            if status != xlib::GrabSuccess {
                return Err(format!("XGrabPointer returned {status}").into());
            }
        } else {
            (x.XUngrabPointer)(display, xlib::CurrentTime);
            (x.XFlush)(display);
        }
    }
    Ok(())
}

impl Capture {
    pub(super) fn target(&self, viewer: &ViewerInput) -> MouseTarget {
        let Some(picture) = viewer.active().filter(|_| self.armed) else {
            return MouseTarget::Outside;
        };
        let mouse = viewer.control.mouse();
        let relative = mouse.relative_mode();
        if relative != self.locked() {
            return MouseTarget::Outside;
        }
        MouseTarget::resolve(relative, || {
            let p = self.pointer?;
            shared::position(
                picture.rect,
                [p.x as i32, p.y as i32],
                mouse.owner_holds_buttons(viewer.owner),
                || viewer.control.mouse_screen(picture.track),
            )
        })
    }

    pub(super) fn button(&mut self, viewer: &ViewerInput, button: MouseButton, down: bool) -> bool {
        let index = match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
            MouseButton::Other(_) => return self.grab.is_some(),
        };
        let target = self.target(viewer);
        let key = self.keys.routes.key_mut(248 + index as u8);
        let prior = key.dispatch(down);
        if down {
            key.consumed = target.accepted();
        } else {
            key.blocked = false;
        }
        if down && key.consumed || !down && prior.consumed {
            let target = if down { target } else { MouseTarget::Outside };
            target.report(
                viewer.control.mouse(),
                viewer.owner,
                None,
                [(BUTTONS[index], down)],
            );
            return true;
        }
        false
    }

    pub(crate) fn locked(&self) -> bool {
        self.grab.is_some()
            && self.wayland.as_ref().is_none_or(|(state, _)| {
                state
                    .lock
                    .as_ref()
                    .is_some_and(|lock| lock.confirmed == Some(true))
            })
    }

    pub(crate) fn device_event(&mut self, event: DeviceEvent) {
        let Some(viewer) = self.viewer.upgrade() else {
            return;
        };
        let viewer = viewer.lock().unwrap_or_else(|e| e.into_inner());
        let mouse = viewer.control.mouse();
        if !self.armed || viewer.active().is_none() || !mouse.relative_mode() {
            return;
        }
        let wheel = match event {
            DeviceEvent::MouseMotion { delta } => {
                if let Some(grab) = &mut self.grab {
                    MouseTarget::Relative.report(mouse, viewer.owner, Some(grab.motion(delta)), []);
                }
                return;
            }
            // On Wayland buttons and scrolling still arrive as window events.
            _ if self.wayland.is_some() => return,
            DeviceEvent::Button { button, state } if (4..=7).contains(&button) => {
                if !state.is_pressed() {
                    return;
                }
                [[0, 120], [0, -120], [-120, 0], [120, 0]][(button - 4) as usize]
            }
            DeviceEvent::Button { button, state } => {
                let button = match button {
                    1 => MouseButton::Left,
                    2 => MouseButton::Middle,
                    3 => MouseButton::Right,
                    8 => MouseButton::Back,
                    9 => MouseButton::Forward,
                    _ => return,
                };
                self.button(&viewer, button, state.is_pressed());
                return;
            }
            DeviceEvent::MouseWheel {
                delta: MouseScrollDelta::LineDelta(x, y),
            } => {
                let Some(units) = shared::wheel_units(x, -y) else {
                    return;
                };
                units
            }
            _ => return,
        };
        MouseTarget::Relative.wheel(mouse, viewer.owner, wheel);
    }

    pub(super) fn sync_pointer(
        &mut self,
        window: &Window,
        viewer: &mut ViewerInput,
        picture: Option<Picture>,
    ) {
        let Some(picture) = picture.filter(|_| self.armed) else {
            self.unlock(window, viewer, None);
            return;
        };
        if !viewer.control.mouse().relative_mode() {
            let restore = viewer
                .control
                .take_mouse_restore_point(picture.track)
                .map(|point| {
                    let [x, y] = shared::restore_position(picture.rect, point);
                    PhysicalPosition::new(x, y)
                });
            self.unlock(window, viewer, restore);
            return;
        }
        let Some(origin) = self.pointer else { return };
        if !self.locked() && !self.over_picture(picture) {
            self.unlock(window, viewer, None);
            return;
        }
        if let Some((state, _)) = &self.wayland
            && state.lock.as_ref().is_some_and(|lock| {
                lock.confirmed == Some(false) || state.relative_pointer.is_none()
            })
        {
            self.unlock(window, viewer, None);
            viewer.fail((t().viewer.game_mouse_capture_failed)(
                "zwp_locked_pointer_v1.unlocked",
            ));
            return;
        }
        // With shortcut interception enabled even the WM's focus switch may
        // be unavailable. Never trap the pointer with no local way out.
        if !viewer_shortcuts::release_bound() {
            self.unlock(window, viewer, None);
            let reason = (t().viewer.release_shortcut)(t().controls.shortcut_unbound);
            viewer.fail((t().viewer.game_mouse_capture_failed)(&reason));
            return;
        }
        if self.grab.is_none() {
            let result = self.lock(window, origin);
            if let Err(error) = result {
                viewer.fail((t().viewer.game_mouse_capture_failed)(&error.to_string()));
                return;
            }
        }
        if self.locked() && !viewer.locked {
            window.set_cursor_visible(false);
            viewer.locked = true;
        }
    }

    fn lock(
        &mut self,
        window: &Window,
        origin: PhysicalPosition<f64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(_) => x11_grab(window, true)?,
            RawWindowHandle::Wayland(_) => {
                if self.wayland.is_none() {
                    self.update(window)?;
                }
                let (state, queue) = self.wayland.as_mut().unwrap();
                if state.relative_pointer.is_none() {
                    return Err("zwp_relative_pointer_manager_v1".into());
                }
                if !state.seats.iter().any(|s| s.has_pointer) {
                    // The first registry round trip only registered the seats.
                    queue.roundtrip(state)?;
                }
                let seat = state
                    .seats
                    .iter()
                    .find(|s| s.has_pointer)
                    .ok_or("wl_seat.pointer")?;
                let constraints = state
                    .constraints
                    .as_ref()
                    .ok_or("zwp_pointer_constraints_v1")?;
                let pointer = seat.seat.get_pointer(&queue.handle(), ());
                let constraint = constraints.lock_pointer(
                    &state.surface,
                    &pointer,
                    None,
                    Lifetime::Oneshot,
                    &queue.handle(),
                    (),
                );
                state.lock = Some(Lock {
                    pointer,
                    constraint,
                    confirmed: None,
                });
                if let Err(error) = queue.flush() {
                    state.lock.take();
                    return Err(error.into());
                }
            }
            _ => return Err("unsupported window backend".into()),
        };
        self.grab = Some(Grab {
            origin,
            fraction: [0.0; 2],
        });
        Ok(())
    }

    pub(super) fn unlock(
        &mut self,
        window: &Window,
        viewer: &mut ViewerInput,
        restore: Option<PhysicalPosition<f64>>,
    ) {
        viewer.locked = false;
        if let Err(error) = self.release_grab(window, restore) {
            viewer.fail(error);
        }
    }

    pub(super) fn release_grab(
        &mut self,
        window: &Window,
        restore: Option<PhysicalPosition<f64>>,
    ) -> Result<(), String> {
        let Some(grab) = self.grab.take() else {
            return Ok(());
        };
        let position = restore.unwrap_or(grab.origin);
        let restore =
            self.focused && !self.occluded && self.pointer.is_some() && window.has_focus();
        window.set_cursor_visible(true);
        if let Some((state, queue)) = &mut self.wayland {
            if let Some(lock) = state.lock.take()
                && restore
                && lock.confirmed == Some(true)
            {
                let p = position.to_logical::<f64>(window.scale_factor());
                lock.constraint.set_cursor_position_hint(p.x, p.y);
                state.surface.commit();
            }
            queue
                .flush()
                .map_err(|error| (t().viewer.mouse_release_failed)(&error.to_string()))?;
        } else {
            x11_grab(window, false)
                .map_err(|error| (t().viewer.mouse_release_failed)(&error.to_string()))?;
            if restore {
                window
                    .set_cursor_position(position)
                    .map_err(|error| (t().viewer.mouse_restore_failed)(&error.to_string()))?;
            }
        }
        Ok(())
    }
}

#[test]
fn raw_fractional_motion_and_horizontal_wheel_keep_native_units() {
    let mut grab = Grab {
        origin: PhysicalPosition::default(),
        fraction: [0.0; 2],
    };
    assert_eq!(grab.motion((0.5, -0.25)), [0, 0]);
    assert_eq!(grab.motion((0.0, -1.75)), [0, -2]);
    assert_eq!(grab.motion((0.5, 0.0)), [1, 0]);
    assert_eq!(
        wheel(MouseScrollDelta::LineDelta(-1.0, 0.5), 2.0),
        Some([120, 60])
    );
    assert_eq!(
        wheel(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(8.0, -6.0)),
            2.0
        ),
        Some([-4, -3])
    );
}
