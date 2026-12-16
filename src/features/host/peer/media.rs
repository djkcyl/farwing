//! One media stream's capture, encoder, RTP, RTCP and cancellation owners.
use super::capture_worker::capture_loop;
use super::{Published, maximum_header, video_timestamp};
use crate::features::host::{Lease, VideoConfig, capture, encoder, lock};
use anyhow::{Result, ensure};
use bytes::Bytes;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::{
    peer_connection::RTCPeerConnection,
    rtp::{header::Header, packet::Packet},
    rtp_transceiver::rtp_sender::RTCRtpSender,
};

pub(super) struct Timeline {
    started: Instant,
    ntp_anchor: (Instant, std::time::SystemTime),
    origin: u32,
    sequence: Arc<AtomicU16>,
    sent_packets: Arc<AtomicU64>,
    sent_octets: Arc<AtomicU64>,
}
impl Timeline {
    pub fn new() -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            started: now,
            ntp_anchor: (now, std::time::SystemTime::now()),
            origin: rand::random(),
            sequence: Arc::new(AtomicU16::new(rand::random())),
            sent_packets: Arc::new(AtomicU64::new(0)),
            sent_octets: Arc::new(AtomicU64::new(0)),
        })
    }
    pub(super) fn ntp_now(&self) -> u64 {
        webrtc::rtp::extension::abs_send_time_extension::unix2ntp(
            self.ntp_anchor.1 + self.ntp_anchor.0.elapsed(),
        )
    }
    pub(super) fn rtp_now(&self) -> u32 {
        self.origin
            .wrapping_add(((self.started.elapsed().as_micros() * 9) / 100) as u32)
    }
}
pub(super) fn spawn_rtcp_reader(
    sender: Arc<RTCRtpSender>,
    transport: crate::features::host::transport::Transport,
    timeline: Arc<Timeline>,
    request_keyframe: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut keyframes = crate::features::host::keyframe::Feedback::default();
        loop {
            let reports = tokio::select! { _ = cancel.cancelled() => break, r = sender.read_rtcp() => r };
            let reports = match reports {
                Ok((reports, _)) => reports,
                Err(webrtc::Error::Interceptor(webrtc::interceptor::Error::Rtcp(error))) => {
                    tracing::debug!(%error, "discarded malformed host video feedback");
                    continue;
                }
                Err(_) => break,
            };
            let params = sender.get_parameters().await;
            let mut reported_ssrcs = Vec::new();
            for r in &reports {
                let blocks = r
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::receiver_report::ReceiverReport>()
                    .map(|rr| rr.reports.as_slice())
                    .or_else(|| {
                        r.as_any()
                            .downcast_ref::<webrtc::rtcp::sender_report::SenderReport>()
                            .map(|sr| sr.reports.as_slice())
                    });
                if let Some(list) = blocks {
                    for b in list {
                        if !reported_ssrcs.contains(&b.ssrc) {
                            reported_ssrcs.push(b.ssrc);
                        }
                    }
                }
            }
            let compound_matches_sender = reported_ssrcs.len() == 1
                && params.encodings.iter().any(|e| e.ssrc == reported_ssrcs[0]);
            for report in reports {
                if let Some(nack) = report
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack>(
                    )
                {
                    transport.nack(nack);
                }
                if let Some(raw) = report
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::raw_packet::RawPacket>()
                    && let Some((ssrc, rtp_ts)) = crate::transport::rtc::parse_iwq_app_packet(&raw.0)
                    && (compound_matches_sender
                        || params.encodings.iter().any(|e| e.ssrc == ssrc))
                {
                    // Official streamer.dll `sub_18052DC68`: 90 kHz delta -> ms (< 10001 ms).
                    let delta_ticks = timeline.rtp_now().wrapping_sub(rtp_ts);
                    let latency_ms = if delta_ticks < 900_090 {
                        delta_ticks / 90
                    } else {
                        0
                    };
                    tracing::debug!(
                        ssrc,
                        rtp_ts,
                        latency_ms,
                        "host received RTCP APP iw-q end-to-end frame latency"
                    );
                }
                let reports = report
                    .as_any()
                    .downcast_ref::<webrtc::rtcp::receiver_report::ReceiverReport>()
                    .map(|r| r.reports.as_slice())
                    .or_else(|| {
                        report
                            .as_any()
                            .downcast_ref::<webrtc::rtcp::sender_report::SenderReport>()
                            .map(|r| r.reports.as_slice())
                    });
                if let Some(reports) = reports {
                    for report in reports {
                        if !params.encodings.iter().any(|e| e.ssrc == report.ssrc)
                            || report.last_sender_report == 0
                        {
                            continue;
                        }
                        let now = (timeline.ntp_now() >> 16) as u32;
                        let rtt = now
                            .wrapping_sub(report.last_sender_report)
                            .wrapping_sub(report.delay);
                        if rtt < 0x80000000 {
                            transport.remote_report(
                                report.fraction_lost,
                                Duration::from_micros(u64::from(rtt) * 1_000_000 / 65536),
                            );
                        }
                    }
                }
                if params.encodings.first().is_some_and(|encoding| {
                    keyframes.accept(report.as_ref(), encoding.ssrc, Instant::now())
                }) {
                    request_keyframe.store(true, Ordering::Release);
                }
            }
        }
    })
}

