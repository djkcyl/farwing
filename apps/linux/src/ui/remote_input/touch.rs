use super::{PixelRect, ViewerInput, shared};
use crate::protocol::{
    peer::feature,
    pointer::{Contact, TouchPhase},
};
use winit::event::{Touch, TouchPhase as Phase};

// The host accepts up to ten contacts per frame (touch-pen-brief §5.2).
const MAX_CONTACTS: usize = 10;

#[derive(Default)]
pub(super) struct Touches {
    ids: shared::TouchIds,
    active: Vec<Touch>,
    overlays: Vec<egui::Rect>,
}

impl ViewerInput {
    pub(super) fn touch(&mut self, touch: Touch) -> bool {
        let Some(picture) = self.active() else {
            return false;
        };
        let mouse = self.control.mouse();
        if mouse.relative_mode() || !self.control.peer_supports(feature::TOUCH) {
            return false;
        }
        let Some(screen) = self.control.mouse_screen(picture.track) else {
            return false;
        };
        let Some((screen, contacts)) = self.touches.frame(touch, picture.rect, screen) else {
            return false;
        };
        mouse.touch(self.owner, screen, contacts);
        true
    }
}

impl Touches {
    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    // A touch can start on a floating toolbar without ever moving the mouse.
    // Snapshot hit regions while egui is still on this window's viewport.
    pub(super) fn update_overlays(&mut self, ctx: &egui::Context, scale: f32) {
        self.overlays.clear();
        let layers = ctx.memory(|m| m.areas().visible_layer_ids());
        for layer in layers {
            if layer.order != egui::Order::Background
                && let Some(area) = egui::AreaState::load(ctx, layer.id)
                && area.interactable
            {
                let rect = ctx.layer_transform_to_global(layer).unwrap_or_default() * area.rect();
                self.overlays
                    .push(egui::emath::TSTransform::from_scaling(scale) * rect);
            }
        }
    }

    // winit reports one finger at a time. Omitting a stationary finger from
    // a TOUCH frame would lift it on the host during a pinch.
    fn frame(
        &mut self,
        touch: Touch,
        rect: PixelRect,
        screen: (i32, u32, u32),
    ) -> Option<(i32, Vec<Contact>)> {
        let point = |t: &Touch| [t.location.x.floor() as i32, t.location.y.floor() as i32];
        if touch.phase == Phase::Started {
            let pos = egui::pos2(touch.location.x as f32, touch.location.y as f32);
            if self.active.len() >= MAX_CONTACTS
                || !shared::in_picture(rect, point(&touch))
                || self.overlays.iter().any(|overlay| overlay.contains(pos))
            {
                return None;
            }
            self.active.push(touch);
        } else {
            *self.active.iter_mut().find(|t| t.id == touch.id)? = touch;
        }
        let points = self.active.iter().map(|t| shared::TouchPoint {
            id: t.id,
            phase: match t.phase {
                Phase::Started => TouchPhase::Down,
                Phase::Moved => TouchPhase::Move,
                Phase::Ended => TouchPhase::Up,
                Phase::Cancelled => TouchPhase::Cancel,
            },
            point: point(t),
            pressure: t.force.map_or(0.0, |force| force.normalized() as f32),
            orientation: 0,
        });
        let frame = self.ids.frame(points, |p, captured| {
            shared::position(rect, p, captured, || Some(screen))
        });
        self.active.retain_mut(|t| {
            if matches!(t.phase, Phase::Ended | Phase::Cancelled) {
                return false;
            }
            t.phase = Phase::Moved;
            true
        });
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::remote_input::{InputWork, MouseMode, RemoteInput};
    use crate::protocol::pointer;
    use Phase::*;
    use winit::event::DeviceId;

    const RECT: PixelRect = PixelRect {
        left: 10,
        top: 20,
        right: 110,
        bottom: 220,
    };
    const SCREEN: (i32, u32, u32) = (7, 100, 200);

    fn finger(id: u64, phase: Phase, x: f64) -> Touch {
        Touch {
            device_id: DeviceId::dummy(),
            phase,
            location: (x, 120.0).into(),
            force: None,
            id,
        }
    }

    #[tokio::test]
    async fn pinch_keeps_stationary_fingers_until_release_and_cancel() {
        let input = RemoteInput::default();
        input.set_ready(true);
        input.enable(MouseMode::Smart, false).unwrap();
        input.confirm_neutral(input.activation_generation());
        let mut touches = Touches::default();
        for (event, expected) in [
            (finger(80, Started, 60.0), vec![(1, TouchPhase::Down, 0.5)]),
            (
                finger(21, Started, 35.0),
                vec![(1, TouchPhase::Move, 0.5), (2, TouchPhase::Down, 0.25)],
            ),
            (
                finger(80, Moved, 130.0),
                vec![(1, TouchPhase::Move, 0.99), (2, TouchPhase::Move, 0.25)],
            ),
            (
                finger(21, Ended, 5.0),
                vec![(1, TouchPhase::Move, 0.99), (2, TouchPhase::Up, 0.0)],
            ),
            (
                finger(80, Cancelled, 60.0),
                vec![(1, TouchPhase::Cancel, 0.5)],
            ),
        ] {
            let (screen, contacts) = touches.frame(event, RECT, SCREEN).unwrap();
            input.touch(5, screen, contacts);
            let InputWork::Event(work) =
                tokio::time::timeout(std::time::Duration::from_secs(1), input.next())
                    .await
                    .unwrap()
            else {
                panic!("unexpected recovery")
            };
            let Some(pointer::Message::Touch(frame)) =
                pointer::decode(&work.event.encode()).unwrap()
            else {
                panic!("expected TOUCH")
            };
            assert_eq!(frame.screen_id, Some(7));
            assert_eq!(
                frame
                    .contacts
                    .iter()
                    .map(|c| (c.id, c.phase(), c.x))
                    .collect::<Vec<_>>(),
                expected
            );
            input.complete(&work, Ok(()));
        }
        assert!(touches.is_empty());
    }

    #[test]
    fn outside_and_excess_contacts_never_join_mid_gesture() {
        let mut touches = Touches::default();
        touches.overlays.push(egui::Rect::from_min_max(
            egui::pos2(20.0, 100.0),
            egui::pos2(40.0, 140.0),
        ));
        let mut send = |id, phase, x| touches.frame(finger(id, phase, x), RECT, SCREEN);
        assert!(send(50, Started, 32.0).is_none());
        assert!(send(50, Moved, 60.0).is_none());
        assert!(send(55, Started, 9.9).is_none());
        assert!(send(55, Moved, 35.0).is_none());
        for id in 0..10 {
            assert!(send(id, Started, 60.0).is_some());
        }
        assert!(send(10, Started, 60.0).is_none());
        assert_eq!(send(4, Ended, 60.0).unwrap().1.len(), 10);
        assert!(send(10, Moved, 60.0).is_none());
        assert_eq!(send(11, Started, 60.0).unwrap().1.len(), 10);
    }
}
