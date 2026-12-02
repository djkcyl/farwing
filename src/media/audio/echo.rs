//! Takes a known sound out of a recording of everything a device plays: the
//! call this device plays, out of its desktop sound where Windows cannot
//! leave one program out (`docs/protocol/chat-design.md` §9.3).
//!
//! A loopback is digital, so the call comes back as a delayed, scaled and
//! perhaps resampled copy, mixed with whatever else plays. Two steps find
//! it: the delay, by cross-correlation with the phase transform, averaged
//! over seconds so the other sounds cancel out; then a short filter around
//! that delay, by least squares with exponential forgetting. What comes out
//! is the input minus the estimate, with no other processing, so the rest
//! of the sound passes unchanged.

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

/// 10 ms of stereo at 48 kHz per call.
pub(crate) const FRAMES: usize = 480;
/// The longest delay looked for (170 ms).
const MAX_LAG: usize = 8192;
/// Cross-correlation segments.
const SEGMENT: usize = 4096;
const FFT: usize = 16_384;
/// The filter: taps before and after the delay found. A path may carry the
/// call twice a millisecond apart (a device's own processing); the filter
/// spans both, and a delay found again that close keeps it.
const LEAD: usize = 64;
const TAPS: usize = 192;
/// Seconds the averages remember: the delay's, and the two fits'. The
/// slow one is used: steady under other sounds. The fast one only watches;
/// when it clearly leaves less for a while (a glitch on the device moved
/// the path), the slow one takes its statistics.
const CORRELATION_MEMORY: f32 = 3.0;
const SLOW_MEMORY: f32 = 4.0;
const FAST_MEMORY: f32 = 0.25;
/// A reference quieter than this (mean square) is silence: nothing to learn.
const SILENT: f32 = 1e-7;
/// A filter is used once it explains this share of the input: a fit to
/// chance explains about TAPS over the samples remembered (0.1 %), and the
/// call may be a small part of a loud desktop.
const APPLY: f32 = 0.003;
/// History kept per channel: the longest delay, the filter, a segment.
const HISTORY: usize = 16_384 + 2 * SEGMENT;

/// A least-squares fit: its statistics and solution.
struct Fit {
    keep: f64,
    rxx: Vec<f64>,
    rxd: Vec<f64>,
    rdd: f64,
    filter: Vec<f32>,
    /// The share of the input the filter explains.
    explained: f32,
    /// What the filter leaves of the input lately (mean square).
    residual: f32,
}

impl Fit {
    fn new(memory: f32) -> Self {
        Self {
            keep: f64::from((-(FRAMES as f32) / (48_000.0 * memory)).exp()),
            rxx: vec![0.0; TAPS],
            rxd: vec![0.0; TAPS],
            rdd: 0.0,
            filter: vec![0.0; TAPS],
            explained: 0.0,
            residual: f32::MAX,
        }
    }

    /// Adds a block's statistics; solves when asked.
    fn add(&mut self, rxx: &[f64], rxd: &[f64], rdd: f64, solve: bool) {
        for (v, d) in self.rxx.iter_mut().zip(rxx) {
            *v = *v * self.keep + d;
        }
        for (v, d) in self.rxd.iter_mut().zip(rxd) {
            *v = *v * self.keep + d;
        }
        self.rdd = self.rdd * self.keep + rdd;
        if !solve {
            return;
        }
        let mut row = self.rxx.clone();
        // Light diagonal loading keeps the solution steady on narrow sounds.
        row[0] = row[0] * 1.001 + 1e-9;
        if let Some(h) = levinson(&row, &self.rxd) {
            let gain: f64 = h.iter().zip(&self.rxd).map(|(h, r)| h * r).sum();
            self.explained = if self.rdd > 0.0 { (gain / self.rdd).clamp(0.0, 1.0) as f32 } else { 0.0 };
            for (f, h) in self.filter.iter_mut().zip(h) {
                *f = h as f32;
            }
        }
    }
}

/// One channel: the two fits and the block's statistics.
struct Channel {
    slow: Fit,
    fast: Fit,
    rxx: Vec<f64>,
    rxd: Vec<f64>,
}

impl Channel {
    fn new() -> Self {
        Self {
            slow: Fit::new(SLOW_MEMORY),
            fast: Fit::new(FAST_MEMORY),
            rxx: vec![0.0; TAPS],
            rxd: vec![0.0; TAPS],
        }
    }

