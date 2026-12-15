//! Shared streaming budgets for actual output geometry and negotiated format.
//! Quality is a bandwidth ceiling, not a promise of constant traffic or fidelity.
use super::format::{Codec, Format};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bounds {
    /// Preferred allocation, reduced when the link cannot satisfy all streams.
    pub reservation: u32,
    pub maximum: u32,
    pub initial: u32,
    pub probe: u32,
}
impl Bounds {
    fn video(maximum: u32) -> Self {
        Self {
            reservation: NETWORK_FLOOR.min(maximum),
            maximum,
            // Official 4.51: `PcFactoryDefaultBitrates/min:300,start:8100,max:8100/`
            // and `GoogCcNetworkController` `adapt_start_ratio = 0.25`.
            initial: (maximum / 4)
                .clamp(NETWORK_FLOOR, STARTUP_CEILING)
                .min(maximum),
            probe: 0,
        }
    }
    pub fn network_maximum(self) -> u32 {
        self.maximum.max(self.probe)
    }
}

pub(crate) const NETWORK_FLOOR: u32 = 300_000;
/// Official 4.51 `WebRTC-PcFactoryDefaultBitrates/min:300,start:8100,max:8100/`.
pub(crate) const STARTUP_CEILING: u32 = 8_100_000;
pub(crate) const MIN_ENCODER_RATE: u32 = 30_000;

/// Official 4.51 `VideoTierPolicy` discrete FPS ladder (`0x1812193a8`).
const FPS_LADDER: [u32; 8] = [30, 45, 60, 75, 90, 105, 120, 135];

// A quality decision threshold, never a network allocation guarantee.
fn downgrade_threshold(maximum: u32) -> u32 {
    (maximum / 5 * 2).clamp(200_000, 15_000_000)
}

fn tier_max_bps(ceiling: u32) -> u32 {
    (f64::from(ceiling) * 0.95).round() as u32
}

pub(crate) fn fps_ladder(max_fps: u32) -> Vec<u32> {
    let max_fps = max_fps.max(1);
    let mut ladder: Vec<u32> = FPS_LADDER
        .iter()
        .copied()
        .filter(|&fps| fps < max_fps)
        .collect();
    ladder.push(max_fps);
    ladder
}

pub(crate) use crate::media::geometry::dimensions;

// 60 FPS ceilings in Mbps at 720p, 1080p, 1440p and 4K. Each codec has
// independent quality anchors; compression savings are content-dependent.
// 10-bit preserves gradients without a blanket raw-bit-depth surcharge.
fn standard(format: Format, quality: i32, source: (u32, u32), fps: u32) -> Bounds {
    let rates = match (format.codec, quality) {
        (Codec::H264, 1) => [1.5, 1.5, 1.5, 1.5],
        (Codec::H264, 3) => [8.0, 14.0, 24.0, 24.0],
        (Codec::H264, 4) => [12.0, 20.0, 36.0, 60.0],
        (Codec::H264, _) => [5.5, 8.0, 8.0, 8.0],
        (Codec::H265, 1) => [1.3, 1.3, 1.3, 1.3],
        (Codec::H265, 3) => [7.0, 12.0, 22.0, 22.0],
        (Codec::H265, 4) => [10.0, 17.0, 32.0, 48.0],
        (Codec::H265, _) => [4.5, 7.0, 7.0, 7.0],
        (Codec::Av1, 1) => [1.2, 1.2, 1.2, 1.2],
        (Codec::Av1, 3) => [6.0, 11.0, 18.0, 18.0],
        (Codec::Av1, 4) => [8.0, 15.0, 28.0, 42.0],
        (Codec::Av1, _) => [4.0, 6.0, 6.0, 6.0],
    };
    let size = crate::media::geometry::output_size(source.0, source.1, quality);
    let pixels = u64::from(size.0) * u64::from(size.1);
    let anchors = [1280u64 * 720, 1920 * 1080, 2560 * 1440, 3840 * 2160];
    let base = if pixels <= anchors[0] {
        rates[0] * (pixels as f64 / anchors[0] as f64).max(0.25)
    } else {
        (1..anchors.len())
            .find(|&i| pixels <= anchors[i])
            .map_or(rates[3], |i| {
                let fraction =
                    (pixels - anchors[i - 1]) as f64 / (anchors[i] - anchors[i - 1]) as f64;
                rates[i - 1] + (rates[i] - rates[i - 1]) * fraction
            })
    };
    // Like Moonlight's default-rate curve, high FPS grows sublinearly: adjacent
    // frames share more information. No 30/60/90/120 tier discontinuities.
    let ratio = f64::from(fps.clamp(1, 144)) / 60.0;
    let color = if format.chroma == 3 { 2.0 } else { 1.0 };
    let rate = (base * 1_000_000.0 * color * if fps <= 60 { ratio } else { ratio.sqrt() })
        .round()
        .clamp(500_000.0, 500_000_000.0) as u32;
    Bounds::video(rate)
}