pub(super) struct Worker {
    cancel: CancellationToken,
    encode_cancel: Arc<AtomicBool>,
    source_missing: Arc<AtomicBool>,
    first_frame: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    capture: Option<std::thread::JoinHandle<()>>,
}
impl Worker {
    pub(super) fn spawn(
        index: usize,
        capture_index: u16,
        timeline: Arc<Timeline>,
        connection: Arc<RTCPeerConnection>,
        track: Arc<crate::features::host::track::VideoTrack>,
        sender: Arc<RTCRtpSender>,
        screen: capture::Screen,
        handle: Lease,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        business_ready: Arc<AtomicBool>,
        config: Arc<Mutex<VideoConfig>>,
        negotiated: Arc<crate::features::host::format::Negotiated>,
        transport: crate::features::host::transport::Transport,
        publication: tokio::sync::watch::Sender<Published>,
        pointer: Arc<Mutex<Option<crate::platform::windows::cursor_shape::Snapshot>>>,
        keyframe: Arc<AtomicBool>,
    ) -> Result<Self> {
        let worker_started = Instant::now();
        keyframe.store(true, Ordering::Release);
        let extension_sender = sender.clone();
        let capture_clock = timeline.started;
        let origin = timeline.origin;
        let report_sender = sender.clone();
        let report_connection = Arc::downgrade(&connection);
        let report_cancel = cancel.clone();
        let report_handle = handle.clone();
        let sent_packets = timeline.sent_packets.clone();
        let sent_octets = timeline.sent_octets.clone();
        let report_packets = sent_packets.clone();
        let report_octets = sent_octets.clone();
        let report_connected = connected.clone();
        let report_timeline = timeline.clone();
        let reports = tokio::spawn(async move {
            use webrtc::rtcp::{
                sender_report::SenderReport,
                source_description::{
                    SdesType, SourceDescription, SourceDescriptionChunk, SourceDescriptionItem,
                },
            };
            let mut previous = (Instant::now(), 0u64);
            let mut delay = Duration::from_millis(500);
            loop {
                tokio::select! {_ = report_cancel.cancelled()=>break,_=tokio::time::sleep(delay)=>{}}
                if !report_handle.requested() || !report_connected.load(Ordering::Acquire) {
                    continue;
                }
                let packets = report_packets.load(Ordering::Relaxed);
                if packets == 0 {
                    continue;
                }
                let octets = report_octets.load(Ordering::Relaxed);
                let elapsed = previous.0.elapsed().as_secs_f64().max(0.001);
                let bps = octets.saturating_sub(previous.1) as f64 * 8.0 / elapsed;
                previous = (Instant::now(), octets);
                let base = if bps >= 1000.0 {
                    (360_000.0 / (bps / 1000.0)).min(1000.0)
                } else {
                    1000.0
                };
                delay = Duration::from_secs_f64(
                    (base * (0.5 + rand::random::<f64>()) / 1000.0).max(0.001),
                );
                let Some(connection) = report_connection.upgrade() else {
                    break;
                };
                let parameters = report_sender.get_parameters().await;
                let Some(encoding) = parameters.encodings.first() else {
                    continue;
                };
                let report = SenderReport {
                    ssrc: encoding.ssrc,
                    ntp_time: report_timeline.ntp_now(),
                    rtp_time: video_timestamp(
                        origin,
                        (capture_clock.elapsed().as_nanos() / 100) as u64,
                    ),
                    packet_count: packets as u32,
                    octet_count: octets as u32,
                    ..Default::default()
                };
                let sdes = SourceDescription {
                    chunks: vec![SourceDescriptionChunk {
                        source: encoding.ssrc,
                        items: vec![SourceDescriptionItem {
                            sdes_type: SdesType::SdesCname,
                            text: Bytes::from(format!("video_{index}")),
                        }],
                    }],
                };
                let packets: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
                    vec![Box::new(report), Box::new(sdes)];
                let result = tokio::select! {_=report_cancel.cancelled()=>break,r=connection.write_rtcp(&packets)=>r};
                if let Err(error) = result {
                    tracing::debug!(%error,"host sender report failed");
                }
            }
        });
        // One frame in the sender plus one queued; the producer drops stale
        // frames instead of blocking capture on the network pacer.
        let (frames_tx, mut frames) = mpsc::channel::<encoder::Encoded>(2);
        let owner_cancel = cancel.clone();
        let owner_handle = handle.clone();
        let owner_keyframe = keyframe.clone();
        let owner_transport = transport.clone();
        let failed_publication = publication.clone();
        let sending_publication = publication.clone();
        let sending_formats = negotiated.clone();
        let sending_keyframe = keyframe.clone();
        let source_missing = Arc::new(AtomicBool::new(false));
        let missing = source_missing.clone();
        let encode_cancel = Arc::new(AtomicBool::new(cancel.is_cancelled()));
        let owner_encode_cancel = encode_cancel.clone();
        let capture = std::thread::Builder::new()
            .name("host-screen".into())
            .spawn(move || {
                let result = capture_loop(
                    screen,
                    owner_handle.clone(),
                    owner_cancel.clone(),
                    owner_encode_cancel,
                    connected,
                    business_ready,
                    config,
                    owner_keyframe,
                    frames_tx,
                    capture_clock,
                    owner_transport,
                    negotiated,
                    publication,
                    pointer.clone(),
                );
                *lock(&pointer) = None;
                if let Err(error) = result {
                    if owner_cancel.is_cancelled() || !owner_handle.requested() {
                        return;
                    }
                    let source_gone = error.is::<capture::SourceGone>();
                    missing.store(source_gone, Ordering::Release);
                    failed_publication.send_modify(|state| {
                        state.capturing = false;
                        state.visible = false;
                        state.encoder = None;
                    });
                    owner_handle.video(None);
                    if source_gone {
                        // The screen pool owns physical return and headless
                        // handoff. Losing one source is not a terminal failure
                        // of the connection; real recovery errors are reported
                        // by that owner instead.
                        tracing::info!(error = %format!("{error:#}"),
                            "host capture source disappeared; waiting for display handoff");
                    } else {
                        owner_handle.fail(format!("画面采集已停止：{error:#}"));
                    }
                    owner_cancel.cancel();
                }
            })
            .inspect_err(|_| {
                cancel.cancel();
            })?;
        let encoding_cancel_token = cancel.clone();
        let encoding_cancel_flag = encode_cancel.clone();
        let encoding_cancellation = tokio::spawn(async move {
            encoding_cancel_token.cancelled().await;
            encoding_cancel_flag.store(true, Ordering::Release);
        });
        let send_cancel = cancel.clone();
        let send_handle = handle.clone();
        let first_frame = Arc::new(AtomicBool::new(false));
        let sent_first_frame = first_frame.clone();
        let sending = tokio::spawn(async move {
            let sequence = timeline.sequence.clone();
            let capture_index_bytes = Bytes::copy_from_slice(&capture_index.to_be_bytes());
            let mut awaiting_keyframe = false;
            let mut cached_codecs_len = usize::MAX;
            let mut last_captured_at = None::<Instant>;
            loop {
                let value = tokio::select! {_ = send_cancel.cancelled()=>break,v=frames.recv()=>v};
                let Some(frame) = value else { break };
                if !sending_formats.permits_format(frame.format) {
                    awaiting_keyframe = true;
                    sending_keyframe.store(true, Ordering::Release);
                    continue;
                }
                // An in-flight encoder may have queued a dependent P frame
                // before a reoffer dropped its reference. Do not send that old
                // dependency chain while the requested keyframe is being built.
                if awaiting_keyframe && !frame.keyframe {
                    continue;
                }
                let rtp_timestamp = video_timestamp(origin, frame.timestamp_100ns as u64);
                transport.frame(
                    rtp_timestamp,
                    frame.keyframe,
                    frame.timing.map(|t| t.captured),
                    frame.format,
                );
                if !send_handle.requested() {
                    break;
                }
                let parameters = extension_sender.get_parameters().await.rtp_parameters;
                if parameters.codecs.len() != cached_codecs_len || frame.keyframe {
                    transport.negotiated_codecs(&parameters.codecs);
                    cached_codecs_len = parameters.codecs.len();
                }
                let extensions = parameters.header_extensions;
                let color =
                    Bytes::from(crate::features::host::format::color_extension(frame.color));
                let headers: Vec<_> = extensions
                    .iter()
                    .filter(|e| {
                        frame.timing.is_some()
                            || e.uri.as_str()
                                != "http://www.webrtc.org/experiments/rtp-hdrext/video-timing"
                    })
                    .cloned()
                    .collect();
                let first: Vec<_> = headers
                    .iter()
                    .filter(|e| {
                        !matches!(
                            e.uri.as_str(),
                            "http://www.webrtc.org/experiments/rtp-hdrext/color-space"
                                | "http://www.webrtc.org/experiments/rtp-hdrext/video-timing"
                        )
                    })
                    .cloned()
                    .collect();
                let last: Vec<_> = headers
                    .iter()
                    .filter(|e| e.uri.as_str() != crate::transport::rtc::VIDEO_CAPTURE_STALL_MS_URI)
                    .cloned()
                    .collect();
                let base: Vec<_> = headers
                    .iter()
                    .filter(|e| {
                        !matches!(
                            e.uri.as_str(),
                            "http://www.webrtc.org/experiments/rtp-hdrext/color-space"
                                | "http://www.webrtc.org/experiments/rtp-hdrext/video-timing"
                                | crate::transport::rtc::VIDEO_CAPTURE_STALL_MS_URI
                        )
                    })
                    .cloned()
                    .collect();
                let repair:Vec<_>=extensions.iter().filter(|e|matches!(e.uri.as_str(),"urn:ietf:params:rtp-hdrext:sdes:mid"|"http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01")).cloned().collect();
                let mixed = color.len() > 16 || extensions.iter().any(|e| e.id > 14);
                let header = maximum_header(&headers, track.mid_len(), color.len(), mixed);
                let first_header = maximum_header(&first, track.mid_len(), color.len(), mixed);
                let last_header = maximum_header(&last, track.mid_len(), color.len(), mixed);
                let base_header = maximum_header(&base, track.mid_len(), color.len(), mixed);
                let repair_header = maximum_header(&repair, track.mid_len(), color.len(), mixed);
                let packet_header_size = |i: usize, count: usize| {
                    if i == 0 && i + 1 == count {
                        header
                    } else if i == 0 {
                        first_header
                    } else if i + 1 == count {
                        last_header
                    } else {
                        base_header
                    }
                };
                let mtu = transport.payload_limit(header, repair_header);
                let payloads = match frame.format.codec {
                    crate::features::host::format::Codec::H264 => {
                        h264_payloads(mtu, &frame.data)
                    }
                    crate::features::host::format::Codec::H265 => {
                        crate::features::host::hevc::payloads(mtu, &frame.data)
                    }
                    crate::features::host::format::Codec::Av1 => {
                        crate::media::av1::payloads(mtu, &frame.data, frame.keyframe)
                    }
                };
                let payloads = match payloads {
                    Ok(v) => v,
                    Err(error) => {
                        send_handle.fail(format!("视频分包失败：{error}"));
                        send_cancel.cancel();
                        break;
                    }
                };
                let count = payloads.len();
                let mut complete = count > 0;
                let packetized_at = Instant::now();
                let mut queued = transport.queued_frame(
                    payloads
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            transport.wire_size(p.len() + packet_header_size(i, count))
                        })
                        .sum(),
                );
                let target_fps = u64::from(sending_publication.borrow().fps.max(1));
                let nominal_ms = (1000 + target_fps - 1) / target_fps;
                let capture_stall_ms: u16 = frame
                    .timing
                    .map(|t| {
                        let stall = if !frame.is_new {
                            0
                        } else {
                            last_captured_at
                                .map(|prev| {
                                    let gap_ms = t
                                        .captured
                                        .saturating_duration_since(prev)
                                        .as_millis()
                                        as u64;
                                    // Ignore long idle/pause gaps (> 500ms) so static desktop
                                    // transitions do not report bogus capture stalls.
                                    if gap_ms > 500 {
                                        0
                                    } else {
                                        gap_ms.saturating_sub(nominal_ms)
                                    }
                                })
                                .unwrap_or(0)
                        };
                        last_captured_at = Some(t.captured);
                        stall.min(u64::from(u16::MAX)) as u16
                    })
                    .unwrap_or(0);
                // Resolve negotiated RTP extension IDs once per frame instead of
                // matching 8 URI strings per packet.
                let mut ext_abs_send_time = None::<u8>;
                let mut ext_toffset = None::<u8>;
                let mut ext_capture_stall_ms = None::<u8>;
                let mut ext_video_timing = None::<u8>;
                let mut ext_capture_index = None::<u8>;
                let mut ext_is_new = None::<u8>;
                let mut ext_playout_delay = None::<u8>;
                let mut ext_color_space = None::<u8>;
                for ext in &extensions {
                    let id = ext.id as u8;
                    match ext.uri.as_str() {
                        "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time" => {
                            ext_abs_send_time = Some(id)
                        }
                        "urn:ietf:params:rtp-hdrext:toffset" => ext_toffset = Some(id),
                        crate::transport::rtc::VIDEO_CAPTURE_STALL_MS_URI => {
                            ext_capture_stall_ms = Some(id)
                        }
                        "http://www.webrtc.org/experiments/rtp-hdrext/video-timing" => {
                            ext_video_timing = Some(id)
                        }
                        "http://www.webrtc.org/experiments/rtp-hdrext/video-capture-index" => {
                            ext_capture_index = Some(id)
                        }
                        "http://www.webrtc.org/experiments/rtp-hdrext/video-frame-is-new-frame" => {
                            ext_is_new = Some(id)
                        }
                        "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay" => {
                            ext_playout_delay = Some(id)
                        }
                        "http://www.webrtc.org/experiments/rtp-hdrext/color-space" => {
                            ext_color_space = Some(id)
                        }
                        _ => {}
                    }
                }
                let is_new_bytes = Bytes::from_static(if frame.is_new { &[1] } else { &[0] });
                let mut frame_packets = 0u64;
                let mut frame_octets = 0u64;
                for (index, payload) in payloads.into_iter().enumerate() {
                    if send_cancel.is_cancelled() || !send_handle.requested() {
                        break;
                    }
                    let is_last = index + 1 == count;
                    let payload_len = payload.len();
                    let mut packet = Packet {
                        header: Header {
                            version: 2,
                            extension: mixed,
                            extension_profile: if mixed { 0x1000 } else { 0 },
                            sequence_number: sequence.fetch_add(1, Ordering::Relaxed),
                            timestamp: rtp_timestamp,
                            marker: is_last,
                            ..Default::default()
                        },
                        payload,
                    };
                    let mut set_ext = |id: u8, value: Bytes| {
                        if let Err(error) = packet.header.set_extension(id, value) {
                            tracing::warn!(%error, "host extension encoding failed");
                        }
                    };
                    if let Some(id) = ext_abs_send_time {
                        set_ext(id, Bytes::from_static(&[0, 0, 0]));
                    }
                    if let Some(id) = ext_toffset {
                        set_ext(id, Bytes::from_static(&[0, 0, 0]));
                    }
                    if let Some(id) = ext_capture_stall_ms.filter(|_| index == 0) {
                        set_ext(id, Bytes::copy_from_slice(&capture_stall_ms.to_be_bytes()));
                    }
                    if let Some(id) = ext_video_timing.filter(|_| is_last && frame.timing.is_some())
                    {
                        let timing = frame.timing.unwrap();
                        let mut value = [0u8; 13];
                        value[0] = 4;
                        for (i, at) in
                            [timing.encode_started, timing.encode_finished, packetized_at]
                                .into_iter()
                                .enumerate()
                        {
                            let delta = ((at
                                .saturating_duration_since(timing.captured)
                                .as_micros()
                                + 500)
                                / 1000)
                                .min(u16::MAX.into())
                                as u16;
                            value[1 + i * 2..3 + i * 2].copy_from_slice(&delta.to_be_bytes());
                        }
                        set_ext(id, Bytes::copy_from_slice(&value));
                    }
                    if let Some(id) = ext_capture_index {
                        // T397272 -> TD08870/TD0B440: source identity,
                        // not a frame counter. It stays fixed for this capture owner.
                        set_ext(id, capture_index_bytes.clone());
                    }
                    if let Some(id) = ext_is_new {
                        set_ext(id, is_new_bytes.clone());
                    }
                    if let Some(id) = ext_playout_delay {
                        set_ext(id, Bytes::from_static(&[0, 0, 0]));
                    }
                    if let Some(id) = ext_color_space.filter(|_| is_last) {
                        set_ext(id, color.clone());
                    }
                    match tokio::select! { _=send_cancel.cancelled()=>break, result=track.write(frame.format, packet)=>result }
                    {
                        Ok(0) => {
                            // Unbound during renegotiation: the encoder has
                            // advanced its references, but the peer missed this
                            // frame. Resume with an IDR instead of a broken P chain.
                            awaiting_keyframe = true;
                            sending_keyframe.store(true, Ordering::Release);
                            complete = false;
                            break;
                        }
                        Ok(_) => {}
                        Err(webrtc::Error::ErrUnsupportedCodec) => {
                            // A reoffer may retire this already queued format.
                            awaiting_keyframe = true;
                            sending_keyframe.store(true, Ordering::Release);
                            complete = false;
                            break;
                        }
                        Err(error) => {
                            send_handle.fail(format!("画面发送失败：{error}"));
                            send_cancel.cancel();
                            complete = false;
                            break;
                        }
                    }
                    queued.sent(transport.wire_size(
                        payload_len + packet_header_size(index, count),
                    ));
                    frame_packets += 1;
                    frame_octets += payload_len as u64;
                }
                if frame_packets > 0 {
                    sent_packets.fetch_add(frame_packets, Ordering::Relaxed);
                    sent_octets.fetch_add(frame_octets, Ordering::Relaxed);
                }
                if complete && !send_cancel.is_cancelled() && send_handle.requested() {
                    if frame.keyframe {
                        awaiting_keyframe = false;
                    }
                    if !sent_first_frame.swap(true, Ordering::AcqRel) {
                        tracing::info!(
                            track = index,
                            elapsed_ms = worker_started.elapsed().as_millis(),
                            "host first video frame submitted"
                        );
                    }
                    send_handle.frame();
                }
            }
        });

        Ok(Self {
            cancel,
            encode_cancel,
            source_missing,
            first_frame,
            tasks: vec![reports, sending, encoding_cancellation],
            capture: Some(capture),
        })
    }
    pub(super) async fn close(mut self) {
        self.encode_cancel.store(true, Ordering::Release);
        self.cancel.cancel();
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        if let Some(owner) = self.capture.take() {
            let _ = tokio::task::spawn_blocking(move || owner.join()).await;
        }
    }
    pub(super) fn source_missing(&self) -> bool {
        self.source_missing.load(Ordering::Acquire)
    }
    pub(super) fn has_frame(&self) -> bool {
        self.first_frame.load(Ordering::Acquire) && !self.ended()
    }
    pub(super) fn ended(&self) -> bool {
        self.cancel.is_cancelled()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.encode_cancel.store(true, Ordering::Release);
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
        if let Some(owner) = self.capture.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || {
                    let _ = owner.join();
                });
            } else {
                let _ = owner.join();
            }
        }
    }
}

