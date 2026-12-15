//! Track layout and lifetime of a voice channel or direct call.
//! The microphone, camera encodings, screen and shared sound use one connection.
pub(crate) use crate::media::publish::video::Quality;
use crate::media::publish::{
    format::{Codec, Negotiated},
    parameters::Bounds,
    recovery::TrackFeedback,
    sending::{self as media, Cipher, Owner, Sending, Timeline},
    video::{CAM_HI, CAM_LO, SCREEN_720, ShareControl, VideoSlot, camera_loop, screen_loop},
};
pub(crate) use crate::platform::voice_video::capture::Shown;
use crate::platform::voice_video::capture::SoundCapture;
use anyhow::{Context, Result};
use farwing_net::send::VideoTrack;
use farwing_protocol::chat::track;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

/// The connection's sending: it may use up to this (a 1080p60 share, its
/// 720p copy and a camera).
const BOUNDS: Bounds = Bounds {
    reservation: 300_000,
    maximum: 14_000_000,
    initial: 2_500_000,
    probe: 8_000_000,
};
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The camera for a voice channel: `id`'s (the first one that opens if
/// unset or gone), 720p30 when it has it.
pub(crate) fn camera_spec(id: Option<&str>) -> Result<crate::media::camera::Spec> {
    use crate::platform::camera;
    let cameras = camera::list()?;
    let chosen = id
        .and_then(|id| {
            cameras
                .iter()
                .find(|c| c.id == id && c.unavailable.is_none())
        })
        .or_else(|| cameras.iter().find(|c| c.unavailable.is_none()))
        .context(crate::i18n::t().voice.no_camera)?;
    let spec = camera::default_spec(chosen)?;
    let p720 = chosen
        .modes
        .iter()
        .filter(|m| m.width == 1280 && m.height == 720 && m.fps() >= 30)
        .max_by_key(|m| m.fps());
    Ok(match p720 {
        Some(mode) => {
            crate::media::camera::Spec::new(chosen, mode.clone(), spec.color, spec.adapter)
        }
        None => spec,
    })
}

/// The uplink sends while it is open.
#[derive(Clone)]
struct UplinkOwner(CancellationToken);

impl Owner for UplinkOwner {
    fn requested(&self) -> bool {
        !self.0.is_cancelled()
    }
    fn fail(&self, message: farwing_net::send::SendError) {
        tracing::warn!(%message, "voice picture stream failed");
    }
    fn frame(&self) {}
}

/// A capture thread and how to stop it.
struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            std::thread::spawn(move || {
                let _ = thread.join();
            });
        }
    }
}

/// A running share.
struct Share {
    worker: Worker,
    control: Arc<ShareControl>,
    shown: Shown,
    sound: Option<SoundCapture>,
}

pub(crate) struct ChatUplink {
    pub pc: Arc<RTCPeerConnection>,
    /// The microphone's and the share's sound tracks (the voice engine and
    /// the share's sound write them).
    pub mic: Arc<TrackLocalStaticRTP>,
    pub mic_sender: Arc<RTCRtpSender>,
    pub screen_audio: Arc<TrackLocalStaticRTP>,
    slots: Vec<Arc<VideoSlot>>,
    camera: Mutex<Option<Worker>>,
    screen: Mutex<Option<Share>>,
    /// Seals the share's sound in an end-to-end channel.
    cipher: Option<Cipher>,
    cancel: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Told of each connection state (the connection has one handler,
    /// the transport's).
    on_state: Arc<Mutex<Option<StateHook>>>,
}

type StateHook = Box<dyn Fn(RTCPeerConnectionState) + Send + Sync>;

/// Which tracks a connection carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// To the forwarder, sent only: cameras and shares in two sizes.
    Channel,
    /// To the other device of a call, sent and received: one size each,
    /// in sections mic, camera, screen, share sound (this order on both
    /// sides; the kind of a received track is its section's).
    Call,
}

impl Layout {
    /// The kinds of the call's sections, by MID order.
    pub(crate) const CALL_SECTIONS: [&'static str; 4] = [
        track::MIC,
        track::CAM_HI,
        track::SCREEN,
        track::SCREEN_AUDIO,
    ];