pub(crate) fn fixed(
    format: Format,
    quality: i32,
    custom: u32,
    size: (u32, u32),
    fps: u32,
) -> Bounds {
    if quality != 6 {
        return standard(format, quality, size, fps);
    }
    Bounds::video(custom.clamp(1_000_000, 500_000_000))
}

pub(crate) fn automatic(
    format: Format,
    quality: i32,
    source: (u32, u32),
    fps: u32,
    initial: bool,
) -> Bounds {
    let mut result = standard(format, quality, source, fps);
    result.probe = if quality >= 4 {
        result.maximum
    } else {
        let next = standard(format, quality + 1, source, fps);
        if initial {
            next.maximum
        } else {
            (((f64::from(downgrade_threshold(next.maximum)) + f64::from(next.maximum)) * 0.8)
                as u32)
                .min(next.maximum)
        }
    };
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TierReason {
    Downgrade,
    StartupRamp,
    QualityUpgrade,
    FpsUpgrade,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tier {
    pub quality: i32,
    pub fps: u32,
    pub min_bps: u32,
    pub max_bps: u32,
    pub ceiling_bps: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct NetworkSample {
    pub probe: u32,
    pub lower: u32,
    pub loss: f64,
    pub generation: u64,
    pub congested: bool,
}

#[derive(Clone, Copy)]
struct WindowSample {
    bps: u32,
    loss: f64,
    congested: bool,
}

#[derive(Default)]
struct BitrateRamp {
    downscaled_since_last_upscale: bool,
    last_applied: u32,
    active: bool,
    started: Option<Instant>,
    start_bps: u32,
    target_bps: u32,
    last_step_sec: u64,
}

impl BitrateRamp {
    fn reset(&mut self) {
        self.active = false;
        self.started = None;
        self.start_bps = 0;
        self.target_bps = 0;
        self.last_step_sec = 0;
    }

    fn note_downscale(&mut self) {
        self.downscaled_since_last_upscale = true;
        self.reset();
    }

    fn note_upscale(&mut self) {
        self.downscaled_since_last_upscale = false;
        self.reset();
    }

    /// 4.51 `video_tier_bitrate_ramp` (`0x18051E87A`):
    /// After a downscale, smooth upward bitrate jumps (> +3%) using `1 - exp(-t)`
    /// per whole second until within 1% of target, preventing secondary congestion.
    fn apply(&mut self, now: Instant, target_bps: u32) -> u32 {
        if target_bps == 0 {
            self.reset();
            self.last_applied = 0;
            return 0;
        }
        if self.last_applied == 0 || !self.downscaled_since_last_upscale {
            self.reset();
            self.last_applied = target_bps;
            return target_bps;
        }
        if target_bps <= self.last_applied {
            self.reset();
            self.last_applied = target_bps;
            return target_bps;
        }
        if !self.active {
            if f64::from(target_bps) > f64::from(self.last_applied) * 1.03 {
                self.active = true;
                self.started = Some(now);
                self.start_bps = self.last_applied;
                self.target_bps = target_bps;
                self.last_step_sec = 0;
                return self.last_applied;
            }
            self.last_applied = target_bps;
            return target_bps;
        }

        self.target_bps = target_bps;
        let gap = f64::from(self.target_bps.saturating_sub(self.last_applied));
        if self.target_bps <= self.last_applied || gap <= f64::from(self.target_bps) * 0.01 {
            self.reset();
            self.last_applied = target_bps;
            return target_bps;
        }
        let elapsed_sec = self
            .started
            .map_or(0, |at| now.saturating_duration_since(at).as_secs());
        if elapsed_sec <= self.last_step_sec {
            return self.last_applied;
        }
        self.last_step_sec = elapsed_sec;
        let progress = 1.0 - (-(elapsed_sec as f64)).exp();
        let next = (f64::from(self.start_bps)
            + f64::from(self.target_bps.saturating_sub(self.start_bps)) * progress)
            .round() as u32;
        if f64::from(self.target_bps.saturating_sub(next)) <= f64::from(self.target_bps) * 0.01 {
            self.reset();
            self.last_applied = target_bps;
            return target_bps;
        }
        self.last_applied = next.clamp(self.start_bps, self.target_bps);
        self.last_applied
    }
}

/// Official 4.51 `VideoTierPolicy` (`video_tier_policy.cc`):
/// - Applies FPS tiers to both Auto (`quality == 5`) and Fixed (`quality in 1..=4`) modes;
///   custom bitrate (`quality == 6`) remains single-tier.
/// - 5-sample downgrade, 5-sample startup ramp (`> 1.5 * min_bps`, loss <= 0.5%/2%),
///   15-sample steady quality upgrade (loss <= 0.5%/2%), and 5-sample same-level FPS
///   upgrade (loss <= 1%/3%).
/// - Exponential `1 - exp(-t)` post-downscale bitrate ramp.
pub(crate) struct TierPolicy {
    automatic: bool,
    requested_quality: i32,
    current_quality: i32,
    current_fps: u32,
    maximum_quality: i32,
    maximum_fps: u32,
    downgrade_streak: u32,
    steady_window: VecDeque<WindowSample>,
    fps_window: VecDeque<WindowSample>,
    startup_window: VecDeque<WindowSample>,
    at: Option<Instant>,
    policy_key: Option<(Format, (u32, u32), u32, i32, u64)>,
    ramp: BitrateRamp,
}

impl TierPolicy {
    pub fn new(requested_quality: i32, startup: i32, maximum_quality: i32, max_fps: u32) -> Self {
        let automatic = requested_quality == 5;
        let maximum_quality = maximum_quality.clamp(1, 4);
        let max_fps = max_fps.max(1);
        let current_quality = if automatic {
            startup.clamp(1, maximum_quality)
        } else if requested_quality == 6 {
            6
        } else {
            requested_quality.clamp(1, maximum_quality)
        };
        Self {
            automatic,
            requested_quality,
            current_quality,
            current_fps: max_fps,
            maximum_quality,
            maximum_fps: max_fps,
            downgrade_streak: 0,
            steady_window: VecDeque::with_capacity(15),
            fps_window: VecDeque::with_capacity(5),
            startup_window: VecDeque::with_capacity(5),
            at: None,
            policy_key: None,
            ramp: BitrateRamp::default(),
        }
    }

    pub fn is_automatic(&self) -> bool {
        self.automatic
    }

    pub fn quality(&self) -> i32 {
        self.current_quality
    }

    pub fn fps(&self) -> u32 {
        self.current_fps
    }

    pub fn limits(&mut self, maximum_quality: i32, maximum_fps: u32) {
        self.maximum_quality = maximum_quality.clamp(1, 4);
        self.maximum_fps = maximum_fps.max(1);
        if self.requested_quality == 6 {
            self.current_quality = 6;
            self.current_fps = self.maximum_fps;
            return;
        }
        if self.automatic {
            self.current_quality = self.current_quality.clamp(1, self.maximum_quality);
        } else {
            self.current_quality = self.requested_quality.clamp(1, self.maximum_quality);
        }
        self.current_fps = self.current_fps.clamp(1, self.maximum_fps);
    }

    pub fn smooth_bitrate(&mut self, now: Instant, target_bps: u32) -> u32 {
        self.ramp.apply(now, target_bps)
    }

    /// Compute current-tier media bounds AND probe ceiling so GoogCC retains
    /// enough headroom to detect bandwidth recovery after an FPS or quality downscale.
    pub fn bounds(
        &self,
        format: Format,
        source: (u32, u32),
        custom_bitrate: u32,
        initial: bool,
    ) -> Bounds {
        if self.requested_quality == 6 {
            return fixed(format, 6, custom_bitrate, source, self.current_fps);
        }
        let mut result = standard(format, self.current_quality, source, self.current_fps);
        let tiers = self.build_tiers(format, source);
        let mut probe = result.maximum;

        if !self.automatic {
            // Fixed quality: allow GoogCC to probe up to the user's requested max FPS
            // ceiling so FPS downscales can recover back to full refresh rate.
            if let Some(top) = tiers.last() {
                probe = probe.max(top.ceiling_bps);
            }
        } else {
            // Auto quality: cover next quality level (if any) AND higher FPS tiers
            // at the current quality level (including Q4 when FPS was downscaled).
            if self.current_quality < self.maximum_quality {
                let next_q = standard(format, self.current_quality + 1, source, self.current_fps);
                let mut q_probe = if initial {
                    next_q.maximum
                } else {
                    (((f64::from(downgrade_threshold(next_q.maximum))
                        + f64::from(next_q.maximum))
                        * 0.8) as u32)
                        .min(next_q.maximum)
                };
                if let Some(next_tier) = tiers
                    .iter()
                    .copied()
                    .filter(|t| t.quality == self.current_quality + 1 && t.fps <= self.current_fps)
                    .max_by_key(|t| t.fps)
                {
                    let floor = Self::sustain_floor(&tiers, next_tier);
                    q_probe = q_probe.max(floor).min(next_q.maximum);
                }
                probe = probe.max(q_probe);
            }
            if let Some(next_fps) = tiers
                .iter()
                .find(|t| t.quality == self.current_quality && t.fps > self.current_fps)
            {
                probe = probe.max(next_fps.ceiling_bps);
            }
        }
        result.probe = probe;
        result
    }

    fn build_tiers(&self, format: Format, source: (u32, u32)) -> Vec<Tier> {
        let ladder = fps_ladder(self.maximum_fps);
        let qualities: Vec<i32> = if self.automatic {
            (1..=self.maximum_quality).collect()
        } else {
            vec![self.requested_quality.clamp(1, self.maximum_quality)]
        };
        let mut tiers = Vec::with_capacity(qualities.len() * ladder.len());
        for q in qualities {
            for &fps in &ladder {
                let b = standard(format, q, source, fps);
                tiers.push(Tier {
                    quality: q,
                    fps,
                    min_bps: downgrade_threshold(b.maximum),
                    max_bps: tier_max_bps(b.maximum),
                    ceiling_bps: b.maximum,
                });
            }
        }
        tiers
    }

    fn clear_windows(&mut self) {
        self.steady_window.clear();
        self.fps_window.clear();
        self.startup_window.clear();
    }

    fn push_window(window: &mut VecDeque<WindowSample>, cap: usize, sample: WindowSample) {
        if window.len() == cap {
            window.pop_front();
        }
        window.push_back(sample);
    }

    fn window_passes(
        window: &VecDeque<WindowSample>,
        required: usize,
        min_bps: u32,
        require_all_bps: bool,
        max_avg_loss: f64,
        max_sample_loss: f64,
        relaxed_avg_loss: f64,
        relaxed_sample_loss: f64,
    ) -> bool {
        if window.len() < required {
            return false;
        }
        let mut sum_bps = 0u64;
        let mut sum_loss = 0.0f64;
        let mut peak_loss = 0.0f64;
        let mut allow_random_loss_relax = true;
        for s in window.iter().rev().take(required) {
            if require_all_bps && s.bps < min_bps {
                return false;
            }
            if s.congested {
                allow_random_loss_relax = false;
            }
            sum_bps += u64::from(s.bps);
            sum_loss += s.loss;
            peak_loss = peak_loss.max(s.loss);
        }
        let mean_bps = (sum_bps / required as u64) as u32;
        let avg_loss = sum_loss / required as f64;
        let (avg_cap, peak_cap) = if allow_random_loss_relax {
            (relaxed_avg_loss, relaxed_sample_loss)
        } else {
            (max_avg_loss, max_sample_loss)
        };
        mean_bps >= min_bps && avg_loss <= avg_cap && peak_loss <= peak_cap
    }

    fn lower_tiers_for(tiers: &[Tier], current: Tier) -> Vec<Tier> {
        let mut lower: Vec<Tier> = tiers
            .iter()
            .copied()
            .filter(|t| {
                t.max_bps < current.max_bps
                    && (t.quality < current.quality
                        || (t.quality == current.quality && t.fps < current.fps))
            })
            .collect();
        lower.sort_by(|a, b| {
            b.max_bps
                .cmp(&a.max_bps)
                .then_with(|| b.quality.cmp(&a.quality))
                .then_with(|| b.fps.cmp(&a.fps))
        });
        lower
    }

    fn sustain_floor(tiers: &[Tier], target: Tier) -> u32 {
        Self::lower_tiers_for(tiers, target)
            .first()
            .map_or(0, |t| t.max_bps)
    }

    pub fn observe(
        &mut self,
        now: Instant,
        format: Format,
        source: (u32, u32),
        has_frames: bool,
        sample: NetworkSample,
    ) -> Option<(i32, u32, TierReason)> {
        if self.requested_quality == 6 {
            return None;
        }
        let key = (
            format,
            source,
            self.maximum_fps,
            self.maximum_quality,
            sample.generation,
        );
        if self.policy_key != Some(key) {
            self.policy_key = Some(key);
            self.downgrade_streak = 0;
            self.clear_windows();
            self.at = None;
        }
        if self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1))
        {
            return None;
        }
        self.at = Some(now);
        if !has_frames || !sample.loss.is_finite() || !(0.0..=1.0).contains(&sample.loss) {
            self.downgrade_streak = 0;
            self.clear_windows();
            return None;
        }

        let tiers = self.build_tiers(format, source);
        if tiers.is_empty() {
            return None;
        }
        // Locate current tier (or nearest matching quality/fps in the current ladder).
        let current_idx = tiers
            .iter()
            .position(|t| t.quality == self.current_quality && t.fps == self.current_fps)
            .unwrap_or_else(|| {
                tiers
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, t)| {
                        (
                            t.quality.abs_diff(self.current_quality),
                            t.fps.abs_diff(self.current_fps),
                        )
                    })
                    .map_or(0, |(idx, _)| idx)
            });
        let current = tiers[current_idx];
        self.current_quality = current.quality;
        self.current_fps = current.fps;

        let lower_tiers = Self::lower_tiers_for(&tiers, current);
        let lower_bps = if sample.lower > 0 {
            sample.lower
        } else {
            sample.probe
        };
        let probe_bps = sample.probe.max(sample.lower);
        if probe_bps == 0 {
            self.downgrade_streak = 0;
            self.clear_windows();
            return None;
        }

        // 1. Update downgrade streak vs upgrade windows (4.51 `0x18051D19A`).
        if let Some(immediate_lower) = lower_tiers.first()
            && lower_bps < immediate_lower.max_bps
        {
            self.downgrade_streak = self.downgrade_streak.saturating_add(1);
            self.clear_windows();
        } else {
            self.downgrade_streak = 0;
            let ws = WindowSample {
                bps: probe_bps,
                loss: sample.loss,
                congested: sample.congested,
            };
            Self::push_window(&mut self.steady_window, 15, ws);
            Self::push_window(&mut self.fps_window, 5, ws);
            Self::push_window(&mut self.startup_window, 5, ws);
        }

        // 2. Downgrade after 5 consecutive samples below immediate lower tier's max_bps.
        if self.downgrade_streak >= 5 {
            if let Some(target) = lower_tiers
                .iter()
                .find(|t| t.max_bps <= lower_bps)
                .or_else(|| lower_tiers.last())
                .copied()
            {
                self.current_quality = target.quality;
                self.current_fps = target.fps;
                self.downgrade_streak = 0;
                self.clear_windows();
                self.ramp.note_downscale();
                return Some((target.quality, target.fps, TierReason::Downgrade));
            }
            self.downgrade_streak = 0;
        }

        // 3. Startup fast ramp (4.51 `0x18051CB4C`, 5 samples, loss <= 0.5% / 2%).
        if self.automatic && current.quality == tiers[0].quality {
            let min_fps = 45.min(current.fps);
            let mut best: Option<Tier> = None;
            for &cand in &tiers {
                if cand.quality > current.quality
                    && cand.fps <= current.fps
                    && cand.fps >= min_fps
                    && cand.max_bps > current.max_bps
                {
                    let floor = Self::sustain_floor(&tiers, cand);
                    if probe_bps >= floor && f64::from(probe_bps) > f64::from(cand.min_bps) * 1.5 {
                        if best.is_none_or(|b| {
                            cand.fps > b.fps
                                || (cand.fps == b.fps && cand.quality > b.quality)
                        }) {
                            best = Some(cand);
                        }
                    }
                }
            }
            if let Some(target) = best {
                let floor = Self::sustain_floor(&tiers, target);
                if Self::window_passes(
                    &self.startup_window,
                    5,
                    floor,
                    false,
                    0.005,
                    0.02,
                    0.005,
                    0.02,
                ) {
                    self.current_quality = target.quality;
                    self.current_fps = target.fps;
                    self.clear_windows();
                    self.ramp.note_upscale();
                    return Some((target.quality, target.fps, TierReason::StartupRamp));
                }
            }
        }

        // 4. Steady-state quality upgrade (4.51 `0x18051D33D`, 15 samples, loss <= 0.5% / 2%).
        if self.automatic && current.quality < self.maximum_quality {
            let next_same_fps = tiers
                .get(current_idx + 1)
                .filter(|t| t.quality == current.quality);
            let current_level_max = tiers
                .iter()
                .filter(|t| t.quality == current.quality)
                .map(|t| t.max_bps)
                .max()
                .unwrap_or(0);
            if next_same_fps.is_none() || probe_bps > current_level_max {
                let next_q = current.quality + 1;
                if let Some(target) = tiers
                    .iter()
                    .copied()
                    .filter(|t| t.quality == next_q && t.fps <= current.fps)
                    .max_by_key(|t| t.fps)
                    && target.max_bps > current.max_bps
                {
                    let threshold = ((f64::from(target.min_bps) + f64::from(target.ceiling_bps))
                        * 0.5)
                        .round() as u32;
                    let floor = Self::sustain_floor(&tiers, target).max(threshold);
                    if Self::window_passes(
                        &self.steady_window,
                        15,
                        floor,
                        false,
                        0.005,
                        0.02,
                        0.015,
                        0.05,
                    ) {
                        self.current_quality = target.quality;
                        self.current_fps = target.fps;
                        self.clear_windows();
                        self.ramp.note_upscale();
                        return Some((target.quality, target.fps, TierReason::QualityUpgrade));
                    }
                }
            }
        }

        // 5. Same-level FPS upgrade (4.51 `0x18051D486`, 5 samples, loss <= 1% / 3%).
        if let Some(next_fps_tier) = tiers
            .get(current_idx + 1)
            .filter(|t| t.quality == current.quality)
        {
            let candidates: Vec<Tier> = if !self.automatic {
                // Fixed quality scans from highest FPS down to immediate next FPS (`v49 == 4`).
                let mut list: Vec<Tier> = tiers[current_idx + 1..]
                    .iter()
                    .copied()
                    .take_while(|t| t.quality == current.quality)
                    .collect();
                list.reverse();
                list
            } else {
                vec![*next_fps_tier]
            };
            for target in candidates {
                let floor = Self::sustain_floor(&tiers, target).max(target.min_bps);
                if Self::window_passes(
                    &self.fps_window,
                    5,
                    floor,
                    true,
                    0.01,
                    0.03,
                    0.02,
                    0.055,
                ) {
                    self.current_quality = target.quality;
                    self.current_fps = target.fps;
                    self.clear_windows();
                    self.ramp.note_upscale();
                    return Some((target.quality, target.fps, TierReason::FpsUpgrade));
                }
            }
        }

        None
    }
}

