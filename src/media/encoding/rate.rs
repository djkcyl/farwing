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
        let explicit_control_changed =
            quality_changed || old.quality_target != effective.quality_target || max_fps_changed;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoding::QualityTarget;

    fn sample_rate(fps: u32, observed_fps: u32, target: u32, quality: i32) -> Rate {
        Rate {
            target,
            peak: target,
            fps,
            observed_fps,
            quality,
            quality_target: QualityTarget {
                bitrate: target,
                fps,
            },
        }
    }

    #[test]
    fn downshift_waits_for_five_samples_and_four_seconds() {
        let start = Instant::now();
        let initial = sample_rate(120, 120, 20_000_000, 4);
        let mut ctrl = Controller::new(initial);

        // First 4 samples over 3.2s should hold configured_fps at 120.
        for i in 1..=4 {
            let at = start + Duration::from_millis(i * 800);
            let r = sample_rate(120, 50, 20_000_000, 4);
            let upd = ctrl.decide_at(r, at);
            if let Some(u) = upd {
                assert_eq!(u.rate.fps, 120);
                ctrl.commit_at(u, at);
            }
        }
        // 5th sample after >= 4000ms downshifts to ceil(50*1.10)=55.
        let at = start + Duration::from_millis(5_000);
        let r = sample_rate(120, 50, 20_000_000, 4);
        let upd = ctrl.decide_at(r, at).expect("downshift should trigger");
        assert_eq!(upd.rate.fps, 55);
        assert_eq!(upd.rate.observed_fps, 50);
    }

    #[test]
    fn per_frame_120hz_calls_preserve_rapid_upshift_and_4s_downshift_window() {
        let start = Instant::now();
        let mut ctrl = Controller::new(sample_rate(120, 120, 20_000_000, 4));

        // Simulate 120Hz frame calls at 50fps observed for 3.5s: must NOT downshift yet.
        let mut downshifted = false;
        for step in 0..420u64 {
            let at = start + Duration::from_millis(step * 8 + 8);
            if let Some(u) = ctrl.decide_at(sample_rate(120, 50, 20_000_000, 4), at) {
                if u.rate.fps < 120 {
                    downshifted = true;
                }
                ctrl.commit_at(u, at);
            }
        }
        assert!(
            !downshifted,
            "should not downshift before 4s under 120Hz calls"
        );

        // Continue past 4.8s -> must downshift to 55fps.
        let mut final_fps = 120;
        for step in 420..620u64 {
            let at = start + Duration::from_millis(step * 8 + 8);
            if let Some(u) = ctrl.decide_at(sample_rate(120, 50, 20_000_000, 4), at) {
                final_fps = u.rate.fps;
                ctrl.commit_at(u, at);
            }
        }
        assert_eq!(final_fps, 55);

        // Now gradually climb observed FPS frame-by-frame (50 -> 63 over 120ms):
        // because prev_observed_fps stays anchored at the 800ms sample (50), hitting 63 (+26%)
        // triggers immediate rapid upshift to max_fps (120)!
        let climb_start = start + Duration::from_millis(5_000);
        let mut jumped = false;
        for i in 1..=15u64 {
            let at = climb_start + Duration::from_millis(i * 8);
            let obs = 50 + i as u32;
            if let Some(u) = ctrl.decide_at(sample_rate(120, obs, 20_000_000, 4), at) {
                if u.rate.fps == 120 {
                    jumped = true;
                    ctrl.commit_at(u, at);
                    break;
                }
                ctrl.commit_at(u, at);
            }
        }
        assert!(
            jumped,
            "frame-by-frame climb from 50->63 should trigger +25% rapid upshift"
        );
    }

    #[test]
    fn rapid_upshift_jumps_to_max_fps_immediately() {
        let start = Instant::now();
        let initial = sample_rate(120, 40, 20_000_000, 4);
        let mut ctrl = Controller::new(initial);
        ctrl.applied.fps = 45;
        ctrl.prev_observed_fps = 40;

        // 40 -> 52 is +30% (>= 25%): immediately jumps to max_fps (120).
        let at = start + Duration::from_millis(100);
        let upd = ctrl
            .decide_at(sample_rate(120, 52, 20_000_000, 4), at)
            .expect("rapid upshift should trigger immediately");
        assert_eq!(upd.rate.fps, 120);
    }

    #[test]
    fn vbv_formula_switches_from_5_frames_to_1_frame_at_120mbps() {
        assert_eq!(Rate::vbv_bits(60_000_000, 60), 5_000_000);
        assert_eq!(Rate::vbv_bits(60_000_000, 30), 10_000_000);
        assert_eq!(Rate::vbv_bits(120_000_000, 60), 2_000_000);
    }

    #[test]
    fn five_fps_bucket_shift_and_uncommitted_busy_retry_are_preserved() {
        let start = Instant::now();
        let mut ctrl = Controller::new(sample_rate(60, 60, 20_000_000, 4));
        // 5 samples at 50fps observed -> desired = ceil(50*1.10) = 55fps (1-bucket 5fps shift!).
        for i in 1..=4 {
            let at = start + Duration::from_millis(i * 800);
            if let Some(u) = ctrl.decide_at(sample_rate(60, 50, 20_000_000, 4), at) {
                assert_eq!(u.rate.fps, 60);
                ctrl.commit_at(u, at);
            }
        }
        let at5 = start + Duration::from_millis(5_000);
        let upd = ctrl
            .decide_at(sample_rate(60, 50, 20_000_000, 4), at5)
            .expect("5fps bucket downshift (60 -> 55) must trigger");
        assert_eq!(upd.rate.fps, 55);
        assert!(upd.control_changed);

        // Simulate driver BUSY (do NOT commit!): next call must still yield 55fps without restarting 4s hold!
        let upd_retry = ctrl
            .decide_at(
                sample_rate(60, 50, 20_000_000, 4),
                at5 + Duration::from_millis(50),
            )
            .expect("uncommitted downshift must remain eligible after busy retry");
        assert_eq!(upd_retry.rate.fps, 55);
        ctrl.commit_at(upd_retry, at5 + Duration::from_millis(50));

        // Simulate rapid upshift (+26%: 50 -> 63 capped at 60) rejected by BUSY (uncommitted):
        // next call must still see prev_observed_fps=50 and trigger rapid upshift.
        let mut ctrl2 = Controller::new(sample_rate(120, 40, 20_000_000, 4));
        ctrl2.applied.fps = 45;
        ctrl2.prev_observed_fps = 40;
        let t_up = start + Duration::from_millis(200);
        let up1 = ctrl2
            .decide_at(sample_rate(120, 52, 20_000_000, 4), t_up)
            .expect("rapid upshift");
        assert_eq!(up1.rate.fps, 120);
        // Uncommitted: retry 50ms later still jumps to 120!
        let up2 = ctrl2
            .decide_at(
                sample_rate(120, 52, 20_000_000, 4),
                t_up + Duration::from_millis(50),
            )
            .expect("uncommitted rapid upshift must survive busy retry");
        assert_eq!(up2.rate.fps, 120);

        // Busy backoff (retry_later) must suppress immediate control_changed retries
        // until the backoff deadline elapses.
        let now = Instant::now();
        let mut ctrl3 = Controller::new(sample_rate(120, 40, 20_000_000, 4));
        ctrl3.applied.fps = 45;
        ctrl3.prev_observed_fps = 40;
        assert!(
            ctrl3
                .decide_at(sample_rate(120, 52, 20_000_000, 4), now)
                .is_some()
        );
        assert!(ctrl3.retry_later());
        assert!(
            ctrl3
                .decide_at(
                    sample_rate(120, 52, 20_000_000, 4),
                    now + Duration::from_millis(10)
                )
                .is_none(),
            "control_changed must respect retry_later backoff"
        );
        assert!(
            ctrl3
                .decide_at(
                    sample_rate(120, 52, 20_000_000, 4),
                    now + Duration::from_millis(80)
                )
                .is_some(),
            "control_changed must resume once backoff expires"
        );
    }
}
