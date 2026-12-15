//! The forwarder uplink (`docs/protocol/deployment-design.md` §5.4): one
//! connection from this host to the server's forwarder that carries each
//! forwarded encoder group's frames once. Every track watches one group as
//! an observer and sends through the same packetizer, pacing, repair and
//! RS-FEC as a participant's track; the forwarder passes the packets to the
//! participants unchanged.

use crate::media::publish::{
    encode_group::{self, REGISTRY},
    format::{Codec, Negotiated},
    parameters,
    recovery::TrackFeedback,
    sending::{self as media, Owner, Sending, Timeline},
};
use farwing_net::send::{Bounds, ForwarderFeedback, SendError, Transport, VideoTrack};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

/// One track per encoder the host may run.
pub(crate) const TRACKS: usize = encode_group::MAX_ENCODERS;
/// The uplink's sound track: the host's desktop sound, once for everyone.
pub(crate) const AUDIO_TRACK: &str = "audio_0";
/// Before the first group output: a stream is not limited below this.
const START: Bounds = Bounds {
    reservation: 2_000_000,
    maximum: 50_000_000,
    initial: 8_000_000,
    probe: 20_000_000,
};
/// The forwarder's limit lapses when it is not repeated within this.
const LIMIT_LAPSE: Duration = Duration::from_secs(1);

/// The forwarder's limit for the forwarded streams (a REMB): what at least
/// half the participants' downlinks carry (`deployment-design.md` §5.4).
#[derive(Default)]
struct Limit {
    latest: Mutex<Option<(u32, Instant)>>,
    /// Main-layer uplink tracks sending, which share the limit.
    tracks: AtomicUsize,
    /// The viewer sessions the forwarder gives the low layer, and when it
    /// last said so (`deployment-design.md` §5.5).
    low: Mutex<(Vec<String>, Option<Instant>)>,
}

impl Limit {
    fn set(&self, bps: u32) {
        let mut latest = lock(&self.latest);
        let previous = latest.filter(|(_, at)| at.elapsed() < LIMIT_LAPSE);
        // The forwarder repeats "any rate" as the largest one.
        if bps == u32::MAX {
            if previous.is_some() {
                tracing::info!("the forwarder no longer limits the forwarded streams");
            }
            *latest = None;
            return;
        }
        if previous.is_none_or(|(old, _)| bps < old / 4 * 3 || bps > old / 3 * 4) {
            tracing::info!(limit_bps = bps, "the forwarder limits the forwarded streams");
        }
        *latest = Some((bps, Instant::now()));
    }

    fn set_low(&self, sessions: Vec<String>) {
        let mut low = lock(&self.low);
        let changed = low.0 != sessions;
        if changed {
            tracing::info!(?sessions, "the forwarder's low layer viewers");
        }
        *low = (sessions, Some(Instant::now()));
        drop(low);
        if changed {
            // Their encoders change now rather than on the next tick.
            crate::features::host::forwarding::wake();
        }
    }

    /// Whether the forwarder gives session `session` the low layer.
    fn low(&self, session: &str) -> bool {
        let low = lock(&self.low);
        low.1.is_some_and(|at| at.elapsed() < LIMIT_LAPSE * 2) && low.0.iter().any(|s| s == session)
    }

