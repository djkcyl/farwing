//! Admission clock for the latest unencoded image, independent of source FPS.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Cadence {
    fps: u32,
    next: Option<Instant>,
}
impl Cadence {
    pub fn reset(&mut self) {
        self.next = None;
    }
    pub fn configure(&mut self, fps: u32) {
        if self.fps != fps {
            self.fps = fps.max(1);
            self.reset();
        }
    }
    /// Acquire the newest image while waiting, but wake in time to deliver a
    /// pending image even if the desktop does not present another one.
    pub fn timeout(&self, now: Instant, pending: bool, idle: Option<Instant>) -> u32 {
        let due = if pending {
            Some(self.next.unwrap_or(now))
        } else {
            idle.map(|at| self.next.map_or(at, |next| next.max(at)))
        };
        due.map_or(50, |due| {
            due.saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(50) as u32
        })
    }
    pub fn take(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|at| now < at) {
            return false;
        }
        let period = Duration::from_secs_f64(1.0 / f64::from(self.fps.max(1)));
        self.next = Some(match self.next {
            Some(at) if at + period > now => at + period,
            _ => now + period,
        });
        true
    }
}