    fn pictures(self) -> &'static [&'static str] {
        match self {
            Self::Channel => &[
                track::CAM_HI,
                track::CAM_LO,
                track::SCREEN,
                track::SCREEN_720,
            ],
            Self::Call => &[track::CAM_HI, track::SCREEN],
        }
    }
}

fn opus_track(id: &str) -> Arc<TrackLocalStaticRTP> {
    Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: "audio/opus".into(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: farwing_rtc_wire::OPUS_FMTP.into(),
            ..Default::default()
        },
        id.to_owned(),
        "me".to_owned(),
    ))
}

impl ChatUplink {
    /// The connection with all its tracks (pictures start later); not yet
    /// offered.
    pub(crate) async fn new(
        ice_servers: Vec<RTCIceServer>,
        cipher: Option<Cipher>,
        layout: Layout,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let owner = cancel.clone();
        let transport = crate::media::publish::transport(
            Arc::new(move || !owner.is_cancelled()),
            cancel.clone(),
            BOUNDS,
        );
        let pc = farwing_net::rtc::uplink::open(
            &transport,
            ice_servers,
            crate::transport::nat::settings::load().aggressive_punching,
            layout == Layout::Call,
            // Calls use H.264 both ways to avoid browsers preferring another codec.
            |codec| {
                layout == Layout::Channel
                    || codec.mime_type.eq_ignore_ascii_case("video/h264")
                    || codec.mime_type == farwing_rtc_wire::RSFEC_MIME_TYPE
            },
        )
        .await
        .context("create voice uplink")?;
        let sendonly = || {
            Some(RTCRtpTransceiverInit {
                direction: match layout {
                    Layout::Channel => RTCRtpTransceiverDirection::Sendonly,
                    Layout::Call => RTCRtpTransceiverDirection::Sendrecv,
                },
                send_encodings: Vec::new(),
            })
        };
        let mic = opus_track(track::MIC);
        let mic_sender = pc
            .add_transceiver_from_track(
                mic.clone() as Arc<dyn TrackLocal + Send + Sync>,
                sendonly(),
            )
            .await?
            .sender()
            .await;
        let mut tasks = Vec::new();
        let mut slots = Vec::new();
        for (index, kind) in layout.pictures().iter().copied().enumerate() {
            let video = Arc::new(VideoTrack::named(
                kind,
                Codec::H264,
                Arc::new(Negotiated::deferred()),
            ));
            let slot_transport = if index == 0 {
                transport.clone()
            } else {
                transport.fork(index)
            };
            let sender = pc
                .add_transceiver_from_track(
                    video.clone() as Arc<dyn TrackLocal + Send + Sync>,
                    sendonly(),
                )
                .await?
                .sender()
                .await;
            for encoding in &sender.get_parameters().await.encodings {
                slot_transport.register_ssrc(encoding.ssrc);
            }
            let timeline = Timeline::new();
            let keyframe = Arc::new(AtomicBool::new(true));
            let (frames_tx, frames) = mpsc::channel(1);
            let owner = UplinkOwner(cancel.clone());
            tasks.push(media::spawn_reports(
                index,
                &timeline,
                sender.clone(),
                Arc::downgrade(&pc),
                cancel.clone(),
                owner.clone(),
                Arc::new(AtomicBool::new(true)),
            ));
            let track_feedback = Arc::new(TrackFeedback::default());
            tasks.push(media::spawn_feedback(
                index,
                sender.clone(),
                slot_transport.clone(),
                cancel.clone(),
                Arc::default(),
                track_feedback.clone(),
                keyframe.clone(),
            ));
            tasks.push(media::spawn_sending(
                Sending {
                    index,
                    capture_index: 0,
                    timeline: timeline.clone(),
                    track: video,
                    extension_sender: sender.clone(),
                    sending_formats: Arc::new(Negotiated::deferred()),
                    sending_keyframe: keyframe.clone(),
                    transport: slot_transport.clone(),
                    send_handle: owner,
                    sent_feedback: track_feedback,
                    send_cancel: cancel.clone(),
                    sent_first_frame: Arc::new(AtomicBool::new(false)),
                    worker_started: Instant::now(),
                    encrypt: cipher.clone().map(media::seal_frame),
                },
                frames,
            ));
            let repairs = slot_transport.clone();
            tasks.push(tokio::spawn(async move { repairs.repairs().await }));
            let fec = slot_transport.clone();
            tasks.push(tokio::spawn(async move { fec.fec_worker().await }));
            slots.push(Arc::new(VideoSlot::new(
                kind,
                frames_tx,
                keyframe,
                slot_transport,
                timeline,
            )));
        }
        // Nothing is shown yet.
        for slot in &slots {
            slot.activate(None);
        }
        let screen_audio = opus_track(track::SCREEN_AUDIO);
        pc.add_transceiver_from_track(
            screen_audio.clone() as Arc<dyn TrackLocal + Send + Sync>,
            sendonly(),
        )
        .await?;
        let on_state: Arc<Mutex<Option<StateHook>>> = Arc::default();
        let hook = Arc::clone(&on_state);
        farwing_net::rtc::uplink::bind(
            &pc,
            &mic_sender,
            &transport,
            move |state| {
                if let Some(hook) = lock(&hook).as_ref() {
                    hook(state);
                }
            },
            |_, _| {},
        );
        let control = transport.clone();
        tasks.push(tokio::spawn(async move { control.control().await }));
        let probes = transport.clone();
        tasks.push(tokio::spawn(async move { probes.probes().await }));
        tasks.push(farwing_net::send::spawn_connection_feedback(
            &mic_sender,
            transport,
            cancel.clone(),
            None,
        ));
        Ok(Self {
            pc,
            mic,
            mic_sender,
            screen_audio,
            slots,
            camera: Mutex::new(None),
            screen: Mutex::new(None),
            cipher,
            cancel,
            tasks: Mutex::new(tasks),
            on_state,
        })
    }

