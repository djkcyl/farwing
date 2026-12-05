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