/// Stateless per-frame RFC 6184 H.264 RTP packetizer.
///
/// Unlike `webrtc::rtp::codecs::h264::H264Payloader`, this never caches SPS/PPS
/// across frames, never overwrites multiple PPS NALUs, and never silently drops
/// parameter sets when a combined STAP-A would exceed `mtu` (falling back to
/// single-NALU or FU-A instead).
pub(crate) fn h264_payloads(mtu: usize, data: &[u8]) -> Result<Vec<Bytes>> {
    ensure!(mtu > 2, "H.264 RTP负载预算不足");
    let mut nals = Vec::new();
    for nal in crate::media::video_format::annex_b_units(data) {
        ensure!(!nal.is_empty() && nal[0] & 0x80 == 0, "H.264 NAL头无效");
        let kind = nal[0] & 0x1F;
        ensure!(kind > 0 && kind < 24, "输入H.264码流包含RTP封包类型");
        // Omit Access Unit Delimiter (AUD, type 9) just like WebRTC/RFC 6184.
        if kind == 9 {
            continue;
        }
        nals.push(nal);
    }
    let mut packets = Vec::new();
    let mut index = 0;
    while index < nals.len() {
        let kind = nals[index][0] & 0x1F;
        if matches!(kind, 7 | 8) {
            let mut end = index;
            let mut stap_size = 1usize;
            let mut max_nri = 0u8;
            while end < nals.len() && end - index < 9 {
                let candidate = nals[end];
                let candidate_kind = candidate[0] & 0x1F;
                if !matches!(candidate_kind, 7 | 8) || candidate.len() > u16::MAX as usize {
                    break;
                }
                let entry_size = 2 + candidate.len();
                if stap_size + entry_size > mtu {
                    break;
                }
                stap_size += entry_size;
                max_nri = max_nri.max(candidate[0] & 0x60);
                end += 1;
            }
            if end - index >= 2 {
                let mut stap = Vec::with_capacity(stap_size);
                stap.push(max_nri | 24);
                for nal in &nals[index..end] {
                    stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                    stap.extend_from_slice(nal);
                }
                packets.push(Bytes::from(stap));
                index = end;
                continue;
            }
        }
        let nal = nals[index];
        if nal.len() <= mtu {
            packets.push(Bytes::copy_from_slice(nal));
        } else {
            let f_nri = nal[0] & 0xE0;
            let payload_limit = mtu - 2;
            let count = (nal.len() - 1).div_ceil(payload_limit);
            for (frag_index, fragment) in nal[1..].chunks(payload_limit).enumerate() {
                let mut packet = Vec::with_capacity(fragment.len() + 2);
                packet.push(f_nri | 28);
                packet.push(
                    kind | if frag_index == 0 { 0x80 } else { 0 }
                        | if frag_index + 1 == count { 0x40 } else { 0 },
                );
                packet.extend_from_slice(fragment);
                packets.push(Bytes::from(packet));
            }
        }
        index += 1;
    }
    ensure!(!packets.is_empty(), "H.264码流缺少Annex B NAL");
    Ok(packets)
}

