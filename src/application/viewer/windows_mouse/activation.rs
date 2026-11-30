//! Local-pointer opt-in for relative mouse capture.

#[derive(Default)]
pub(super) struct Activation {
    last_point: Option<(i32, i32)>,
    entered: bool,
}

impl Activation {
    pub(super) fn reset(&mut self, point: Option<(i32, i32)>) {
        *self = Self {
            last_point: point,
            entered: false,
        };
    }

    pub(super) fn update(
        &mut self,
        point: Option<(i32, i32)>,
        over_video: bool,
        local_motion: bool,
    ) -> bool {
        let moved = self
            .last_point
            .zip(point)
            .is_some_and(|(last, now)| last != now);
        self.entered = over_video && point.is_some() && (self.entered || local_motion && moved);
        // Passive refreshes can see the new position before CursorMoved is
        // delivered. Preserve the baseline until the window sees local motion.
        if local_motion || !over_video || self.last_point.is_none() {
            self.last_point = point;
        }
        self.entered
    }
}

#[cfg(test)]
mod tests {
    use super::Activation;

    #[test]
    fn connecting_with_pointer_outside_never_arms_capture() {
        let mut activation = Activation::default();
        activation.reset(Some((-200, 430)));
        assert!(!activation.update(Some((-200, 430)), false, false));
        assert!(!activation.update(Some((-120, 430)), false, true));
    }

    #[test]
    fn window_appearing_under_stationary_pointer_does_not_arm_capture() {
        let mut activation = Activation::default();
        activation.reset(Some((720, 420)));
        assert!(!activation.update(Some((720, 420)), true, false));
        // A geometry change can deliver CursorMoved at the same screen point.
        assert!(!activation.update(Some((720, 420)), true, true));
        assert!(activation.update(Some((721, 420)), true, true));
    }

    #[test]
    fn a_local_move_into_video_arms_capture_but_leaving_releases_it() {
        let mut activation = Activation::default();
        activation.reset(Some((120, 80)));
        assert!(activation.update(Some((240, 140)), true, true));
        assert!(activation.update(Some((240, 140)), true, false));
        assert!(!activation.update(Some((240, 80)), false, true));
        assert!(!activation.update(Some((240, 80)), true, false));
    }

    #[test]
    fn switching_tab_requires_new_local_pointer_intent() {
        let mut activation = Activation::default();
        activation.reset(Some((100, 80)));
        assert!(activation.update(Some((100, 120)), true, true));
        activation.reset(Some((100, 120)));
        assert!(!activation.update(Some((100, 120)), true, true));
        assert!(activation.update(Some((101, 120)), true, true));
    }
}