/// The explicitly enabled congestion-window admission path is separate from
/// the SDK's disabled generic frame dropper (T34ACBA -> T34772E).
#[derive(Default)]
pub(crate) struct WindowAdmission {
    counter: u64,
}
impl WindowAdmission {
    pub fn next(&mut self, target: u32, minimum: u32, ratio: f64) -> (u32, bool) {
        if !ratio.is_finite() || ratio <= 0.01 || target <= minimum {
            return (target, false);
        }
        let reduce = (target - minimum).min((f64::from(target) * ratio) as u32);
        if reduce == 0 {
            return (target, false);
        }
        let period = u64::from((target / reduce).max(2));
        let drop = self.counter.is_multiple_of(period);
        self.counter = self.counter.wrapping_add(1);
        ((target - target / period as u32).max(minimum), drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h265_420() -> Format {
        Format {
            codec: Codec::H265,
            depth: 8,
            chroma: 1,
        }
    }

    fn sample(bps: u32, loss: f64) -> NetworkSample {
        NetworkSample {
            probe: bps,
            lower: bps,
            loss,
            generation: 1,
            congested: false,
        }
    }

    #[test]
    fn fixed_quality_downgrades_and_recovers_fps_under_weak_network() {
        let mut policy = TierPolicy::new(4, 4, 4, 120);
        let fmt = h265_420();
        let src = (2560, 1440);
        let start = Instant::now();

        // Q4 2560x1440 @ 120fps ceiling is ~45Mbps; drop link to 20Mbps for 5 samples.
        let mut decision = None;
        for i in 0..5 {
            decision = policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                sample(20_000_000, 0.0),
            );
        }
        let (q, fps, reason) = decision.expect("fixed quality should downgrade FPS after 5 samples");
        assert_eq!(q, 4, "fixed quality resolution must stay locked to Q4");
        assert!(fps < 120, "FPS should drop below 120, got {fps}");
        assert_eq!(reason, TierReason::Downgrade);

        // Recover bandwidth to 60Mbps for 5 clean samples -> fixed quality jumps back to 120fps.
        let mut up = None;
        for i in 5..10 {
            up = policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                sample(60_000_000, 0.005),
            );
        }
        let (q_up, fps_up, reason_up) = up.expect("fixed quality should recover FPS in 5 samples");
        assert_eq!(q_up, 4);
        assert_eq!(fps_up, 120);
        assert_eq!(reason_up, TierReason::FpsUpgrade);
    }