    /// `hook` is told of each connection state from now on.
    pub(crate) fn on_state(&self, hook: impl Fn(RTCPeerConnectionState) + Send + Sync + 'static) {
        *lock(&self.on_state) = Some(Box::new(hook));
    }

    fn slot(&self, kind: &str) -> Option<Arc<VideoSlot>> {
        self.slots.iter().find(|s| s.kind == kind).cloned()
    }

    fn pause(&self, kind: &str) {
        if let Some(slot) = self.slot(kind) {
            slot.activate(None);
            slot.show_here(false);
        }
    }

    /// This device's own camera (`cam_hi`) or share (`screen`) as sent.
    pub(crate) fn own_picture(&self, kind: &str) -> Option<crate::features::voice::video::Picture> {
        self.slot(kind)?.own_picture()
    }

    /// Each track's media section (after the offer): (kind, mid).
    pub(crate) async fn mids(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for transceiver in self.pc.get_transceivers().await {
            let (Some(mid), Some(local)) =
                (transceiver.mid(), transceiver.sender().await.track().await)
            else {
                continue;
            };
            out.push((local.id().to_owned(), mid.to_string()));
        }
        out
    }

    pub(crate) fn camera_on(&self) -> bool {
        lock(&self.camera).is_some()
    }

    /// Starts sending the camera (`spec`), both encodings.
    pub(crate) fn start_camera(&self, spec: crate::media::camera::Spec) {
        let Some(hi) = self.slot(track::CAM_HI) else {
            return;
        };
        let lo = self.slot(track::CAM_LO);
        hi.keyframe.store(true, Ordering::Release);
        hi.activate(Some(CAM_HI.2));
        hi.show_here(true);
        if let Some(lo) = &lo {
            lo.keyframe.store(true, Ordering::Release);
            lo.activate(Some(CAM_LO.2));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("voice-camera".into())
            .spawn(move || {
                if let Err(e) = camera_loop(&spec, &hi, lo.as_deref(), &flag) {
                    tracing::warn!(error = %format!("{e:#}"), "voice camera stopped");
                }
            })
            .ok();
        if let Some(old) = lock(&self.camera).replace(Worker { stop, thread }) {
            old.stop();
        }
    }

    pub(crate) fn stop_camera(&self) {
        if let Some(worker) = lock(&self.camera).take() {
            worker.stop();
            self.pause(track::CAM_HI);
            self.pause(track::CAM_LO);
        }
    }

    /// What is shared now.
    pub(crate) fn shown(&self) -> Option<Shown> {
        lock(&self.screen).as_ref().map(|s| s.shown.clone())
    }

    /// Starts sharing `shown` at `quality`, with its sound or not; true
    /// when the sound started too.
    pub(crate) fn start_screen(&self, shown: Shown, quality: Quality, audio: bool) -> bool {
        let Some(main) = self.slot(track::SCREEN) else {
            return false;
        };
        let copy = self.slot(track::SCREEN_720);
        main.keyframe.store(true, Ordering::Release);
        main.activate(Some(quality.shape().2));
        main.show_here(true);
        let control = Arc::new(ShareControl {
            quality: Mutex::new(quality),
            copy: AtomicBool::new(false),
            minimized: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, shared, what) = (stop.clone(), control.clone(), shown.clone());
        let thread = std::thread::Builder::new()
            .name("voice-screen".into())
            .spawn(move || {
                if let Err(e) = screen_loop(&what, &main, copy.as_deref(), &shared, &flag) {
                    tracing::warn!(error = %format!("{e:#}"), "voice screen share stopped");
                }
                shared.ended.store(true, Ordering::Release);
            })
            .ok();
        let sound = audio.then(|| self.start_sound(&shown)).flatten();
        let with_sound = sound.is_some();
        let share = Share {
            worker: Worker { stop, thread },
            control,
            shown,
            sound,
        };
        if let Some(old) = lock(&self.screen).replace(share) {
            old.worker.stop();
        }
        with_sound
    }

    /// The share's sound on or off while sharing; true when it is on.
    pub(crate) fn set_sound(&self, audio: bool) -> bool {
        let shown = match lock(&self.screen).as_ref() {
            Some(share) if share.sound.is_some() == audio => return audio,
            Some(share) => share.shown.clone(),
            None => return false,
        };
        let sound = audio.then(|| self.start_sound(&shown)).flatten();
        let on = sound.is_some();
        if let Some(share) = lock(&self.screen).as_mut() {
            share.sound = sound;
        }
        on
    }

    fn start_sound(&self, shown: &Shown) -> Option<SoundCapture> {
        start_sound(Arc::clone(&self.screen_audio), self.cipher.clone(), shown)
            .inspect_err(
                |e| tracing::warn!(error = %format!("{e:#}"), "voice share sound not started"),
            )
            .ok()
    }

    pub(crate) fn stop_screen(&self) {
        if let Some(share) = lock(&self.screen).take() {
            share.worker.stop();
            self.pause(track::SCREEN);
            self.pause(track::SCREEN_720);
        }
    }

    /// The share as the capture last saw it: (minimized, ended).
    pub(crate) fn share_state(&self) -> Option<(bool, bool)> {
        lock(&self.screen).as_ref().map(|s| {
            (
                s.control.minimized.load(Ordering::Acquire),
                s.control.ended.load(Ordering::Acquire),
            )
        })
    }

    /// The share's quality, changed while sharing (same encoder, new rate).
    pub(crate) fn set_quality(&self, quality: Quality) {
        if let Some(share) = lock(&self.screen).as_ref() {
            *lock(&share.control.quality) = quality;
            if let Some(main) = self.slot(track::SCREEN) {
                main.activate(Some(quality.shape().2));
            }
        }
    }

    /// Someone watches the share's 720p30 copy (`voice.demand`).
    pub(crate) fn set_copy(&self, watched: bool) {
        if let Some(share) = lock(&self.screen).as_ref() {
            if share.control.copy.swap(watched, Ordering::AcqRel) != watched
                && let Some(copy) = self.slot(track::SCREEN_720)
            {
                copy.keyframe.store(true, Ordering::Release);
                copy.activate(watched.then_some(SCREEN_720.2));
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.stop_camera();
        self.stop_screen();
        self.cancel.cancel();
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
        let _ = self.pc.close().await;
    }
}

/// Samples per channel in one packet of the share's sound (20 ms).
const SOUND_FRAME: usize = 960;
const SOUND_BITRATE: u32 = 128_000;

/// Starts the share's sound (§9): `shown`'s, Opus 48 kHz stereo in 20 ms
/// packets on `track`, sealed with `cipher` in an end-to-end channel.
fn start_sound(
    track: Arc<TrackLocalStaticRTP>,
    cipher: Option<Cipher>,
    shown: &Shown,
) -> Result<SoundCapture> {
    use webrtc::track::track_local::TrackLocalWriter;
    let runtime = tokio::runtime::Handle::current();
    let mut encoder =
        crate::media::audio::encoder::create_encoder(crate::media::audio::encoder::Config {
            stereo: true,
            fec: true,
            dtx: true,
            cbr: false,
            bitrate: SOUND_BITRATE,
            bitrate_limit: SOUND_BITRATE,
            packet_ms: 20,
            max_playback_rate: 48_000,
        })
        .map_err(|e| anyhow::anyhow!("share sound encoder: {e:?}"))?;
    let mut frame: Vec<f32> = Vec::with_capacity(SOUND_FRAME * 4);
    let mut out = [0u8; 1500];
    let mut sequence: u16 = rand::random();
    let mut timestamp: u32 = rand::random();
    let mut sent = false;
    shown.start_sound(move |block| {
        frame.extend_from_slice(block);
        if frame.len() < SOUND_FRAME * 2 {
            return;
        }
        let pcm: Vec<f32> = frame.drain(..SOUND_FRAME * 2).collect();
        let this_ts = timestamp;
        timestamp = timestamp.wrapping_add(SOUND_FRAME as u32);
        let length = match encoder.encode_float_to_slice(&pcm, &mut out) {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!(error = ?e, "share sound frame not encoded");
                return;
            }
        };
        // Silence under DTX: nothing to send.
        if length <= 2 {
            return;
        }
        let payload = match &cipher {
            Some(cipher) => match lock(cipher)
                .encrypt(crate::media::frame_crypto::Codec::Opus, &out[..length])
            {
                Ok(p) => bytes::Bytes::from(p),
                Err(_) => return,
            },
            None => bytes::Bytes::copy_from_slice(&out[..length]),
        };
        let packet = webrtc::rtp::packet::Packet {
            header: webrtc::rtp::header::Header {
                version: 2,
                sequence_number: sequence,
                timestamp: this_ts,
                ..Default::default()
            },
            payload,
        };
        sequence = sequence.wrapping_add(1);
        if !sent {
            sent = true;
            tracing::info!("voice share sound: first packet");
        }
        if let Err(e) = runtime.block_on(track.write_rtp(&packet)) {
            tracing::trace!(error = %e, "share sound packet not written");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn voice_uplinks_create_their_own_tracks_without_a_host() -> Result<()> {
        for layout in [Layout::Channel, Layout::Call] {
            let uplink = ChatUplink::new(Vec::new(), None, layout).await?;
            let mut tracks = Vec::new();
            for section in uplink.pc.get_transceivers().await {
                let local = section
                    .sender()
                    .await
                    .track()
                    .await
                    .context("missing local track")?;
                tracks.push(local.id().to_owned());
            }
            uplink.close().await;
            assert!(uplink.cancel.is_cancelled());
            let expected: &[&str] = match layout {
                Layout::Channel => &[
                    track::MIC,
                    track::CAM_HI,
                    track::CAM_LO,
                    track::SCREEN,
                    track::SCREEN_720,
                    track::SCREEN_AUDIO,
                ],
                Layout::Call => &Layout::CALL_SECTIONS,
            };
            assert_eq!(tracks, expected);
        }
        Ok(())
    }
}
