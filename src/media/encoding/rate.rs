//! Apply explicit stream settings and significant network bitrate feedback.
//! Input cadence never changes the configured FPS or the VBV time budget.
use super::Rate;
use std::time::{Duration, Instant};

/// The driver decision and the last committed decision are separate. A failed
/// reconfigure must not consume a change (T C48760 / C480B0).
#[derive(Clone, Copy)]
pub(crate) struct Update {
    pub rate: Rate,
    pub control_changed: bool,
}
impl Update {
    pub fn reason(self) -> &'static str {
        if self.control_changed {
            "stream_settings"
        } else {
            "network_budget"
        }
    }
}

#[derive(Clone)]
pub(crate) struct Controller {
    applied: Rate,
    feedback: Option<(u32, u32)>,
    retry: Option<(Instant, u32)>,
}
impl Controller {
    pub fn new(rate: Rate) -> Self {
        Self {
            applied: rate,
            feedback: None,
            retry: None,
        }
    }
    pub fn decide(&mut self, rate: Rate) -> Option<Update> {
        let old = self.applied;
        let control_changed = old.fps != rate.fps
            || old.quality != rate.quality
            || old.quality_target != rate.quality_target;
        if control_changed {
            // Apply explicit settings and the latest network allowance together.
            return Some(Update {
                rate,
                control_changed: true,
            });
        }
        let feedback = (rate.target, rate.peak);
        if self.feedback == Some(feedback) {
            self.retry = None;
            return None;
        }
        if !bitrate_changed(old.target, rate.target) && !bitrate_changed(old.peak, rate.peak) {
            // Compare future feedback with the last applied rate, so small
            // changes can accumulate without repeatedly configuring the driver.
            self.feedback = Some(feedback);
            self.retry = None;
            return None;
        }
        if self.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return None;
        }
        Some(Update {
            rate,
            control_changed: false,
        })
    }
    pub fn commit(&mut self, update: Update) {
        // Failed driver updates leave identical feedback eligible for retry.
        self.feedback = Some((update.rate.target, update.rate.peak));
        self.applied = update.rate;
        self.retry = None;
    }
    /// AMF properties can succeed independently. A later withdrawal must be
    /// compared with those actual values, not a stale whole-request snapshot.
    /// AMF applies some rate properties and refuses others; no Linux backend
    /// reports a partial update.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn record_partial(&mut self, applied: Rate) {
        if self.applied != applied {
            self.applied = applied;
            self.feedback = None;
        }
    }
    /// Only temporarily busy drivers may retry. New network samples are
    /// coalesced by decide; they must not restart this session's retry budget.
    /// False asks the backend to fail instead of hammering a stuck driver.
    pub fn retry_later(&mut self) -> bool {
        let attempts = self.retry.map_or(1, |(_, n)| n + 1);
        if attempts > 3 {
            return false;
        }
        self.retry = Some((
            Instant::now() + Duration::from_millis(50 << (attempts - 1)),
            attempts,
        ));
        true
    }
}
fn bitrate_changed(previous: u32, wanted: u32) -> bool {
    if previous == wanted {
        return false;
    }
    let (percent, absolute) = if wanted > previous {
        (10, 10_000_000)
    } else {
        (5, 5_000_000)
    };
    let difference = previous.abs_diff(wanted);
    previous == 0
        || u64::from(difference) * 100 >= u64::from(previous) * percent
        || difference >= absolute
}
