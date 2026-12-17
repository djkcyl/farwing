//! Shared repair reservations, congestion recovery and FEC suppression.
//! Aligned with official 4.51 `StreamProtectionBudgetController` (`0x18038D2FC`);
//! all rates below are bits/second.
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

const QUEUE_WARNING_THRESHOLD: Duration = Duration::from_millis(30);
const QUEUE_ENTER_THRESHOLD: Duration = Duration::from_millis(200);
const QUEUE_ENTER_HOLD: Duration = Duration::from_millis(100);
const QUEUE_IMMEDIATE_ENTER_THRESHOLD: Duration = Duration::from_millis(300);
const QUEUE_EXIT_THRESHOLD: Duration = Duration::from_millis(10);
const RECOVERY_QUEUE_PAUSE_HOLD: Duration = Duration::from_millis(250);
const FEC_SUPPRESS_HOLD: Duration = Duration::from_secs(5);
const FEC_RESUME_HOLD: Duration = Duration::from_secs(5);
const FEC_SUPPRESS_LOSS_RATIO: f64 = 0.05;
const FEC_SAFETY_MARGIN_RATIO: f64 = 0.03;
const FEC_RECOVERY_INITIAL_RATIO: f64 = 0.02;
const FEC_RECOVERY_STEP_RATIO: f64 = 0.02;
const FEC_RECOVERY_RAMP_INTERVAL: Duration = Duration::from_secs(1);
const FEC_RECOVERY_BACKOFF_INITIAL: Duration = Duration::from_secs(2);
const FEC_RECOVERY_BACKOFF_MAX: Duration = Duration::from_secs(10);
const FEC_RECOVERY_COMPLETE_RATIO: f64 = 0.35;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Media,
    Rtx,
    Fec,
    Probe,
}
#[derive(Default, Clone, Copy)]
struct Rates {
    media: f64,
    rtx: f64,
    fec: f64,
}
struct Reservation {
    bytes: usize,
    limit: usize,
    emergency: bool,
}
struct Bucket {
    at: Instant,
    pressure: Duration,
    count: u32,
    target: f64,
    payload: f64,
    loss: f64,
}
pub(crate) struct Budget {
    network: bool,
    state: u8,
    bwe: f64,
    demand: f64,
    rates: Rates,
    totals: [u64; 3],
    media_samples: VecDeque<(Instant, [u64; 3])>,
    baseline: Option<(Instant, [u64; 3])>,
    sampled: Option<Instant>,
    queue_enter: Option<Instant>,
    recovery_queue_warn: Option<Instant>,
    nack: Option<Instant>,
    evidence: bool,
    recovery_cap: f64,
    recovery_tick: Instant,
    recovery_safe: Option<Instant>,
    suppressed: bool,
    fec_recovery: bool,
    fec_recovery_ratio: f64,
    fec_recovery_tick: Instant,
    fec_recovery_backoff: Duration,
    fec_recovery_pause_until: Option<Instant>,
    overuse: VecDeque<(Duration, f64, f64, f64)>,
    safe: Option<Instant>,
    window: Instant,
    used: usize,
    debt: usize,
    reserved: usize,
    next: u64,
    reservations: HashMap<u64, Reservation>,
    buckets: VecDeque<Bucket>,
    last_tick: Instant,
    last_pressure: bool,
    strategy: bool,
    entered: Option<Instant>,
    exited: Option<Instant>,
    hold: Duration,
}
impl Default for Budget {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            network: false,
            state: 0,
            bwe: 0.0,
            demand: 0.0,
            rates: Rates::default(),
            totals: [0; 3],
            media_samples: VecDeque::new(),
            baseline: None,
            sampled: None,
            queue_enter: None,
            recovery_queue_warn: None,
            nack: None,
            evidence: false,
            recovery_cap: 0.0,
            recovery_tick: now,
            recovery_safe: None,
            suppressed: false,
            fec_recovery: false,
            fec_recovery_ratio: FEC_RECOVERY_INITIAL_RATIO,
            fec_recovery_tick: now,
            fec_recovery_backoff: FEC_RECOVERY_BACKOFF_INITIAL,
            fec_recovery_pause_until: None,
            overuse: VecDeque::new(),
            safe: None,
            window: now,
            used: 0,
            debt: 0,
            reserved: 0,
            next: 0,
            reservations: HashMap::new(),
            buckets: VecDeque::new(),
            last_tick: now,
            last_pressure: false,
            strategy: false,
            entered: None,
            exited: None,
            hold: Duration::from_secs(30),
        }
    }
}
impl Budget {
    pub fn reset(&mut self, network: bool) {
        let next = self.next;
        *self = Self::default();
        self.next = next;
        self.network = network;
    }
    pub fn network(&mut self, available: bool) {
        if self.network != available {
            self.reset(available);
        }
    }
    pub fn nack(&mut self) {
        self.nack = Some(Instant::now());
        if self.state != 0 {
            self.evidence = true;
        }
    }
    pub fn record(&mut self, kind: Kind, bytes: usize) {
        let index = match kind {
            Kind::Media => 0,
            Kind::Rtx => 1,
            Kind::Fec => 2,
            Kind::Probe => return,
        };
        self.totals[index] = self.totals[index].saturating_add(bytes as u64);
        let now = Instant::now();
        while self
            .media_samples
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1))
        {
            self.media_samples.pop_front();
        }
        // Encoder allocation uses the sender's one-second egress statistics
        // (T2798A8 -> T5212A0, initialized at T5201A4), independently of the
        // 200ms fast samples used by the congestion/repair state machine.
        // Coalesce packets within a millisecond to bound storage at 1000 bins.
        if self
            .media_samples
            .back()
            .is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_millis(1))
        {
            self.media_samples.push_back((now, [0; 3]));
        }
        self.media_samples.back_mut().unwrap().1[index] += bytes as u64;
    }
    fn roll(&mut self, now: Instant) {
        if now.duration_since(self.window) >= Duration::from_millis(500) {
            self.window = now;
            self.used = self.debt;
            self.debt = 0;
        }
    }
    pub fn update(&mut self, bwe: u32, loss: f64, delay: bool, pressure: bool, queue: Duration) {
        self.update_at(Instant::now(), bwe, loss, delay, pressure, queue);
    }
    pub(crate) fn update_at(
        &mut self,
        now: Instant,
        bwe: u32,
        loss: f64,
        delay: bool,
        pressure: bool,
        queue: Duration,
    ) {
        self.roll(now);
        self.bwe = f64::from(bwe);
        let elapsed = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        if let Some((at, counts)) = self.baseline {
            let span = now.saturating_duration_since(at);
            let delta = [
                self.totals[0].saturating_sub(counts[0]),
                self.totals[1].saturating_sub(counts[1]),
                self.totals[2].saturating_sub(counts[2]),
            ];
            if span >= Duration::from_millis(200) && delta.iter().sum::<u64>() >= 12000 {
                let scale = 8.0 / span.as_secs_f64();
                self.rates = Rates {
                    media: delta[0] as f64 * scale,
                    rtx: delta[1] as f64 * scale,
                    fec: delta[2] as f64 * scale,
                };
                self.sampled = Some(now);
                self.baseline = Some((now, self.totals));
                self.overuse.push_back((
                    span,
                    self.rates.media,
                    self.rates.media + self.rates.rtx + self.rates.fec,
                    self.bwe,
                ));
                while self.overuse.len() > 1
                    && self.overuse.iter().skip(1).map(|s| s.0).sum::<Duration>()
                        >= FEC_SUPPRESS_HOLD
                {
                    self.overuse.pop_front();
                }
            } else if span >= Duration::from_millis(300) {
                let scale = 8.0 / span.as_secs_f64();
                self.rates = Rates {
                    media: delta[0] as f64 * scale,
                    rtx: delta[1] as f64 * scale,
                    fec: delta[2] as f64 * scale,
                };
                self.sampled = None;
                self.baseline = Some((now, self.totals));
            }
        } else {
            self.baseline = Some((now, self.totals));
        }
        if self
            .sampled
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_millis(300))
        {
            self.sampled = None;
        }
        if queue >= QUEUE_ENTER_THRESHOLD {
            self.queue_enter.get_or_insert(now);
        } else {
            self.queue_enter = None;
        }
        if queue >= QUEUE_WARNING_THRESHOLD {
            self.recovery_queue_warn.get_or_insert(now);
        } else {
            self.recovery_queue_warn = None;
        }
        let queue_pressure = queue >= QUEUE_IMMEDIATE_ENTER_THRESHOLD
            || self
                .queue_enter
                .is_some_and(|at| now.saturating_duration_since(at) >= QUEUE_ENTER_HOLD);
        let recovery_queue_paused = self
            .recovery_queue_warn
            .is_some_and(|at| now.saturating_duration_since(at) >= RECOVERY_QUEUE_PAUSE_HOLD);
        let congested = delay || pressure || queue_pressure;
        let quiet = !delay && !pressure && queue <= QUEUE_EXIT_THRESHOLD;
        if congested && self.state != 1 {
            self.state = 1;
            self.recovery_safe = None;
            self.recovery_cap = 0.0;
            self.evidence = loss >= FEC_SUPPRESS_LOSS_RATIO
                || self
                    .nack
                    .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(1));
        } else if self.state == 1 && quiet {
            self.state = 2;
            self.recovery_cap = self.floor();
            self.recovery_tick = now;
            self.recovery_safe = None;
        }
        if self.state != 0 && loss >= FEC_SUPPRESS_LOSS_RATIO {
            self.evidence = true;
        }
        if loss == 0.0 {
            self.demand = 0.0;
        } else if self.suppressed {
            // While FEC is suppressed, fec_source stops updating self.demand;
            // keep demand proportional to current BWE/loss so a BWE drop does not
            // permanently lock suppressed = true against stale high-BWE demand.
            self.demand = self
                .demand
                .min((self.bwe * loss.clamp(0.05, 0.35)).max(0.0));
        }
        if self.state == 2 {
            if delay || pressure || recovery_queue_paused {
                self.recovery_safe = None;
            } else if now.saturating_duration_since(self.recovery_tick)
                >= Duration::from_millis(500)
            {
                self.recovery_tick = now;
                let demand = self.demand.max(self.rates.rtx + self.rates.fec);
                if self.sampled.is_none() || self.rates.media + demand <= self.bwe {
                    self.recovery_cap =
                        (self.recovery_cap + (self.bwe * 0.1).min(500_000.0)).min(self.bwe);
                    if demand <= self.recovery_cap {
                        let at = *self.recovery_safe.get_or_insert(now);
                        if now.saturating_duration_since(at) >= Duration::from_secs(5) {
                            self.state = 0;
                            self.evidence = false;
                        }
                    } else {
                        self.recovery_safe = None;
                    }
                } else {
                    self.recovery_safe = None;
                }
            }
        }
        if !self.network || self.bwe == 0.0 {
            self.overuse.clear();
            self.safe = None;
            self.fec_recovery = false;
            self.fec_recovery_pause_until = None;
        } else if self.suppressed {
            let safe = self.state == 0
                && quiet
                && self.sampled.is_some()
                && self.rates.media + self.demand.max(self.rates.rtx) <= self.bwe * 0.9;
            if safe {
                let at = *self.safe.get_or_insert(now);
                if now.saturating_duration_since(at) >= FEC_RESUME_HOLD {
                    self.suppressed = false;
                    self.safe = None;
                    self.overuse.clear();
                    // Official 4.51 `StreamProtectionBudgetController` (`0x18038D2FC`, `0x180391940`):
                    // resume FEC through a graduated cap ramp instead of unlocking 100% immediately.
                    self.fec_recovery = true;
                    self.fec_recovery_ratio = FEC_RECOVERY_INITIAL_RATIO;
                    self.fec_recovery_tick = now;
                    self.fec_recovery_backoff = FEC_RECOVERY_BACKOFF_INITIAL;
                    self.fec_recovery_pause_until = None;
                }
            } else {
                self.safe = None;
            }
        } else if self.state != 0 && self.evidence && self.sampled.is_some() {
            let duration = self.overuse.iter().map(|s| s.0).sum::<Duration>();
            let baseline = self
                .overuse
                .iter()
                .map(|s| s.3 * s.0.as_secs_f64())
                .sum::<f64>();
            if duration >= FEC_SUPPRESS_HOLD
                && baseline > 0.0
                && self
                    .overuse
                    .iter()
                    .map(|s| s.1 * s.0.as_secs_f64())
                    .sum::<f64>()
                    >= baseline * 0.95
                && self
                    .overuse
                    .iter()
                    .map(|s| s.2 * s.0.as_secs_f64())
                    .sum::<f64>()
                    >= baseline * 1.05
            {
                self.suppressed = true;
                self.fec_recovery = false;
                self.fec_recovery_pause_until = None;
                self.overuse.clear();
            }
        } else {
            self.overuse.clear();
        }
        if self.fec_recovery {
            if !self.network || self.bwe == 0.0 || self.suppressed || self.strategy {
                self.fec_recovery = false;
                self.fec_recovery_pause_until = None;
            } else if self.state != 0 || delay || pressure || recovery_queue_paused {
                let already_paused = self
                    .fec_recovery_pause_until
                    .is_some_and(|until| now < until);
                if !already_paused {
                    self.fec_recovery_pause_until = Some(now + self.fec_recovery_backoff);
                    self.fec_recovery_backoff =
                        (self.fec_recovery_backoff * 2).min(FEC_RECOVERY_BACKOFF_MAX);
                }
                self.fec_recovery_tick = now;
            } else if self
                .fec_recovery_pause_until
                .is_none_or(|until| now >= until)
            {
                self.fec_recovery_pause_until = None;
                if now.saturating_duration_since(self.fec_recovery_tick)
                    >= FEC_RECOVERY_RAMP_INTERVAL
                {
                    self.fec_recovery_tick = now;
                    let safe_total = self.bwe * (1.0 - FEC_SAFETY_MARGIN_RATIO);
                    let total_rate = self.rates.media + self.rates.rtx + self.rates.fec;
                    if self.sampled.is_none() || total_rate <= safe_total {
                        self.fec_recovery_ratio =
                            (self.fec_recovery_ratio + FEC_RECOVERY_STEP_RATIO).min(1.0);
                        self.fec_recovery_backoff = FEC_RECOVERY_BACKOFF_INITIAL;
                        if self.fec_recovery_ratio >= FEC_RECOVERY_COMPLETE_RATIO {
                            self.fec_recovery = false;
                        }
                    }
                }
            }
        }
        // CongestionStrategy uses detector pressure, not a lone jitter sample.
        if self
            .buckets
            .back()
            .is_none_or(|b| now.duration_since(b.at) >= Duration::from_secs(1))
        {
            self.buckets.push_back(Bucket {
                at: now,
                pressure: Duration::ZERO,
                count: 0,
                target: 0.0,
                payload: 0.0,
                loss: 0.0,
            });
            while self.buckets.len() > 90 {
                self.buckets.pop_front();
            }
        }
        if let Some(bucket) = self.buckets.back_mut() {
            if self.last_pressure {
                bucket.pressure += elapsed;
            }
            bucket.count += 1;
            bucket.target += self.bwe;
            bucket.payload += self.rates.media;
            bucket.loss += loss;
        }
        self.last_pressure = pressure;
        let sample: Vec<_> = self.buckets.iter().rev().skip(1).take(5).collect();
        if sample.len() == 5 {
            let target = sample
                .iter()
                .map(|b| b.target / f64::from(b.count.max(1)))
                .sum::<f64>()
                / 5.0;
            let payload = sample
                .iter()
                .map(|b| b.payload / f64::from(b.count.max(1)))
                .sum::<f64>()
                / 5.0;
            let loss = sample
                .iter()
                .map(|b| b.loss / f64::from(b.count.max(1)))
                .sum::<f64>()
                / 5.0;
            let all = sample
                .iter()
                .all(|b| b.pressure >= Duration::from_millis(200));
            let any = sample
                .iter()
                .any(|b| b.pressure >= Duration::from_millis(200));
            if !self.strategy && all && target <= 330_000.0 && loss >= 0.12 {
                self.hold = if self
                    .exited
                    .is_some_and(|at| now.duration_since(at) < Duration::from_secs(12))
                {
                    (self.hold * 2).min(Duration::from_secs(300))
                } else {
                    Duration::from_secs(30)
                };
                self.strategy = true;
                self.entered = Some(now);
            } else if self.strategy
                && (payload > 450_000.0
                    || (!any
                        && self
                            .entered
                            .is_some_and(|at| now.duration_since(at) >= self.hold)))
            {
                self.strategy = false;
                self.entered = None;
                self.exited = Some(now);
            }
        }
    }
    fn floor(&self) -> f64 {
        if self.evidence {
            self.demand.max(self.bwe * 0.2).min(self.bwe)
        } else if self.sampled.is_some() {
            (self.bwe - self.rates.media).max(0.0) + self.bwe * 0.2
        } else {
            self.bwe * 0.2
        }
    }
    fn allowance(&self) -> usize {
        let rate = if self.suppressed {
            self.bwe * 0.2
        } else if self.state == 1 {
            self.floor()
        } else if self.state == 2 {
            self.recovery_cap.max(self.floor()).min(self.bwe)
        } else if self.sampled.is_some() && self.bwe > self.rates.media {
            self.bwe - self.rates.media
        } else {
            self.bwe * 0.5
        };
        (rate.max(0.0) / 16.0) as usize
    }
    fn reserve(&mut self, bytes: usize, limit: usize, emergency: bool) -> u64 {
        self.next = self.next.wrapping_add(1).max(1);
        self.reserved = self.reserved.saturating_add(bytes);
        self.reservations.insert(
            self.next,
            Reservation {
                bytes,
                limit,
                emergency,
            },
        );
        self.next
    }
    pub fn reserve_fec(&mut self, count: usize, size: usize) -> (usize, u64) {
        self.roll(Instant::now());
        if !self.network || self.suppressed || self.strategy || size == 0 {
            return (0, 0);
        }
        let mut limit = self.allowance();
        if self.fec_recovery {
            let recovery_limit = ((self.bwe * self.fec_recovery_ratio).max(0.0) / 16.0) as usize;
            limit = limit.min(recovery_limit);
        }
        let count = if self.state == 0 && !self.fec_recovery {
            count
        } else {
            count.min(limit.saturating_sub(self.used + self.reserved) / size)
        };
        if count == 0 {
            return (0, 0);
        }
        (count, self.reserve(count * size, limit, false))
    }
    pub fn reserve_rtx(&mut self, bytes: usize, previous: u32, keyframe: bool) -> Option<u64> {
        self.roll(Instant::now());
        if !self.network {
            return None;
        }
        let limit = self.allowance();
        let enough = bytes <= limit.saturating_sub(self.used + self.reserved);
        if self.state == 0 && !self.suppressed || enough {
            return Some(self.reserve(bytes, limit, false));
        }
        let eligible = if keyframe {
            previous < 2
        } else {
            previous == 0 || (!self.suppressed && previous < 2)
        };
        if !eligible {
            return None;
        }
        // Bound emergency RTX so heavy congestion / QoS policing cannot trigger
        // an unbounded 2x-3x retransmission amplification storm.
        let emergency_cap = if keyframe {
            limit.saturating_mul(3).max(32_000)
        } else {
            limit.saturating_mul(2).max(12_000)
        };
        if self
            .used
            .saturating_add(self.reserved)
            .saturating_add(bytes)
            <= emergency_cap
        {
            Some(self.reserve(bytes, limit, true))
        } else {
            None
        }
    }
    pub fn finish(&mut self, id: u64, actual: usize) {
        let Some(reservation) = self.reservations.remove(&id) else {
            return;
        };
        self.reserved = self.reserved.saturating_sub(reservation.bytes);
        let before = self.used;
        self.used = self.used.saturating_add(actual);
        let debt = if reservation.emergency {
            self.used
                .saturating_sub(reservation.limit)
                .saturating_sub(before.saturating_sub(reservation.limit))
        } else {
            actual.saturating_sub(reservation.bytes)
        };
        self.debt = self.debt.saturating_add(debt);
    }
    pub fn media_rate(&self, total: u32) -> u32 {
        let now = Instant::now();
        let sent = self
            .media_samples
            .iter()
            .filter(|(at, _)| now.duration_since(*at) < Duration::from_secs(1))
            .fold([0u64; 3], |mut sum, (_, bytes)| {
                for i in 0..3 {
                    sum[i] += bytes[i];
                }
                sum
            });
        let all = sent.iter().sum::<u64>();
        let overhead = if all > 0 {
            (sent[1] + sent[2]) as f64 / all as f64
        } else {
            0.0
        };
        (f64::from(total) * (1.0 - overhead.min(0.5))) as u32
    }
    /// Successful media/RTX/FEC egress bytes, including accounted wire overhead.
    /// Diagnostic sampling must not reuse the short repair-budget rate window.
    pub fn sent_totals(&self) -> [u64; 3] {
        self.totals
    }
    pub fn fec_demand(&mut self, rate: f64) {
        self.demand = rate.max(0.0).min(self.bwe);
    }
    pub fn fec_enabled(&self) -> bool {
        self.network && !self.suppressed && !self.strategy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_thresholds_follow_451_profile() {
        let mut budget = Budget::default();
        budget.network(true);
        let t0 = Instant::now();

        // 150ms queue does NOT trigger congestion (4.51 enter threshold is 200ms).
        budget.update_at(
            t0,
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(150),
        );
        budget.update_at(
            t0 + Duration::from_millis(150),
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(150),
        );
        assert_eq!(budget.state, 0);

        // 220ms queue needs 100ms hold to enter congestion.
        budget.update_at(
            t0 + Duration::from_millis(200),
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(220),
        );
        assert_eq!(budget.state, 0);
        budget.update_at(
            t0 + Duration::from_millis(310),
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(220),
        );
        assert_eq!(budget.state, 1);

        // Quiet (<= 10ms) transitions to recovery (state 2).
        budget.update_at(
            t0 + Duration::from_millis(400),
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(5),
        );
        assert_eq!(budget.state, 2);

        // 300ms queue immediately re-enters congestion without 100ms hold.
        budget.update_at(
            t0 + Duration::from_millis(450),
            10_000_000,
            0.0,
            false,
            false,
            Duration::from_millis(300),
        );
        assert_eq!(budget.state, 1);
    }

    #[test]
    fn fec_suppression_requires_5s_sustained_overuse() {
        let mut budget = Budget::default();
        budget.network(true);
        let t0 = Instant::now();
        let bwe = 10_000_000u32;

        // Establish baseline at t0.
        budget.update_at(t0, bwe, 0.06, true, false, Duration::ZERO);

        // Feed 250ms ticks at media=9.8Mbps, fec=1.2Mbps (total=11Mbps >= 1.05 * bwe).
        // Bytes per 250ms: media = 306_250 B, fec = 37_500 B.
        for step in 1..=20 {
            budget.totals[0] += 306_250;
            budget.totals[2] += 37_500;
            budget.update_at(
                t0 + Duration::from_millis(step * 250),
                bwe,
                0.06,
                true,
                false,
                Duration::ZERO,
            );
            if step < 20 {
                assert!(
                    budget.fec_enabled(),
                    "FEC must not be suppressed before 5s hold (step={step})"
                );
            }
        }
        assert!(
            !budget.fec_enabled(),
            "FEC should be suppressed after 5s sustained overuse"
        );
    }

    #[test]
    fn fec_recovery_ramps_gradually_and_backs_off_on_queue_pressure() {
        let mut budget = Budget::default();
        budget.network(true);
        let t0 = Instant::now();
        let bwe = 10_000_000u32;
        budget.suppressed = true;
        budget.bwe = f64::from(bwe);
        budget.baseline = Some((t0, [0; 3]));

        // Quiet & safe traffic (media = 6Mbps <= 0.9 * 10Mbps) for 5s -> exits suppression into FEC recovery ramp.
        for step in 1..=22 {
            budget.totals[0] += 187_500; // 6 Mbps over 250ms
            budget.update_at(
                t0 + Duration::from_millis(step * 250),
                bwe,
                0.0,
                false,
                false,
                Duration::ZERO,
            );
        }
        assert!(!budget.suppressed);
        assert!(budget.fec_recovery);
        assert!((budget.fec_recovery_ratio - 0.02).abs() < 1e-6);

        // 1s later in quiet conditions -> ratio steps up by +0.02 to 0.04.
        let t_resume = t0 + Duration::from_millis(22 * 250);
        for step in 1..=4 {
            budget.totals[0] += 187_500;
            budget.update_at(
                t_resume + Duration::from_millis(step * 250),
                bwe,
                0.0,
                false,
                false,
                Duration::ZERO,
            );
        }
        assert!((budget.fec_recovery_ratio - 0.04).abs() < 1e-6);

        // Queue warning >= 30ms sustained for 250ms pauses ramp with 2s backoff;
        // a single 50ms tick must NOT trigger backoff prematurely.
        let t_warn = t_resume + Duration::from_secs(1);
        budget.update_at(
            t_warn + Duration::from_millis(50),
            bwe,
            0.0,
            false,
            false,
            Duration::from_millis(40),
        );
        assert!(
            budget.fec_recovery_pause_until.is_none(),
            "single queue-warning sample must wait for 250ms hysteresis hold"
        );
        budget.update_at(
            t_warn + Duration::from_millis(320),
            bwe,
            0.0,
            false,
            false,
            Duration::from_millis(40),
        );
        assert!(budget.fec_recovery_pause_until.is_some());
        assert_eq!(budget.fec_recovery_backoff, Duration::from_secs(4));
    }

    #[test]
    fn low_rate_updates_media_rate_and_decays_suppressed_demand() {
        let mut budget = Budget::default();
        budget.network(true);
        let t0 = Instant::now();
        budget.baseline = Some((t0, [0; 3]));
        // Send 5 Mbps over 250ms -> rates.media = 5 Mbps, high FEC demand = 4 Mbps.
        budget.totals[0] += 156_250;
        budget.update_at(
            t0 + Duration::from_millis(250),
            20_000_000,
            0.20,
            false,
            false,
            Duration::ZERO,
        );
        budget.fec_demand(4_000_000.0);
        assert!(budget.rates.media > 4_000_000.0);

        // Stream collapses to static desktop (< 12KB in 400ms) while suppressed at 4 Mbps BWE & 0% loss.
        budget.suppressed = true;
        budget.update_at(
            t0 + Duration::from_millis(650),
            4_000_000,
            0.0,
            false,
            false,
            Duration::ZERO,
        );
        assert!(
            budget.rates.media < 100_000.0,
            "rates.media must decay on low-traffic 300ms span, got {}",
            budget.rates.media
        );
        assert_eq!(budget.demand, 0.0, "zero loss must clear stale FEC demand");

        // Even with 10% loss while suppressed at 4 Mbps, stale 4 Mbps demand is bounded by bwe * loss.
        budget.fec_demand(4_000_000.0);
        budget.update_at(
            t0 + Duration::from_millis(900),
            4_000_000,
            0.10,
            false,
            false,
            Duration::ZERO,
        );
        assert!(
            budget.demand <= 400_000.0 + 1.0,
            "suppressed demand must be bounded by current bwe * loss, got {}",
            budget.demand
        );
    }

    #[test]
    fn congested_emergency_rtx_respects_debt_cap() {
        let mut budget = Budget::default();
        budget.network(true);
        let t0 = Instant::now();
        // Severe congestion at 300 kbps with FEC suppressed: allowance = 300_000 * 0.2 / 16 = 3750 B.
        budget.suppressed = true;
        budget.update_at(t0, 300_000, 0.50, true, true, Duration::from_millis(320));
        assert_eq!(budget.state, 1);

        // First consume regular allowance (3750 B), then verify emergency behavior.
        let mut regular = 0usize;
        while budget.used < budget.allowance() {
            let id = budget
                .reserve_rtx(1_200, 0, false)
                .expect("within regular allowance");
            budget.finish(id, 1_200);
            regular += 1;
        }
        assert_eq!(regular, 4);

        // Once over regular allowance during suppression, second-attempt non-keyframe retries
        // are rejected, while first-attempt emergency packets succeed up to the 12KB debt cap.
        assert!(budget.reserve_rtx(1_200, 1, false).is_none());
        let mut approved = 0usize;
        for _ in 0..40 {
            if let Some(id) = budget.reserve_rtx(1_200, 0, false) {
                budget.finish(id, 1_200);
                approved += 1;
            }
        }
        assert!(
            approved > 0 && approved <= 6,
            "emergency non-keyframe RTX must allow isolated rescue but cap storms (approved={approved})"
        );

        // Keyframe packets retain higher emergency headroom up to 32KB cap, then also cap cleanly.
        let mut kf_approved = 0usize;
        for _ in 0..40 {
            if let Some(id) = budget.reserve_rtx(1_200, 0, true) {
                budget.finish(id, 1_200);
                kf_approved += 1;
            }
        }
        assert!(
            kf_approved > 0 && kf_approved <= 20,
            "emergency keyframe RTX must be bounded (kf_approved={kf_approved})"
        );
    }
}
