//! Apply explicit stream settings, observed input cadence, and significant
//! network bitrate feedback using the 4.51 dual-FPS hysteresis model:
//! `configured_fps` snaps upward to 5fps buckets with rapid +25% upshift and
//! 5-sample / 4000ms downshift hysteresis, while `buffer_fps` tracks observed
//! cadence for VBV sizing.
use super::Rate;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const FPS_BUCKET_STEP: u32 = 5;
const DOWNSHIFT_MIN_SAMPLES: usize = 5;
const DOWNSHIFT_HOLD: Duration = Duration::from_millis(4_000);
const FPS_SAMPLE_INTERVAL: Duration = Duration::from_millis(800);
const BUFFER_FPS_RECONFIG_INTERVAL: Duration = Duration::from_secs(1);

/// The driver decision and the last committed decision are separate. A failed
/// reconfigure must not consume a change (T C48760 / C480B0).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Update {
    pub rate: Rate,
    pub max_fps: u32,
    pub control_changed: bool,
    pub quality_changed: bool,
    clear_downshift: bool,
    sampled_observed: Option<(u32, Instant)>,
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
    max_fps: u32,
    prev_observed_fps: u32,
    last_fps_sample: Option<Instant>,
    downshift_window: VecDeque<u32>,
    downshift_started: Option<Instant>,
    last_buffer_reconfig: Option<Instant>,
    feedback: Option<(u32, u32)>,
    retry: Option<(Instant, u32)>,
}
impl Controller {
    pub fn new(rate: Rate) -> Self {
        let max_fps = rate.fps.max(1);
        let buffer_fps = rate.buffer_fps().min(max_fps);
        let normalized = Rate {
            fps: max_fps,
            observed_fps: buffer_fps,
            ..rate
        };
        Self {
            applied: normalized,
            max_fps,
            prev_observed_fps: buffer_fps,
            last_fps_sample: None,
            downshift_window: VecDeque::with_capacity(DOWNSHIFT_MIN_SAMPLES),
            downshift_started: None,
            last_buffer_reconfig: None,
            feedback: None,
            retry: None,
        }
    }

    pub fn decide(&mut self, rate: Rate) -> Option<Update> {
        self.decide_at(rate, Instant::now())
    }