    /// Adds a block (`window`: its reference from the oldest tap of the
    /// first sample on; `input`: the input ring); solves when asked.
    fn learn(&mut self, window: &[f32], input: &[f32], now: u64, solve: bool) {
        self.rxx.fill(0.0);
        self.rxd.fill(0.0);
        let mut rdd = 0.0;
        for i in 0..FRAMES {
            let d = f64::from(input[((now + i as u64) % HISTORY as u64) as usize]);
            rdd += d * d;
            // x_k = reference[t - start - k], newest first.
            let span = &window[i..i + TAPS];
            let x0 = f64::from(span[TAPS - 1]);
            for (k, x) in span.iter().rev().enumerate() {
                let xk = f64::from(*x);
                self.rxx[k] += x0 * xk;
                self.rxd[k] += d * xk;
            }
        }
        self.slow.add(&self.rxx, &self.rxd, rdd, solve);
        self.fast.add(&self.rxx, &self.rxd, rdd, solve);
    }
}

pub(crate) struct Canceller {
    /// Absolute index of the next sample.
    now: u64,
    /// Reference and input per channel, and both as mono (rings).
    reference: [Vec<f32>; 2],
    input: [Vec<f32>; 2],
    reference_mono: Vec<f32>,
    input_mono: Vec<f32>,
    delay: Delay,
    /// The filters' first tap's delay.
    start: Option<usize>,
    channels: [Channel; 2],
    learned: usize,
    /// A block's span of one ring, in order.
    window: Vec<f32>,
}

impl Default for Canceller {
    fn default() -> Self {
        Self::new()
    }
}

impl Canceller {
    pub(crate) fn new() -> Self {
        Self {
            now: 0,
            reference: [vec![0.0; HISTORY], vec![0.0; HISTORY]],
            input: [vec![0.0; HISTORY], vec![0.0; HISTORY]],
            reference_mono: vec![0.0; HISTORY],
            input_mono: vec![0.0; HISTORY],
            delay: Delay::new(),
            start: None,
            channels: [Channel::new(), Channel::new()],
            learned: 0,
            window: vec![0.0; FRAMES + TAPS - 1],
        }
    }

    /// Forget everything (a new stream).
    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// The gain changed (the volume mixer): the filters start again, the
    /// delay and the history stay.
    pub(crate) fn relearn(&mut self) {
        self.channels = [Channel::new(), Channel::new()];
        self.learned = 0;
    }

    /// The delay found (samples), and how much of the input the filters
    /// explain (0–1).
    pub(crate) fn state(&self) -> (Option<usize>, f32) {
        let explained = self
            .channels
            .iter()
            .map(|c| c.slow.explained.max(c.fast.explained))
            .fold(0.0, f32::max);
        (self.start.map(|s| s + LEAD), explained)
    }

