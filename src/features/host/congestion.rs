//! Sender transport feedback -> GoogCC. Times are taken at actual packet egress.
use goog_cc::{
    AlrDetectorConfig, GoogCcConfig, GoogCcNetworkController,
    experiments::FieldTrials,
    network_control::{NetworkControllerConfig, NetworkControllerInterface},
    transport::*,
    units::{DataRate, DataSize, TimeDelta, Timestamp},
};
use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};
use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
    PacketStatusChunk, SymbolTypeTcc, TransportLayerCc,
};

/// Configure the effective GoogCC parameters for the verified UU 4.51 sender path
/// (`streamer.dll` active FieldTrials at `0x181260ff0`).
fn field_trials() -> FieldTrials {
    let mut field_trials = FieldTrials::default();
    // Robust throughput estimator stays OFF; Bayesian BitrateEstimator uses 500ms initial window.
    field_trials.robust_throughput_estimator_settings.enabled = false;
    field_trials.rapid_recovery_experiment = true;
    field_trials.no_bitrate_increase_in_alr = false;
    field_trials.add_pacing_to_congestion_window_pushback = true;
    // UU 4.51.0.7252: `WebRTC-ProbingScreenshareBwe/1.6,6,80,95,-60,3/`.
    field_trials.alr_detector_parameters = AlrDetectorConfig {
        bandwidth_usage_ratio: 0.80,
        start_budget_level_ratio: 0.95,
        stop_budget_level_ratio: -0.60,
    };
    // UU 4.51.0.7252: `WebRTC-VideoRateControl/probe_max_allocation:true/`,
    // `WebRTC-Bwe-SkipInitialProbing/Enabled/`, `WebRTC-Bwe-SkipMidCallProbing/Enabled/`.
    field_trials.probing_configuration.probe_max_allocation = true;
    field_trials.probing_configuration.skip_initial_probing = true;
    field_trials.probing_configuration.skip_mid_call_probing = true;
    field_trials.probing_configuration.probe_initial_allocation = true;
    // Controlled non-ALR recovery probing: gentle 1.6x single micro-burst every 4s
    // ONLY when clean (no delay overuse, no link pressure, low queue & low loss)
    // and well below ceiling (<75%), avoiding 40s 1.08x/s crawls on continuous motion.
    field_trials.probing_configuration.recovery_probe_interval = TimeDelta::from_seconds(4);
    field_trials.probing_configuration.recovery_probe_scale = 1.6;
    field_trials
        .probing_configuration
        .recovery_probe_max_fraction = 0.75;
    field_trials.min_alloc_as_lower_bound = false;
    field_trials.ignore_probes_lower_than_network_state_estimate = false;
    field_trials.limit_probes_lower_than_throughput_estimate = false;
    // UU 4.51.0.7252: `WebRTC-Bwe-SafeResetOnRouteChange/Enabled,ack/`.
    field_trials.safe_reset_on_route_change.enabled = true;
    field_trials.safe_reset_on_route_change.ack = true;
    field_trials.loss_based_control.enabled = false;
    field_trials.loss_based_bwe_v2.enabled = false;
    // UU 4.51.0.7252: `LossObservationBand` (`loss_observation_band.cc` `0x18074DCBA`).
    field_trials.loss_observation_band = true;
    field_trials
}

pub(crate) struct Controller {
    core: GoogCcNetworkController,
    origin: Instant,
    maximum: u32,
    bounds: super::parameters::Bounds,
    video_configured: bool,
    sequence: i64,
    history: BTreeMap<i64, Tracked>,
    flight: usize,
    reference: Option<i64>,
    remote_offset: Option<i64>,
    available: bool,
    generation: u64,
    route_at: Timestamp,
    pub target: u32,
    pub pacing: u32,
    pub loss: f64,
    pub rtt: TimeDelta,
    pub cwnd: usize,
    pub cwnd_reduce_ratio: f64,
    pub probes: VecDeque<ProbeClusterConfig>,
    pressure: Pressure,
    burst: super::burst::Burst,
    pub feedback_count: u64,
}
struct Tracked {
    packet: SentPacket,
    reported: Option<bool>,
    burst: Option<u64>,
}