    /// One track's share of the limit, while there is one.
    fn per_track(&self) -> Option<u32> {
        let (bps, at) = (*lock(&self.latest))?;
        (at.elapsed() < LIMIT_LAPSE).then(|| bps / self.tracks.load(Ordering::Relaxed).max(1) as u32)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The uplink sends while it is open.
#[derive(Clone)]
struct UplinkOwner(CancellationToken);

impl Owner for UplinkOwner {
    fn requested(&self) -> bool {
        !self.0.is_cancelled()
    }
    fn fail(&self, message: SendError) {
        tracing::warn!(%message, "forwarder uplink stream failed");
        self.0.cancel();
    }
    fn frame(&self) {}
}

struct Running {
    serial: u64,
    /// The forwarder's low layer: its own budget, not a share of the limit.
    low: bool,
    /// The source the group encodes (`encode_group::Key::source`).
    source: String,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    observer: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn stop(mut self) {
        self.cancel.cancel();
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(thread) = self.observer.take() {
            std::thread::spawn(move || {
                let _ = thread.join();
            });
        }
    }
}

struct Slot {
    /// The track's media SSRC.
    ssrc: u32,
    track: Arc<VideoTrack>,
    sender: Arc<RTCRtpSender>,
    transport: Transport,
    /// Sequence numbers and timestamps go on across the groups the track
    /// follows: the forwarder drops packets that seem to repeat.
    clock: Arc<Timeline>,
    running: Option<Running>,
}

/// The uplink's frame cipher in end-to-end mode.
pub(crate) use crate::media::publish::sending::Cipher;

pub(crate) struct Uplink {
    pc: Arc<RTCPeerConnection>,
    cipher: Option<Cipher>,
    limit: Arc<Limit>,
    audio: Option<crate::features::host::audio::Audio>,
    slots: Mutex<Vec<Slot>>,
    cancel: CancellationToken,
    state: watch::Receiver<RTCPeerConnectionState>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Uplink {
    /// A connection with [`TRACKS`] send-only video tracks; returns it and
    /// its offer (candidates gathered).
    pub(crate) async fn new(
        ice_servers: Vec<RTCIceServer>,
        cipher: Option<Cipher>,
        host: Option<crate::features::host::access::Handle>,
    ) -> Result<(Self, String)> {
        let cancel = CancellationToken::new();
        let owner = cancel.clone();
        let transport = crate::media::publish::transport(
            Arc::new(move || !owner.is_cancelled()),
            cancel.clone(),
            START,
        );
        let pc = farwing_net::rtc::uplink::open(
            &transport,
            ice_servers,
            crate::transport::nat::settings::load().aggressive_punching,
            false,
            |_| true,
        )
        .await
        .context("create forwarder uplink connection")?;
        let mut slots = Vec::new();
        for index in 0..TRACKS {
            let track = Arc::new(VideoTrack::new(
                index,
                Codec::H264,
                Arc::new(Negotiated::deferred()),
            ));
            let slot_transport = if index == 0 {
                transport.clone()
            } else {
                transport.fork(index)
            };
            let transceiver = pc
                .add_transceiver_from_track(
                    track.clone() as Arc<dyn TrackLocal + Send + Sync>,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Sendonly,
                        send_encodings: Vec::new(),
                    }),
                )
                .await?;
            let sender = transceiver.sender().await;
            let encodings = sender.get_parameters().await.encodings;
            for encoding in &encodings {
                slot_transport.register_ssrc(encoding.ssrc);
            }
            slots.push(Slot {
                ssrc: encodings.first().map_or(0, |e| e.ssrc),
                track,
                sender,
                transport: slot_transport,
                clock: Timeline::new(),
                running: None,
            });
        }
        // The host's desktop sound, encoded once for every forwarded
        // participant.
        let connected = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();
        let audio = match host {
            Some(host) => {
                let track = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: "audio/opus".into(),
                        clock_rate: 48_000,
                        channels: 2,
                        sdp_fmtp_line: farwing_rtc_wire::OPUS_FMTP.into(),
                        ..Default::default()
                    },
                    AUDIO_TRACK.into(),
                    AUDIO_TRACK.into(),
                ));
                let sender = pc
                    .add_transceiver_from_track(
                        track.clone() as Arc<dyn TrackLocal + Send + Sync>,
                        Some(RTCRtpTransceiverInit {
                            direction: RTCRtpTransceiverDirection::Sendonly,
                            send_encodings: Vec::new(),
                        }),
                    )
                    .await?
                    .sender()
                    .await;
                let audio = crate::features::host::audio::Audio::new(
                    Arc::new(crate::features::host::audio::HostAudio(host)),
                    cancel.clone(),
                    connected.clone(),
                    transport.clone(),
                );
                audio.encrypt(cipher.clone());
                let capture = audio.clone();
                tasks.push(tokio::spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || capture.run()).await;
                }));
                let send = audio.clone();
                tasks.push(tokio::spawn(async move {
                    send.transmitter().send(&send, track).await;
                }));
                let reports = audio.clone();
                let (report_peer, report_sender) = (Arc::downgrade(&pc), sender.clone());
                tasks.push(tokio::spawn(async move {
                    reports
                        .transmitter()
                        .send_reports(&reports, report_peer, report_sender)
                        .await;
                }));
                let feedback = audio.clone();
                tasks.push(tokio::spawn(async move {
                    feedback.transmitter().rtp.feedback(sender).await;
                }));
                Some(audio)
            }
            None => None,
        };
        let (state_tx, state) = watch::channel(RTCPeerConnectionState::New);
        farwing_net::rtc::uplink::bind(
            &pc,
            &slots[0].sender,
            &transport,
            move |state| {
                tracing::info!(?state, "forwarder uplink state changed");
                connected.store(state == RTCPeerConnectionState::Connected, Ordering::Release);
                let _ = state_tx.send(state);
            },
            |transport, route| {
                tracing::info!(route, "forwarder uplink path");
                transport.selected_route(route);
            },
        );
        for slot in &slots {
            let repairs = slot.transport.clone();
            tasks.push(tokio::spawn(async move { repairs.repairs().await }));
            let fec = slot.transport.clone();
            tasks.push(tokio::spawn(async move { fec.fec_worker().await }));
        }
        let control = transport.clone();
        tasks.push(tokio::spawn(async move { control.control().await }));
        let probes = transport.clone();
        tasks.push(tokio::spawn(async move { probes.probes().await }));
        let limit = Arc::new(Limit::default());
        let zero_limit = limit.clone();
        tasks.push(farwing_net::send::spawn_connection_feedback(
            &slots[0].sender,
            transport.clone(),
            cancel.clone(),
            Some(Box::new(move |feedback| match feedback {
                ForwarderFeedback::Limit(bps) => zero_limit.set(bps),
                ForwarderFeedback::LowLayer(sessions) => zero_limit.set_low(sessions),
            })),
        ));
        let offer = pc.create_offer(None).await?;
        let mut gathered = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await?;
        // The forwarder answers checks from any address: host candidates
        // suffice, relayed ones need not be waited for.
        let _ = tokio::time::timeout(Duration::from_secs(1), gathered.recv()).await;
        let offer = pc
            .local_description()
            .await
            .context("missing uplink offer")?
            .sdp;
        Ok((
            Self {
                pc,
                cipher,
                limit,
                audio,
                slots: Mutex::new(slots),
                cancel,
                state,
                tasks,
            },
            offer,
        ))
    }

    /// The forwarder's answer.
    pub(crate) async fn answer(&self, sdp: String) -> Result<()> {
        let description = RTCSessionDescription::answer(sdp)?;
        let audio = crate::media::audio::encoder::remote_config(&description)?;
        self.pc
            .set_remote_description(description)
            .await
            .context("install the forwarder's answer")?;
        if let Some(sound) = &self.audio {
            sound.configure(audio);
        }
        Ok(())
    }

    /// The main stream's track of the screen low-layer track `track` encodes
    /// (`None`: `track` is not the low layer, or nobody watches that screen
    /// on the main stream).
    pub(crate) fn main_track(&self, track: &str) -> Option<String> {
        let index: usize = track.strip_prefix("video_")?.parse().ok()?;
        let slots = lock(&self.slots);
        let low = slots.get(index)?.running.as_ref().filter(|r| r.low)?;
        let main = slots.iter().position(|s| {
            s.running
                .as_ref()
                .is_some_and(|r| !r.low && !r.cancel.is_cancelled() && r.source == low.source)
        })?;
        Some(format!("video_{main}"))
    }

    /// The media SSRC of uplink track `track` (`video_<slot>`).
    pub(crate) fn ssrc(&self, track: &str) -> Option<u32> {
        let index: usize = track.strip_prefix("video_")?.parse().ok()?;
        lock(&self.slots).get(index).map(|slot| slot.ssrc)
    }

    /// Whether the forwarder gives viewer session `session` the low layer.
    pub(crate) fn low(&self, session: &str) -> bool {
        self.limit.low(session)
    }

    /// The uplink carries the host's sound.
    pub(crate) fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Failed or closed for good.
    pub(crate) fn failed(&self) -> bool {
        matches!(
            *self.state.borrow(),
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        )
    }

    /// Watch the forwarded encoder groups: each gets a track (while there
    /// are tracks), groups no longer forwarded release theirs. Returns each
    /// forwarded participant's tracks: `(participant, its track) -> uplink
    /// track ID`.
    pub(crate) fn reconcile(&self) -> BTreeMap<(u64, usize), String> {
        let forwarded = REGISTRY.forwarded();
        let mut slots = lock(&self.slots);
        // Release tracks of groups that ended or are no longer forwarded.
        for slot in slots.iter_mut() {
            let keep = slot.running.as_ref().is_some_and(|running| {
                !running.cancel.is_cancelled()
                    && forwarded.iter().any(|f| f.group.serial() == running.serial)
            });
            if !keep && let Some(running) = slot.running.take() {
                running.stop();
            }
        }
        let mut mapping = BTreeMap::new();
        for group in &forwarded {
            let serial = group.group.serial();
            let index = match slots
                .iter()
                .position(|s| s.running.as_ref().is_some_and(|r| r.serial == serial))
            {
                Some(index) => index,
                None => {
                    let Some(index) = slots.iter().position(|s| s.running.is_none()) else {
                        tracing::warn!(serial, "no uplink track left for a forwarded group");
                        continue;
                    };
                    let running = start(
                        index,
                        &slots[index],
                        group,
                        &self.cancel,
                        Arc::downgrade(&self.pc),
                        self.cipher.clone(),
                        self.limit.clone(),
                    );
                    tracing::info!(track = index, key = ?group.group.key(), "uplink track follows an encoder group");
                    slots[index].running = Some(running);
                    index
                }
            };
            for member in &group.members {
                mapping.insert(*member, format!("video_{index}"));
            }
        }
        self.limit.tracks.store(
            slots
                .iter()
                .filter(|s| s.running.as_ref().is_some_and(|r| !r.low))
                .count(),
            Ordering::Relaxed,
        );
        mapping
    }

    pub(crate) async fn close(&self) {
        self.cancel.cancel();
        let running: Vec<Running> = lock(&self.slots)
            .iter_mut()
            .filter_map(|s| s.running.take())
            .collect();
        for running in running {
            running.stop();
        }
        for task in &self.tasks {
            task.abort();
        }
        let _ = self.pc.close().await;
    }
}