    /// `near`: 10 ms of interleaved stereo with `far` (the same) in it;
    /// takes `far`'s copy out of `near` in place.
    pub(crate) fn process(&mut self, near: &mut [f32; FRAMES * 2], far: &[f32; FRAMES * 2]) {
        let mut energy = 0.0f32;
        for i in 0..FRAMES {
            let slot = ((self.now + i as u64) % HISTORY as u64) as usize;
            let (l, r) = (far[i * 2], far[i * 2 + 1]);
            self.reference[0][slot] = l;
            self.reference[1][slot] = r;
            let mono = 0.5 * (l + r);
            self.reference_mono[slot] = mono;
            energy += mono * mono;
            self.input[0][slot] = near[i * 2];
            self.input[1][slot] = near[i * 2 + 1];
            self.input_mono[slot] = 0.5 * (near[i * 2] + near[i * 2 + 1]);
        }
        let active = energy / FRAMES as f32 > SILENT;
        let end = self.now + FRAMES as u64;
        if let Some(lag) = self.delay.feed(&self.reference_mono, &self.input_mono, end, active) {
            let start = lag.saturating_sub(LEAD);
            if self.start != Some(start) {
                tracing::debug!(lag, "call sound found in the loopback");
                self.start = Some(start);
                self.channels = [Channel::new(), Channel::new()];
                self.learned = 0;
            }
        }
        let Some(start) = self.start else {
            self.now = end;
            return;
        };
        // reference[first + i - k] for this block's sample i and tap k.
        let first = self.now.saturating_sub((start + TAPS - 1) as u64);
        if self.now < (start + TAPS + MAX_LAG) as u64 {
            self.now = end;
            return;
        }
        for ch in 0..2 {
            window(&self.reference[ch], first, &mut self.window);
            let channel = &mut self.channels[ch];
            // Both fits' estimates on a block neither has learned from; what
            // each leaves is followed while the call plays.
            let (mut slow_left, mut fast_left) = (0.0f32, 0.0f32);
            let mut out = [0.0f32; FRAMES];
            for i in 0..FRAMES {
                let span = &self.window[i..i + TAPS];
                let (mut slow, mut fast) = (0.0f32, 0.0f32);
                for ((x, s), f) in span.iter().rev().zip(&channel.slow.filter).zip(&channel.fast.filter) {
                    slow += x * s;
                    fast += x * f;
                }
                let d = near[i * 2 + ch];
                slow_left += (d - slow) * (d - slow);
                fast_left += (d - fast) * (d - fast);
                out[i] = if channel.slow.explained > APPLY { d - slow } else { d };
            }
            if active {
                for (fit, left) in [(&mut channel.slow, slow_left), (&mut channel.fast, fast_left)] {
                    let left = left / FRAMES as f32;
                    fit.residual = if fit.residual == f32::MAX { left } else { 0.9 * fit.residual + 0.1 * left };
                }
                if channel.fast.residual < 0.3 * channel.slow.residual && channel.fast.explained > APPLY {
                    tracing::debug!(
                        slow = channel.slow.residual,
                        fast = channel.fast.residual,
                        "call sound path moved; caught up"
                    );
                    channel.slow.rxx.clone_from(&channel.fast.rxx);
                    channel.slow.rxd.clone_from(&channel.fast.rxd);
                    channel.slow.rdd = channel.fast.rdd;
                    channel.slow.filter.clone_from(&channel.fast.filter);
                    channel.slow.explained = channel.fast.explained;
                    channel.slow.residual = channel.fast.residual;
                }
            }
            for (i, v) in out.iter().enumerate() {
                near[i * 2 + ch] = *v;
            }
        }
        if active {
            self.learned += 1;
            let solve = self.learned % 5 == 0;
            for ch in 0..2 {
                window(&self.reference[ch], first, &mut self.window);
                self.channels[ch].learn(&self.window, &self.input[ch], self.now, solve);
            }
        }
        self.now = end;
    }
}

/// `ring[from..]` for the length of `out`.
fn window(ring: &[f32], from: u64, out: &mut [f32]) {
    let mut slot = (from % HISTORY as u64) as usize;
    for v in out {
        *v = ring[slot];
        slot += 1;
        if slot == HISTORY {
            slot = 0;
        }
    }
}

/// Solves `T h = b` for the symmetric Toeplitz matrix with first row `r`
/// (Levinson's recursion); `None` when it is not positive definite.
fn levinson(r: &[f64], b: &[f64]) -> Option<Vec<f64>> {
    let n = r.len();
    if n == 0 || r[0] <= 0.0 {
        return None;
    }
    let mut a = vec![0.0; n];
    let mut x = vec![0.0; n];
    let mut previous = vec![0.0; n];
    a[0] = 1.0;
    let mut error = r[0];
    x[0] = b[0] / r[0];
    for m in 1..n {
        // Next forward predictor.
        let mut k = -r[m];
        for i in 1..m {
            k -= a[i] * r[m - i];
        }
        let k = k / error;
        previous[..m].copy_from_slice(&a[..m]);
        a[m] = k;
        for i in 1..m {
            a[i] = previous[i] + k * previous[m - i];
        }
        error *= 1.0 - k * k;
        if error <= 0.0 {
            return None;
        }
        // Extend the solution.
        let mut q = b[m];
        for i in 0..m {
            q -= x[i] * r[m - i];
        }
        let q = q / error;
        for i in 0..=m {
            x[i] += q * a[m - i];
        }
    }
    Some(x)
}

/// The delay of the reference in the input: generalized cross-correlation
/// with the phase transform, over the voice band, averaged.
struct Delay {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    time: Vec<f32>,
    input_spectrum: Vec<Complex32>,
    reference_spectrum: Vec<Complex32>,
    average: Vec<Complex32>,
    correlation: Vec<f32>,
    scratch: Vec<Complex32>,
    /// Samples since the last segment; segments with sound in them.
    pending: usize,
    heard: usize,
    /// The last two answers (they must agree), and the answer.
    candidates: [Option<usize>; 2],
    found: Option<usize>,
    active_samples: usize,
}