impl Controller {
    pub fn new(bounds: super::parameters::Bounds) -> Self {
        let maximum = bounds.network_maximum();
        let field_trials = field_trials();
        let at = Timestamp::from_micros(1_000_000);
        // ALR 判定阈值只有 alr_detector_parameters 会被读到，打出来免得再有人
        // 以为 field_trials 里那组 screenshare 参数有效。
        tracing::info!(
            maximum_bps = maximum,
            startup_bps = bounds.initial,
            alr_usage_ratio = field_trials.alr_detector_parameters.bandwidth_usage_ratio,
            alr_start_ratio = field_trials
                .alr_detector_parameters
                .start_budget_level_ratio,
            alr_stop_ratio = field_trials.alr_detector_parameters.stop_budget_level_ratio,
            alr_interval_ms = field_trials.probing_configuration.alr_interval.ms(),
            alr_scale = field_trials.probing_configuration.alr_scale,
            "host congestion controller created"
        );
        let core = GoogCcNetworkController::new(
            NetworkControllerConfig {
                field_trials,
                constraints: constraints(at, maximum, Some(bounds.initial)),
                stream_based_config: StreamsConfig {
                    at_time: at,
                    pacing_factor: Some(1.6),
                    requests_alr_probing: Some(true),
                    max_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(maximum.into())),
                    min_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(
                        bounds.reservation.into(),
                    )),
                    ..Default::default()
                },
            },
            GoogCcConfig {
                feedback_only: true,
            },
        );
        Self {
            core,
            origin: Instant::now(),
            maximum,
            bounds,
            video_configured: bounds.maximum > 0,
            sequence: rand::random::<u16>().into(),
            history: BTreeMap::new(),
            flight: 0,
            reference: None,
            remote_offset: None,
            available: false,
            generation: 0,
            route_at: at,
            target: bounds.initial,
            pacing: bounds.initial.saturating_mul(16) / 10,
            loss: 0.0,
            rtt: TimeDelta::from_millis(50),
            cwnd: usize::MAX,
            cwnd_reduce_ratio: 0.,
            probes: VecDeque::new(),
            pressure: Pressure::default(),
            burst: super::burst::Burst::default(),
            feedback_count: 0,
        }
    }
    fn now(&self) -> Timestamp {
        Timestamp::from_micros(
            1_000_000
                + self
                    .origin
                    .elapsed()
                    .as_micros()
                    .min(i64::MAX as u128 - 1_000_000) as i64,
        )
    }
    fn apply(&mut self, update: NetworkControlUpdate) {
        if let Some(rate) = update.target_rate {
            let previous = self.target;
            self.target = rate.target_rate.bps_or(0).clamp(0, self.maximum as i64) as u32;
            self.cwnd_reduce_ratio = rate.cwnd_reduce_ratio.clamp(0., 1.);
            self.loss = f64::from(rate.network_estimate.loss_rate_ratio).clamp(0.0, 1.0);
            if rate.network_estimate.round_trip_time.is_finite() {
                self.rtt = rate.network_estimate.round_trip_time;
            }
            if self.target != previous {
                // ALR 状态和「限制估计值的原因」决定这次探测能不能发出去：探测被
                // 静默抑制时（probe_controller.rs:576 里 DelayBasedLimitedDelay-
                // Increased），只有这两项能说明为什么。
                let (alr, cause) = self.core.probing_state();
                tracing::debug!(
                    target_bps = self.target,
                    previous_bps = previous,
                    bounded_target_bps = self.core.bounded_target_rate().bps_or(0),
                    alr,
                    cause = ?cause,
                    delay_state = ?self.core.delay_state(),
                    loss = self.loss,
                    rtt_ms = self.rtt.ms(),
                    "host bandwidth estimate changed"
                );
            }
            if previous >= 600_000 && self.target < previous / 2 {
                tracing::info!(
                    previous_bps = previous,
                    target_bps = self.target,
                    bounded_target_bps = self.core.bounded_target_rate().bps_or(0),
                    loss = self.loss,
                    rtt_ms = self.rtt.ms(),
                    delay_overuse = self.delay_overuse(),
                    link_pressure = self.link_pressure(),
                    cwnd_reduce_ratio = self.cwnd_reduce_ratio,
                    "host bandwidth estimate dropped"
                );
            }
        }
        if let Some(pacer) = update.pacer_config {
            self.pacing = pacer
                .data_rate()
                .bps_or(self.maximum as i64)
                .clamp(1, u32::MAX as i64) as u32;
        }
        if let Some(cwnd) = update.congestion_window {
            self.cwnd = cwnd.bytes_or(i64::MAX).max(0) as usize;
        }
        self.probes.extend(update.probe_cluster_configs);
    }
    pub fn network(&mut self, available: bool) {
        if self.available == available {
            return;
        }
        self.available = available;
        self.generation = self.generation.wrapping_add(1);
        let update = self.core.on_network_availability(NetworkAvailability {
            at_time: self.now(),
            network_available: available,
        });
        self.apply(update);
        if !available {
            self.probes.clear();
        }
    }
    pub fn route_changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.route_at = self.now();
        let update = self.core.on_network_route_change(NetworkRouteChange {
            at_time: self.now(),
            constraints: constraints(self.now(), self.maximum, Some(self.bounds.initial)),
        });
        self.history.clear();
        self.flight = 0;
        self.reference = None;
        self.remote_offset = None;
        self.pressure = Pressure::default();
        self.burst = super::burst::Burst::default();
        self.probes.clear();
        self.apply(update);
    }
    pub fn configure(&mut self, bounds: super::parameters::Bounds, video: bool) {
        // File/audio connections may attach their first video later. Seed that
        // first video once, but never treat a quality/FPS revision as a route
        // change: a starting_rate overwrites both live bandwidth estimators.
        let start = (video && !self.video_configured).then_some(bounds.initial);
        self.video_configured |= video;
        if bounds == self.bounds && start.is_none() {
            return;
        }
        let maximum = bounds.network_maximum();
        self.maximum = maximum;
        self.bounds = bounds;
        let update = self
            .core
            .on_target_rate_constraints(constraints(self.now(), maximum, start));
        self.apply(update);
        let update = self.core.on_streams_config(StreamsConfig {
            at_time: self.now(),
            max_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(maximum.into())),
            min_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(
                bounds.reservation.into(),
            )),
            ..Default::default()
        });
        self.apply(update);
    }
    pub fn estimates(&self) -> (u32, u32, f64, u64) {
        (
            self.target,
            self.core
                .bounded_target_rate()
                .bps_or(0)
                .clamp(0, self.maximum as i64) as u32,
            self.loss,
            self.generation,
        )
    }
    pub fn next_sequence(&mut self) -> i64 {
        let seq = self.sequence;
        self.sequence += 1;
        seq
    }
    pub fn sent(
        &mut self,
        sequence: i64,
        bytes: usize,
        pacing: PacedPacketInfo,
        burst: Option<u64>,
        audio: bool,
    ) {
        let now = self.now();
        if let Some(group) = burst {
            self.burst.sent(group, sequence, bytes, now.us());
        }
        let sent = SentPacket {
            audio,
            send_time: now,
            size: DataSize::from_bytes(bytes as i64),
            pacing_info: pacing,
            sequence_number: sequence,
            data_in_flight: DataSize::from_bytes(self.flight as i64),
            ..Default::default()
        };
        self.flight = self.flight.saturating_add(bytes);
        self.history.insert(
            sequence,
            Tracked {
                packet: sent,
                reported: None,
                burst,
            },
        );
        while self.history.first_key_value().is_some_and(|(_, p)| {
            self.history.len() > 32768 || (now - p.packet.send_time) > TimeDelta::from_seconds(10)
        }) {
            if let Some((_, old)) = self.history.pop_first() {
                if old.reported.is_none() {
                    self.flight = self.flight.saturating_sub(old.packet.size.bytes() as usize);
                }
            }
        }
        let update = self.core.on_sent_packet(sent);
        self.apply(update);
    }
    pub fn tick(&mut self, queued_bytes: usize) {
        self.burst.tick(self.now().us(), self.rtt.us().max(0));
        let queue_ms = if self.pacing > 0 {
            queued_bytes as f64 * 8_000.0 / f64::from(self.pacing)
        } else {
            0.0
        };
        let loss_ok = self.loss <= 0.04;
        let recovery_probe_allowed = self.available
            && self.pressure.state == 0
            && !self.delay_overuse()
            && loss_ok
            && queue_ms <= 20.0;
        self.core.set_recovery_probe_allowed(recovery_probe_allowed);
        let update = self.core.on_process_interval(ProcessInterval {
            at_time: self.now(),
            pacer_queue: Some(DataSize::from_bytes(queued_bytes as i64)),
        });
        self.apply(update);
    }
    pub fn burst_bytes(&self) -> usize {
        self.burst.bytes
    }
    pub fn delay_overuse(&self) -> bool {
        self.core.delay_state() == BandwidthUsage::Overusing
    }
    pub fn probe_is_current(&self, cluster: &ProbeClusterConfig) -> bool {
        self.available
            && cluster.at_time >= self.route_at
            && self.now() - cluster.at_time <= TimeDelta::from_seconds(5)
    }
    pub fn link_pressure(&self) -> bool {
        self.pressure.state == 2
    }
    pub fn congested(&self) -> bool {
        self.pressure.state != 0 || self.delay_overuse()
    }
    pub fn feedback(&mut self, feedback: &TransportLayerCc) {
        if feedback.packet_status_count == 0 {
            return;
        }
        let now = self.now();
        let mut statuses = Vec::with_capacity(feedback.packet_status_count as usize);
        for chunk in &feedback.packet_chunks {
            let remaining = feedback.packet_status_count as usize - statuses.len();
            match chunk {
                PacketStatusChunk::RunLengthChunk(c) => statuses.extend(std::iter::repeat_n(
                    c.packet_status_symbol,
                    remaining.min(c.run_length as usize),
                )),
                PacketStatusChunk::StatusVectorChunk(c) => {
                    statuses.extend(c.symbol_list.iter().copied().take(remaining))
                }
            }
            if statuses.len() == feedback.packet_status_count as usize {
                break;
            }
        }
        if statuses.len() != feedback.packet_status_count as usize {
            return;
        }
        let delta_count = statuses
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    SymbolTypeTcc::PacketReceivedSmallDelta
                        | SymbolTypeTcc::PacketReceivedLargeDelta
                )
            })
            .count();
        if delta_count != feedback.recv_deltas.len() {
            return;
        }
        let base = unwrap(feedback.base_sequence_number.into(), 16, self.sequence - 1);
        let has_match = statuses.iter().enumerate().any(|(index, status)| {
            let received = *status != SymbolTypeTcc::PacketNotReceived;
            self.history
                .get(&(base + index as i64))
                .is_some_and(|stored| {
                    stored.reported != Some(true) && stored.reported != Some(received)
                })
        });
        if !has_match {
            return;
        }
        let reference = unwrap(
            feedback.reference_time as i64,
            24,
            self.reference.unwrap_or(feedback.reference_time as i64),
        );
        self.reference = Some(reference);
        let mut delta_sum: i64 = 0;
        let mut min_delta: i64 = 0;
        for d in &feedback.recv_deltas {
            delta_sum = delta_sum.saturating_add(d.delta);
            min_delta = min_delta.min(delta_sum);
        }
        let min_offset =
            0i64.saturating_sub(reference.saturating_mul(64_000).saturating_add(min_delta));
        let anchor = (now.us() - reference.saturating_mul(64_000) - delta_sum).max(min_offset);
        let offset = match self.remote_offset {
            Some(existing) if existing >= min_offset => existing,
            _ => {
                self.remote_offset = Some(anchor);
                anchor
            }
        };
        let mut received_at = reference.saturating_mul(64_000).saturating_add(offset);
        let mut deltas = feedback.recv_deltas.iter();
        let mut packets = Vec::new();
        for (index, status) in statuses.into_iter().enumerate() {
            let received = status != SymbolTypeTcc::PacketNotReceived;
            if matches!(
                status,
                SymbolTypeTcc::PacketReceivedSmallDelta | SymbolTypeTcc::PacketReceivedLargeDelta
            ) {
                received_at += deltas.next().expect("validated TWCC delta count").delta;
            }
            let Some(stored) = self.history.get_mut(&(base + index as i64)) else {
                continue;
            };
            if stored.reported == Some(true) || stored.reported == Some(received) {
                continue;
            }
            if stored.reported.is_none() {
                self.flight = self
                    .flight
                    .saturating_sub(stored.packet.size.bytes() as usize);
            }
            stored.reported = Some(received);
            if let Some(group) = stored.burst {
                self.burst
                    .feedback(group, stored.packet.sequence_number, received, now.us());
            }
            if status == SymbolTypeTcc::PacketReceivedWithoutDelta {
                continue;
            }
            packets.push(PacketResult {
                sent_packet: stored.packet,
                receive_time: if received {
                    Timestamp::from_micros(received_at)
                } else {
                    Timestamp::plus_infinity()
                },
                ..Default::default()
            });
        }
        if packets.is_empty() {
            return;
        }
        // Expire unacknowledged packets covered by earlier lost TWCC reports
        // once a newer feedback window has moved past them beyond reorder
        // tolerance; otherwise lost RTCP feedback inflates self.flight for 10s
        // and trips false CWND frame drops.
        let max_reported_send = packets
            .iter()
            .map(|p| p.sent_packet.send_time)
            .max()
            .unwrap_or(now);
        let reorder_tolerance = self.rtt.max(TimeDelta::from_millis(500));
        let seq_cutoff = base.saturating_sub(64);
        for (&seq, stored) in self.history.range_mut(..base) {
            if stored.reported.is_none()
                && (seq < seq_cutoff
                    || max_reported_send - stored.packet.send_time >= reorder_tolerance)
            {
                self.flight = self
                    .flight
                    .saturating_sub(stored.packet.size.bytes() as usize);
                stored.reported = Some(false);
            }
        }
        self.feedback_count = self.feedback_count.saturating_add(1);
        packets.sort_by_key(|p| p.sent_packet.send_time);
        self.pressure.update(&packets);
        self.core
            .set_random_loss_no_backoff(self.pressure.random_loss);
        let update = self
            .core
            .on_transport_packets_feedback(TransportPacketsFeedback {
                feedback_time: now,
                data_in_flight: DataSize::from_bytes(self.flight as i64),
                packet_feedbacks: packets,
                sendless_arrival_times: Vec::new(),
            });
        self.apply(update);
    }
}
fn constraints(at_time: Timestamp, maximum: u32, start: Option<u32>) -> TargetRateConstraints {
    TargetRateConstraints {
        at_time,
        // UU product field trial PcFactoryDefaultBitrates/min:300 (kbps).
        min_data_rate: Some(DataRate::from_bits_per_sec(
            super::parameters::NETWORK_FLOOR.min(maximum).into(),
        )),
        max_data_rate: Some(DataRate::from_bits_per_sec(maximum.into())),
        starting_rate: start.map(|v| DataRate::from_bits_per_sec(v.into())),
    }
}
fn unwrap(value: i64, bits: u32, reference: i64) -> i64 {
    let modulus = 1i64 << bits;
    let mut extended = (reference & !(modulus - 1)) | value;
    if extended - reference > modulus / 2 {
        extended -= modulus;
    }
    if reference - extended > modulus / 2 {
        extended += modulus;
    }
    extended
}