/// Starts uplink track `index` on `group`.
fn start(
    index: usize,
    slot: &Slot,
    group: &encode_group::Forwarded,
    uplink: &CancellationToken,
    connection: std::sync::Weak<RTCPeerConnection>,
    cipher: Option<Cipher>,
    limit: Arc<Limit>,
) -> Running {
    let cancel = uplink.child_token();
    let timeline = slot.clock.clone();
    let keyframe = Arc::new(AtomicBool::new(true));
    let (frames_tx, frames) = mpsc::channel(1);
    let owner = UplinkOwner(cancel.clone());
    let reports = media::spawn_reports(
        index,
        &timeline,
        slot.sender.clone(),
        connection,
        cancel.clone(),
        owner.clone(),
        Arc::new(AtomicBool::new(true)),
    );
    let track_feedback = Arc::new(TrackFeedback::default());
    let feedback = media::spawn_feedback(
        index,
        slot.sender.clone(),
        slot.transport.clone(),
        cancel.clone(),
        Arc::default(),
        track_feedback.clone(),
        keyframe.clone(),
    );
    let sending = media::spawn_sending(
        Sending {
            index,
            capture_index: 0,
            timeline: timeline.clone(),
            track: slot.track.clone(),
            extension_sender: slot.sender.clone(),
            sending_formats: Arc::new(Negotiated::deferred()),
            sending_keyframe: keyframe.clone(),
            transport: slot.transport.clone(),
            send_handle: owner,
            sent_feedback: track_feedback,
            send_cancel: cancel.clone(),
            sent_first_frame: Arc::new(AtomicBool::new(false)),
            worker_started: Instant::now(),
            encrypt: cipher.map(media::seal_frame),
        },
        frames,
    );
    let low = group.group.key().low;
    let ssrc = slot.ssrc;
    let mut membership = REGISTRY.observe(&group.group, frames_tx, timeline.started);
    let transport = slot.transport.clone();
    let observer_cancel = cancel.clone();
    let observer = std::thread::Builder::new()
        .name("host-uplink".into())
        .spawn(move || {
            transport.configure(START);
            while !observer_cancel.is_cancelled() {
                if membership.ended().is_some() {
                    tracing::info!(track = index, "forwarded encoder group ended");
                    observer_cancel.cancel();
                    crate::features::host::forwarding::wake();
                    break;
                }
                if let Some(output) = membership.output_changed() {
                    // The group's tier is fixed while it runs: its ceiling,
                    // without probing toward a tier it will not use.
                    transport.configure(parameters::fixed(
                        output.format,
                        output.target,
                        output.budget_size,
                        output.fps,
                    ));
                    transport.fps(output.fps);
                }
                let ready = transport.media_ready();
                // The forwarder's limit: participants who cannot carry it
                // stall rather than lower everyone's picture.
                let peak = transport.media_rate();
                let cap = (!low).then(|| limit.per_track()).flatten();
                membership.vote(ready.then(|| encode_group::Vote {
                    peak: cap.map_or(peak, |cap| peak.min(cap)),
                    ratio: transport.cwnd_ratio(),
                    fps: 0,
                }));
                // The pipeline sends the frames; a forwarder PLI starts over.
                if ready && keyframe.swap(false, Ordering::AcqRel) {
                    membership.request_keyframe();
                }
                // Its receivers recover as if their own repair were refused.
                if transport.take_repair_refused() {
                    crate::features::host::forwarding::repair_refused(ssrc);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .ok();
    Running {
        serial: group.group.serial(),
        low,
        source: group.group.key().source.clone(),
        cancel,
        tasks: vec![reports, feedback, sending],
        observer,
    }
}