impl Delay {
    fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let bins = FFT / 2 + 1;
        let scratch_len = forward.get_scratch_len().max(inverse.get_scratch_len());
        Self {
            forward,
            inverse,
            time: vec![0.0; FFT],
            input_spectrum: vec![Complex32::default(); bins],
            reference_spectrum: vec![Complex32::default(); bins],
            average: vec![Complex32::default(); bins],
            correlation: vec![0.0; FFT],
            scratch: vec![Complex32::default(); scratch_len],
            pending: 0,
            heard: 0,
            candidates: [None; 2],
            found: None,
            active_samples: 0,
        }
    }

    /// Takes the samples up to `end`; returns the delay once two segments
    /// in a row agree on it.
    fn feed(&mut self, reference: &[f32], input: &[f32], end: u64, active: bool) -> Option<usize> {
        self.pending += FRAMES;
        if active {
            self.active_samples += FRAMES;
        }
        if self.pending < SEGMENT {
            return self.found;
        }
        self.pending = 0;
        let had_sound = self.active_samples * 4 >= SEGMENT;
        self.active_samples = 0;
        if !had_sound || end < (MAX_LAG + SEGMENT) as u64 {
            return self.found;
        }
        let at = |ring: &[f32], index: u64| ring[(index % HISTORY as u64) as usize];
        // The input's last segment, and the reference from MAX_LAG earlier.
        let first = end - SEGMENT as u64;
        self.time.fill(0.0);
        for i in 0..SEGMENT {
            self.time[i] = at(input, first + i as u64);
        }
        let _ = self.forward.process_with_scratch(&mut self.time, &mut self.input_spectrum, &mut self.scratch);
        self.time.fill(0.0);
        let reference_first = first - MAX_LAG as u64;
        for i in 0..SEGMENT + MAX_LAG {
            self.time[i] = at(reference, reference_first + i as u64);
        }
        let _ = self.forward.process_with_scratch(&mut self.time, &mut self.reference_spectrum, &mut self.scratch);
        let keep = (-(SEGMENT as f32) / (48_000.0 * CORRELATION_MEMORY)).exp();
        // The voice band: 100 Hz to 8 kHz.
        let low = 100 * FFT / 48_000;
        let high = 8_000 * FFT / 48_000;
        for (bin, avg) in self.average.iter_mut().enumerate() {
            if bin < low || bin > high {
                *avg = Complex32::default();
                continue;
            }
            *avg = *avg * keep + self.input_spectrum[bin].conj() * self.reference_spectrum[bin];
        }
        let mut weighted = self.average.clone();
        for w in &mut weighted {
            let magnitude = w.norm();
            *w = if magnitude > 1e-20 { *w / magnitude } else { Complex32::default() };
        }
        weighted[0].im = 0.0;
        weighted[FFT / 2].im = 0.0;
        let _ = self.inverse.process_with_scratch(&mut weighted, &mut self.correlation, &mut self.scratch);
        self.heard += 1;
        // Shift s pairs the input with the reference s samples later in its
        // window: the delay is MAX_LAG - s.
        let (mut best, mut best_value, mut sum) = (0usize, f32::MIN, 0.0f32);
        for s in 0..=MAX_LAG {
            let v = self.correlation[s];
            sum += v.abs();
            if v > best_value {
                best_value = v;
                best = s;
            }
        }
        let mean = sum / (MAX_LAG + 1) as f32;
        let lag = MAX_LAG - best;
        let clear = self.heard >= 2 && best_value > 8.0 * mean;
        self.candidates = [self.candidates[1], clear.then_some(lag)];
        if let [Some(a), Some(b)] = self.candidates
            && a.abs_diff(b) <= 2
        {
            // A move inside the filter is the same path; keep the filter.
            if self.found.is_none_or(|found| found.abs_diff(b) > LEAD) {
                self.found = Some(b);
            }
        }
        self.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reproducible noise-like signal, roughly speech-shaped, in bursts.
    fn talk(len: usize, seed: u64) -> Vec<f32> {
        let mut state = seed;
        let mut low = 0.0f32;
        (0..len)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let white = (state >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0;
                low = 0.9 * low + 0.1 * white;
                if (i / 24_000) % 3 != 2 { low * 1.5 } else { 0.0 }
            })
            .collect()
    }

    /// Other programs: noise from another generator.
    fn music(len: usize, level: f32) -> Vec<f32> {
        let mut state: u32 = 12_345;
        let mut low = 0.0f32;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
                low = 0.95 * low + 0.05 * white;
                low * 7.5 * level
            })
            .collect()
    }

    /// How much of `echo` (dB) is left in the last 3 of `seconds`.
    fn left(path: &[f32], seconds: usize, delay: usize, other: &[f32]) -> f32 {
        let len = 48_000 * seconds;
        let far = talk(len, 7);
        let mut echo = vec![0.0f32; len];
        for i in delay..len {
            for (k, h) in path.iter().enumerate() {
                if i >= delay + k {
                    echo[i] += h * far[i - delay - k];
                }
            }
        }
        let mut canceller = Canceller::new();
        let (mut before, mut after) = (0.0f64, 0.0f64);
        for block in 0..len / FRAMES {
            let mut near = [0.0f32; FRAMES * 2];
            let mut reference = [0.0f32; FRAMES * 2];
            for i in 0..FRAMES {
                let s = block * FRAMES + i;
                let o = other.get(s).copied().unwrap_or(0.0);
                near[i * 2] = echo[s] + o;
                near[i * 2 + 1] = echo[s] + o;
                reference[i * 2] = far[s];
                reference[i * 2 + 1] = far[s];
            }
            canceller.process(&mut near, &reference);
            if block * FRAMES >= len - 48_000 * 3 {
                for i in 0..FRAMES {
                    let s = block * FRAMES + i;
                    let o = other.get(s).copied().unwrap_or(0.0);
                    before += f64::from(echo[s]).powi(2);
                    after += f64::from(near[i * 2] - o).powi(2);
                }
            }
        }
        (10.0 * (after / before.max(1e-20)).log10()) as f32
    }

    #[test]
    fn levinson_solves_toeplitz_systems() {
        let r = [4.0, 1.0, 0.5];
        let x = [1.0, -2.0, 0.5];
        let b: Vec<f64> = (0..3)
            .map(|i| (0..3).map(|j| r[(i as isize - j as isize).unsigned_abs()] * x[j]).sum())
            .collect();
        let solved = levinson(&r, &b).unwrap();
        for (a, b) in solved.iter().zip(x) {
            assert!((a - b).abs() < 1e-9, "{solved:?}");
        }
    }

    #[test]
    fn a_delayed_copy_goes() {
        let left = left(&[0.7], 8, 1_200, &[]);
        assert!(left < -40.0, "echo left {left:.1} dB");
    }

    #[test]
    fn a_filtered_copy_goes_while_other_sound_plays() {
        let path = [0.35, 0.3, 0.15, -0.05];
        let other = music(48_000 * 12, 0.3);
        let left = left(&path, 12, 2_000, &other);
        assert!(left < -25.0, "echo left {left:.1} dB");
    }

    #[test]
    fn two_copies_a_millisecond_apart_go() {
        let mut path = vec![0.0f32; 49];
        path[0] = 0.4;
        path[48] = 0.35;
        let other = music(48_000 * 12, 0.1);
        let left = left(&path, 12, 3_000, &other);
        assert!(left < -25.0, "echo left {left:.1} dB");
    }

    #[test]
    fn a_path_that_moves_is_caught_again() {
        // The copy moves 1 ms later halfway through (a device glitch).
        let len = 48_000 * 12;
        let far = talk(len, 7);
        let mut canceller = Canceller::new();
        let (mut before, mut after) = (0.0f64, 0.0f64);
        for block in 0..len / FRAMES {
            let mut near = [0.0f32; FRAMES * 2];
            let mut reference = [0.0f32; FRAMES * 2];
            for i in 0..FRAMES {
                let s = block * FRAMES + i;
                let delay = if s < len / 2 { 2_000 } else { 2_048 };
                let echo = if s >= delay { 0.6 * far[s - delay] } else { 0.0 };
                near[i * 2] = echo;
                near[i * 2 + 1] = echo;
                reference[i * 2] = far[s];
                reference[i * 2 + 1] = far[s];
            }
            let echo = near;
            canceller.process(&mut near, &reference);
            // From 1 s after the move.
            if block * FRAMES >= len / 2 + 48_000 {
                before += echo.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
                after += near.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
            }
        }
        let left = 10.0 * (after / before).log10();
        assert!(left < -30.0, "echo left {left:.1} dB");
    }

    #[test]
    fn without_the_call_the_input_passes() {
        let mut canceller = Canceller::new();
        let other = music(48_000 * 4, 0.3);
        let silence = [0.0f32; FRAMES * 2];
        for block in other.chunks_exact(FRAMES) {
            let mut near = [0.0f32; FRAMES * 2];
            for (i, s) in block.iter().enumerate() {
                near[i * 2] = *s;
                near[i * 2 + 1] = *s;
            }
            let expected = near;
            canceller.process(&mut near, &silence);
            assert_eq!(near, expected);
        }
    }
}