#[cfg(test)]
mod tests {
    use super::h264_payloads;

    #[test]
    fn h264_payloads_aggregates_small_sps_and_multiple_pps_in_stap_a() {
        let mut annexb = Vec::new();
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]); // AUD (omitted)
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F]); // SPS (4 bytes)
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C]); // PPS 0 (3 bytes)
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3D]); // PPS 1 (3 bytes)
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x80]); // IDR (4 bytes)

        let packets = h264_payloads(1200, &annexb).unwrap();
        assert_eq!(packets.len(), 2);
        // First packet is STAP-A containing SPS + PPS0 + PPS1 (none overwritten).
        assert_eq!(packets[0][0], 0x60 | 24);
        assert_eq!(
            &packets[0][1..],
            &[
                0, 4, 0x67, 0x42, 0x00, 0x1F, // SPS
                0, 3, 0x68, 0xCE, 0x3C, // PPS 0
                0, 3, 0x68, 0xCE, 0x3D, // PPS 1
            ]
        );
        // Second packet is the single-NALU IDR.
        assert_eq!(packets[1].as_ref(), &[0x65, 0x88, 0x84, 0x80]);
    }

    #[test]
    fn h264_payloads_never_drops_oversized_sps_or_pps() {
        let mut annexb = Vec::new();
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x67]);
        annexb.extend_from_slice(&[0xAA; 12]); // SPS total 13 bytes (> mtu 10)
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xBB, 0xCC, 0xDD]); // PPS 4 bytes
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x11, 0x22]); // IDR 3 bytes

        let packets = h264_payloads(10, &annexb).unwrap();
        // SPS (13 bytes) splits into 2 FU-A fragments (8 + 4 bytes of payload),
        // followed by PPS (single NALU) and IDR (single NALU).
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0][0], 0x60 | 28);
        assert_eq!(packets[0][1], 0x80 | 7);
        assert_eq!(packets[1][0], 0x60 | 28);
        assert_eq!(packets[1][1], 0x40 | 7);
        assert_eq!(packets[2].as_ref(), &[0x68, 0xBB, 0xCC, 0xDD]);
        assert_eq!(packets[3].as_ref(), &[0x65, 0x11, 0x22]);
    }
}