    pub(crate) fn decide_at(&mut self, rate: Rate, now: Instant) -> Option<Update> {
        let old = self.applied;
        let max_fps = rate.fps.max(1);
        let observed = if rate.observed_fps == 0 {
            max_fps
        } else {
            rate.observed_fps.clamp(1, max_fps)
        };
        let min_fps = 30.min(max_fps);
        let rapid_upshift = self.prev_observed_fps > 0
            && u64::from(observed) * 100 >= u64::from(self.prev_observed_fps) * 125;
        let sample_due = self
            .last_fps_sample
            .is_none_or(|at| now.saturating_duration_since(at) >= FPS_SAMPLE_INTERVAL);

        let desired_fps = if rapid_upshift {
            // 4.51 rapid upshift (+25% observed cadence vs last sample): jump straight to max_fps.
            max_fps
        } else {
            let inflated = (observed.saturating_mul(110)).div_ceil(100);
            let clamped = inflated.clamp(min_fps, max_fps);
            snap_up_bucket(clamped, max_fps)
        };

        let max_fps_changed = self.max_fps != max_fps;
        let mut clear_downshift = false;
        let mut sampled_observed = None;
        let mut push_downshift = None;
        let configured_fps = if max_fps_changed {
            clear_downshift = true;
            sampled_observed = Some((observed, now));
            max_fps
        } else if rapid_upshift || desired_fps >= old.fps {
            clear_downshift = true;
            if rapid_upshift || sample_due {
                sampled_observed = Some((observed, now));
            }
            desired_fps
        } else if sample_due {
            sampled_observed = Some((observed, now));
            let mut preview = self.downshift_window.clone();
            if preview.len() == DOWNSHIFT_MIN_SAMPLES {
                preview.pop_front();
            }
            preview.push_back(desired_fps);
            let started = self.downshift_started.unwrap_or(now);
            if preview.len() >= DOWNSHIFT_MIN_SAMPLES
                && now.saturating_duration_since(started) >= DOWNSHIFT_HOLD
            {
                let settling = preview
                    .iter()
                    .zip(preview.iter().skip(1))
                    .all(|(a, b)| a >= b);
                let chosen = if settling {
                    *preview.back().unwrap_or(&desired_fps)
                } else {
                    *preview.iter().max().unwrap_or(&desired_fps)
                };
                clear_downshift = true;
                chosen.clamp(min_fps, max_fps)
            } else {
                push_downshift = Some((desired_fps, started));
                old.fps.min(max_fps)
            }
        } else {
            old.fps.min(max_fps)
        };

        let effective = Rate {
            fps: configured_fps,
            observed_fps: observed,
            ..rate
        };
        let quality_changed = old.quality != effective.quality;
        let explicit_control_changed = quality_changed
            || old.quality_target != effective.quality_target
            || max_fps_changed;
        let cadence_fps_changed = old.fps != effective.fps;
        let control_changed = explicit_control_changed || cadence_fps_changed;
        if control_changed {
            if self.retry.is_some_and(|(at, _)| now < at) {
                return None;
            }
            return Some(Update {
                rate: effective,
                max_fps,
                control_changed: true,
                quality_changed,
                clear_downshift,
                sampled_observed,
            });
        }

        // No control update needed: commit non-triggering hysteresis observations now.
        if clear_downshift {
            self.downshift_window.clear();
            self.downshift_started = None;
        } else if let Some((sample_fps, started)) = push_downshift {
            if self.downshift_window.len() == DOWNSHIFT_MIN_SAMPLES {
                self.downshift_window.pop_front();
            }
            self.downshift_window.push_back(sample_fps);
            self.downshift_started = Some(started);
        }
        if let Some((obs, at)) = sampled_observed {
            self.prev_observed_fps = obs;
            self.last_fps_sample = Some(at);
        }

        let buffer_fps_changed = old.observed_fps.abs_diff(effective.observed_fps) >= 10
            && self
                .last_buffer_reconfig
                .is_none_or(|at| now.saturating_duration_since(at) >= BUFFER_FPS_RECONFIG_INTERVAL);

        let feedback = (effective.target, effective.peak);
        if !buffer_fps_changed && self.feedback == Some(feedback) {
            self.retry = None;
            return None;
        }
        if !buffer_fps_changed
            && !bitrate_changed(old.target, effective.target)
            && !bitrate_changed(old.peak, effective.peak)
        {
            // Compare future feedback with the last applied rate, so small
            // changes can accumulate without repeatedly configuring the driver.
            self.feedback = Some(feedback);
            self.retry = None;
            return None;
        }
        if self.retry.is_some_and(|(at, _)| now < at) {
            return None;
        }
        Some(Update {
            rate: effective,
            max_fps,
            control_changed: false,
            quality_changed: false,
            clear_downshift: false,
            sampled_observed: None,
        })
    }

    pub fn commit(&mut self, update: Update) {
        self.commit_at(update, Instant::now());
    }

    pub(crate) fn commit_at(&mut self, update: Update, now: Instant) {
        // Failed driver updates leave identical feedback and pending hysteresis
        // transitions eligible for retry.
        if update.clear_downshift {
            self.downshift_window.clear();
            self.downshift_started = None;
        }
        if let Some((obs, at)) = update.sampled_observed {
            self.prev_observed_fps = obs;
            self.last_fps_sample = Some(at);
        }
        self.feedback = Some((update.rate.target, update.rate.peak));
        self.applied = update.rate;
        self.max_fps = update.max_fps.max(1);
        self.last_buffer_reconfig = Some(now);
        self.retry = None;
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

fn snap_up_bucket(fps: u32, max_fps: u32) -> u32 {
    if fps >= max_fps {
        return max_fps;
    }
    fps.div_ceil(FPS_BUCKET_STEP)
        .saturating_mul(FPS_BUCKET_STEP)
        .min(max_fps)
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