    #[test]
    fn auto_quality_startup_ramp_takes_5_samples_and_rejects_high_loss() {
        let mut policy = TierPolicy::new(5, 1, 4, 60);
        let fmt = h265_420();
        let src = (1920, 1080);
        let start = Instant::now();

        // High loss (3%) blocks startup ramp even with huge bandwidth.
        for i in 0..5 {
            assert!(
                policy
                    .observe(
                        start + Duration::from_secs(i),
                        fmt,
                        src,
                        true,
                        sample(40_000_000, 0.03),
                    )
                    .is_none()
            );
        }
        assert_eq!(policy.quality(), 1);

        // 5 clean samples ramp quickly from Q1 to Q4.
        let mut ramped = None;
        for i in 5..10 {
            ramped = policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                sample(40_000_000, 0.0),
            );
        }
        let (q, fps, reason) = ramped.expect("startup ramp should trigger after 5 clean samples");
        assert!(q > 1);
        assert_eq!(fps, 60);
        assert_eq!(reason, TierReason::StartupRamp);
    }

    #[test]
    fn auto_quality_steady_upgrade_requires_15_samples() {
        let mut policy = TierPolicy::new(5, 2, 4, 60);
        let fmt = h265_420();
        let src = (1920, 1080);
        let start = Instant::now();

        // Starting at Q2 (not lowest level Q1), steady upgrade requires 15 samples.
        for i in 0..14 {
            assert!(
                policy
                    .observe(
                        start + Duration::from_secs(i),
                        fmt,
                        src,
                        true,
                        sample(30_000_000, 0.0),
                    )
                    .is_none()
            );
        }
        let (q, fps, reason) = policy
            .observe(
                start + Duration::from_secs(14),
                fmt,
                src,
                true,
                sample(30_000_000, 0.0),
            )
            .expect("15th clean sample should upgrade Q2 -> Q3");
        assert_eq!(q, 3);
        assert_eq!(fps, 60);
        assert_eq!(reason, TierReason::QualityUpgrade);
    }

    #[test]
    fn post_downscale_bitrate_ramps_exponentially() {
        let mut ramp = BitrateRamp::default();
        let t0 = Instant::now();
        assert_eq!(ramp.apply(t0, 10_000_000), 10_000_000);

        // Mark downscale and drop to 4 Mbps.
        ramp.note_downscale();
        assert_eq!(ramp.apply(t0 + Duration::from_secs(1), 4_000_000), 4_000_000);

        // Jump to 10 Mbps -> starts ramp at t=0 (holds 4 Mbps).
        let r0 = ramp.apply(t0 + Duration::from_secs(2), 10_000_000);
        assert_eq!(r0, 4_000_000);

        // At +1s -> 4M + 6M * (1 - exp(-1)) ~= 7.79M.
        let r1 = ramp.apply(t0 + Duration::from_secs(3), 10_000_000);
        assert!(r1 > 7_500_000 && r1 < 8_100_000, "r1={r1}");

        // At +2s -> 4M + 6M * (1 - exp(-2)) ~= 9.19M.
        let r2 = ramp.apply(t0 + Duration::from_secs(4), 10_000_000);
        assert!(r2 > 9_000_000 && r2 < 9_400_000, "r2={r2}");

        // At +6s -> within 1%, snaps to full 10 Mbps.
        let r6 = ramp.apply(t0 + Duration::from_secs(8), 10_000_000);
        assert_eq!(r6, 10_000_000);
    }

    #[test]
    fn fixed_and_auto_q4_low_fps_expose_probe_ceiling_for_recovery() {
        let fmt = h265_420();
        let src = (2560, 1440);
        let start = Instant::now();

        // Fixed Q4 120fps downgraded to low FPS must keep probe >= 120fps ceiling.
        let mut fixed_policy = TierPolicy::new(4, 4, 4, 120);
        for i in 0..5 {
            fixed_policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                sample(15_000_000, 0.0),
            );
        }
        assert!(fixed_policy.fps() < 120);
        let b = fixed_policy.bounds(fmt, src, 0, false);
        let full_120 = standard(fmt, 4, src, 120).maximum;
        assert_eq!(b.network_maximum(), full_120);
        assert!(b.network_maximum() > b.maximum);

        // Auto Q4 downgraded to low FPS must still expose next-FPS probe headroom.
        let mut auto_q4 = TierPolicy::new(5, 4, 4, 120);
        auto_q4.current_quality = 4;
        auto_q4.current_fps = 30;
        let b_auto = auto_q4.bounds(fmt, src, 0, false);
        assert!(
            b_auto.network_maximum() > b_auto.maximum,
            "Auto Q4 at 30fps must probe above 30fps ceiling to recover FPS"
        );
    }

    #[test]
    fn random_loss_allows_cross_isp_upgrade_while_congested_loss_stays_blocked() {
        let fmt = h265_420();
        let src = (1920, 1080);
        let start = Instant::now();

        // 1. Congested 1.2% loss must stay blocked by strict 0.5%/2.0% threshold.
        let mut congested_policy = TierPolicy::new(5, 2, 4, 60);
        for i in 0..20 {
            let res = congested_policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                NetworkSample {
                    probe: 15_000_000,
                    lower: 15_000_000,
                    loss: 0.012,
                    generation: 1,
                    congested: true,
                },
            );
            assert!(res.is_none(), "congested 1.2% loss must NOT upgrade quality");
        }

        // 2. High-loss burst (>5% peak even without congestion flag) must stay blocked.
        let mut burst_policy = TierPolicy::new(5, 2, 4, 60);
        for i in 0..20 {
            let loss = if i == 10 { 0.06 } else { 0.008 };
            let res = burst_policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                NetworkSample {
                    probe: 15_000_000,
                    lower: 15_000_000,
                    loss,
                    generation: 1,
                    congested: false,
                },
            );
            if i >= 10 {
                assert!(res.is_none(), ">5% loss spike must NOT upgrade quality");
            }
        }

        // 3. Uncongested cross-ISP random loss (avg ~1.2%, peak 3.0%, !congested)
        // cleanly upgrades Q2 -> Q3 at the 15th sample.
        let mut cross_isp_policy = TierPolicy::new(5, 2, 4, 60);
        let mut upgraded = None;
        for i in 0..15 {
            let loss = if i % 5 == 0 { 0.030 } else { 0.008 };
            upgraded = cross_isp_policy.observe(
                start + Duration::from_secs(i),
                fmt,
                src,
                true,
                NetworkSample {
                    probe: 15_000_000,
                    lower: 15_000_000,
                    loss,
                    generation: 1,
                    congested: false,
                },
            );
        }
        assert_eq!(upgraded, Some((3, 60, TierReason::QualityUpgrade)));
    }

    #[test]
    fn bitrate_ramp_ignores_minor_target_dip_above_last_applied_and_window_admission_clamps_minimum() {
        let mut ramp = BitrateRamp::default();
        let t0 = Instant::now();
        assert_eq!(ramp.apply(t0, 4_000_000), 4_000_000);
        ramp.note_downscale();
        // Jump to 10 Mbps activates ramp and holds at 4 Mbps initially.
        assert_eq!(ramp.apply(t0 + Duration::from_millis(16), 10_000_000), 4_000_000);
        // Minor dip to 9.99 Mbps (still >> 4 Mbps) must NOT abort ramp or snap to 9.99 Mbps.
        let next = ramp.apply(t0 + Duration::from_millis(32), 9_990_000);
        assert_eq!(next, 4_000_000);
        // Dropping below last_applied snaps down immediately.
        assert_eq!(ramp.apply(t0 + Duration::from_millis(48), 3_500_000), 3_500_000);

        let mut admission = WindowAdmission::default();
        let (rate, _drop) = admission.next(46_000, 30_000, 1.0);
        assert!(rate >= 30_000, "WindowAdmission must never return below minimum, got {rate}");
    }
}