#[derive(Default)]
struct Pressure {
    end: Option<i64>,
    groups: BTreeMap<i64, BTreeMap<i64, bool>>,
    state: u8,
    candidate: Option<i64>,
    confirmations: u32,
    last_pressure: Option<i64>,
    clear_at: Option<i64>,
    clear_count: u32,
    random_loss: bool,
}
impl Pressure {
    fn update(&mut self, packets: &[PacketResult]) {
        let previous = self.end;
        for packet in packets.iter().filter(|p| !p.sent_packet.audio) {
            let group = packet.sent_packet.send_time.us() / 100_000;
            if self.end.is_some_and(|end| group - end >= 100) {
                *self = Self::default();
            }
            self.end = Some(self.end.map_or(group, |end| end.max(group)));
            if self.end.is_some_and(|end| group < end - 20) {
                continue;
            }
            let received = self
                .groups
                .entry(group)
                .or_default()
                .entry(packet.sent_packet.sequence_number)
                .or_insert(false);
            *received |= packet.is_received();
        }
        let Some(end) = self.end else { return };
        while self
            .groups
            .first_key_value()
            .is_some_and(|(&group, _)| group < end - 20)
        {
            self.groups.pop_first();
        }
        if previous == Some(end) {
            return;
        }
        let now = end * 100_000;
        // Official 4.51 `LinkPressureDetector` (`0x180546C8C`) defaults:
        // PressureEnterThreshold=0.6, PressureKeepThreshold=0.5,
        // MinPressureLossRate=0.015, MinObservations=20, MinSentStdPackets=2.5,
        // MinLossVariance=2.5e-5, MinGroupSentCount=10, MinPearsonGroups=14,
        // MinWindowTotalSentCount=200.
        const MIN_PRESSURE_LOSS_RATE: f64 = 0.015;
        const MIN_SENT_STD_PACKETS: f64 = 2.5;
        const MIN_LOSS_VARIANCE: f64 = 2.5e-5;
        const PRESSURE_ENTER_THRESHOLD: f64 = 0.6;
        const PRESSURE_KEEP_THRESHOLD: f64 = 0.5;

        let window_stats: Vec<(u32, u32)> = self
            .groups
            .range(end - 20..end)
            .map(|(_, packets)| {
                (
                    packets.len() as u32,
                    packets.values().filter(|&&received| !received).count() as u32,
                )
            })
            .collect();
        let all_sent: u32 = window_stats.iter().map(|(s, _)| *s).sum();
        let all_lost: u32 = window_stats.iter().map(|(_, l)| *l).sum();
        let valid: Vec<(u32, u32)> = window_stats.into_iter().filter(|(s, _)| *s >= 10).collect();
        let total: u32 = valid.iter().map(|(s, _)| *s).sum();
        let mut correlation = None;
        let mut loss = if all_sent > 0 {
            all_lost as f64 / all_sent as f64
        } else {
            0.0
        };
        if valid.len() >= 14 && total >= 200 {
            let n = valid.len() as f64;
            let sent_mean = total as f64 / n;
            loss = valid
                .iter()
                .map(|(s, l)| *l as f64 / *s as f64)
                .sum::<f64>()
                / n;
            let (mut xx, mut yy, mut xy) = (0.0, 0.0, 0.0);
            for (sent, lost) in &valid {
                let x = *sent as f64 - sent_mean;
                let y = *lost as f64 / *sent as f64 - loss;
                xx += x * x;
                yy += y * y;
                xy += x * y;
            }
            if (xx / n).sqrt() >= MIN_SENT_STD_PACKETS
                && yy / n >= MIN_LOSS_VARIANCE
                && xx > 0.0
                && yy > 0.0
            {
                correlation = Some(xy / (xx * yy).sqrt());
            }
        }
        let low_loss =
            (valid.len() >= 14 && total >= 200 || all_sent >= 200) && loss < MIN_PRESSURE_LOSS_RATE;
        let over = !low_loss && correlation.is_some_and(|r| r > PRESSURE_ENTER_THRESHOLD);
        match self.state {
            0 if over => {
                self.state = 1;
                self.candidate = Some(now);
                self.confirmations = 1;
            }
            1 if over => {
                self.confirmations += 1;
                if self.confirmations >= 6 || self.candidate.is_some_and(|at| now - at >= 1_000_000)
                {
                    self.state = 2;
                    self.last_pressure = Some(now);
                    self.clear_at = None;
                    self.clear_count = 0;
                }
            }
            1 => {
                self.confirmations = 0;
                self.candidate = None;
                self.state = 0;
            }
            2 => {
                if low_loss {
                    let at = *self.clear_at.get_or_insert(now);
                    self.clear_count += 1;
                    if self.clear_count >= 8 || now - at >= 800_000 {
                        self.state = 0;
                    }
                } else {
                    self.clear_at = None;
                    self.clear_count = 0;
                    if correlation.is_some_and(|r| r > PRESSURE_KEEP_THRESHOLD) {
                        self.last_pressure = Some(now);
                    }
                }
                if self.last_pressure.is_some_and(|at| now - at >= 3_000_000) {
                    self.state = 0;
                }
            }
            _ => {}
        }
        if self.state == 2 || low_loss || loss < MIN_PRESSURE_LOSS_RATE {
            self.random_loss = false;
        } else if let Some(r) = correlation {
            self.random_loss = loss >= MIN_PRESSURE_LOSS_RATE && r < PRESSURE_ENTER_THRESHOLD;
        } else if loss >= 0.10 {
            self.random_loss = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bucket(group: i64, seq_start: i64, sent: usize, lost: usize) -> Vec<PacketResult> {
        let mut out = Vec::with_capacity(sent);
        for i in 0..sent {
            let received = i >= lost;
            out.push(PacketResult {
                sent_packet: SentPacket {
                    audio: false,
                    send_time: Timestamp::from_micros(group * 100_000 + (i as i64) * 500),
                    sequence_number: seq_start + i as i64,
                    ..Default::default()
                },
                receive_time: if received {
                    Timestamp::from_micros(group * 100_000 + 20_000 + (i as i64) * 500)
                } else {
                    Timestamp::plus_infinity()
                },
                ..Default::default()
            });
        }
        out
    }

    #[test]
    fn pressure_clears_random_loss_when_loss_returns_to_zero() {
        let mut p = Pressure::default();
        let mut seq = 1i64;
        // Feed 22 buckets with uncorrelated loss (~5% on small buckets, ~2% on large buckets -> r < 0)
        for g in 1..=22 {
            let (sent, lost) = if g % 2 == 0 { (25, 1) } else { (12, 1) };
            let pkts = make_bucket(g, seq, sent, lost);
            seq += sent as i64;
            p.update(&pkts);
        }
        assert_ne!(p.state, 2);
        assert!(
            p.random_loss,
            "uncorrelated >=1.5% loss should mark random_loss"
        );

        // Now feed clean 0% loss buckets; random_loss MUST clear even though loss variance == 0.
        for g in 23..=45 {
            let pkts = make_bucket(g, seq, 18, 0);
            seq += 18;
            p.update(&pkts);
        }
        assert!(
            !p.random_loss,
            "random_loss must clear when packet loss drops back to zero"
        );
    }

    #[test]
    fn pressure_enters_on_correlated_loss_and_clears_even_with_one_sparse_bucket() {
        let mut p = Pressure::default();
        let mut seq = 1i64;
        // Strongly positively correlated sent vs loss (small=12/0 lost, large=28/3 lost).
        for g in 1..=30 {
            let (sent, lost) = if g % 2 == 0 { (28, 3) } else { (12, 0) };
            let pkts = make_bucket(g, seq, sent, lost);
            seq += sent as i64;
            p.update(&pkts);
        }
        assert_eq!(
            p.state, 2,
            "correlated burst loss should enter link pressure"
        );

        // Feed clean 0% loss buckets, including one sparse bucket (<10 pkts) so valid.len() < 20.
        for g in 31..=65 {
            let sent = if g == 45 { 5 } else { 18 };
            let pkts = make_bucket(g, seq, sent, 0);
            seq += sent as i64;
            p.update(&pkts);
        }
        assert_eq!(
            p.state, 0,
            "link pressure should clear on sustained low loss even when one bucket is sparse"
        );
    }

    #[test]
    fn lost_twcc_report_expires_old_inflight_bytes() {
        use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
            RecvDelta, RunLengthChunk, StatusChunkTypeTcc,
        };
        let mut ctrl = Controller::new(super::super::parameters::Bounds {
            initial: 4_000_000,
            maximum: 20_000_000,
            reservation: 0,
            probe: 0,
        });
        // Send 100 packets, each 1200 bytes.
        let first_seq = ctrl.next_sequence();
        ctrl.sent(first_seq, 1200, PacedPacketInfo::default(), None, false);
        for _ in 1..100 {
            let seq = ctrl.next_sequence();
            ctrl.sent(seq, 1200, PacedPacketInfo::default(), None, false);
        }
        assert_eq!(ctrl.flight, 100 * 1200);

        // Simulate TWCC feedback for the first 70 packets being lost on the return path;
        // the next feedback arrives starting at base = first_seq + 70 (30 received packets).
        let fb = TransportLayerCc {
            sender_ssrc: 1,
            media_ssrc: 2,
            base_sequence_number: (first_seq + 70) as u16,
            packet_status_count: 30,
            reference_time: 100,
            fb_pkt_count: 2,
            packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                run_length: 30,
            })],
            recv_deltas: (0..30)
                .map(|_| RecvDelta {
                    type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                    delta: 250,
                })
                .collect(),
        };
        ctrl.feedback(&fb);
        // The oldest 6 packets (< base - 64) must have expired from flight, and
        // the 30 packets in [base..base+30) were reported -> remaining flight is 64 packets.
        assert_eq!(
            ctrl.flight,
            64 * 1200,
            "packets older than base-64 from a lost TWCC report must expire from in-flight accounting"
        );
    }

    #[test]
    fn unmatched_twcc_does_not_poison_remote_offset_and_large_deltas_stay_non_negative() {
        use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
            RecvDelta, RunLengthChunk, StatusChunkTypeTcc,
        };
        let mut ctrl = Controller::new(super::super::parameters::Bounds {
            initial: 4_000_000,
            maximum: 20_000_000,
            reservation: 0,
            probe: 0,
        });
        let seq = ctrl.next_sequence();
        ctrl.sent(seq, 1200, PacedPacketInfo::default(), None, false);

        // Unmatched TWCC sequence must not initialize reference or remote_offset.
        let unmatched = TransportLayerCc {
            sender_ssrc: 1,
            media_ssrc: 2,
            base_sequence_number: seq.wrapping_add(500) as u16,
            packet_status_count: 1,
            reference_time: 50_000,
            fb_pkt_count: 1,
            packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                run_length: 1,
            })],
            recv_deltas: vec![RecvDelta {
                type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                delta: 250,
            }],
        };
        ctrl.feedback(&unmatched);
        assert!(ctrl.reference.is_none());
        assert!(ctrl.remote_offset.is_none());

        // Matched TWCC with a large delta exceeding initial clock (> 1s) must clamp offset
        // so receive_time stays non-negative.
        let large_delta = TransportLayerCc {
            sender_ssrc: 1,
            media_ssrc: 2,
            base_sequence_number: seq as u16,
            packet_status_count: 1,
            reference_time: 100,
            fb_pkt_count: 2,
            packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                packet_status_symbol: SymbolTypeTcc::PacketReceivedLargeDelta,
                run_length: 1,
            })],
            recv_deltas: vec![RecvDelta {
                type_tcc_packet: SymbolTypeTcc::PacketReceivedLargeDelta,
                delta: 5_000_000,
            }],
        };
        ctrl.feedback(&large_delta);
        assert!(ctrl.remote_offset.is_some());
        let received_at =
            ctrl.reference.unwrap() * 64_000 + ctrl.remote_offset.unwrap() + 5_000_000;
        assert!(received_at >= 0);
    }
}
