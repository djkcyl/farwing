//! Bind incoming controller tracks to application-owned media outputs.
use super::{
    ConnectionCore, Playout, ReceiveParameters, ReceiveStats, VideoTrack, receive_audio,
    receive_video,
};
use crate::rtc::recovery::{RecoveryFeedback, RecoverySnapshot};
use crate::rtc::{
    EncodedVideoFrame, PicturePath, RTP_DEFAULT_RTT, RemoteNtpEstimator, SessionWorkers,
    VideoFrameSink, observe_remote_ntp,
};
use crate::rtcp_timing::RtcpTiming;
use crate::timing::PlayoutDelay;
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, atomic::AtomicU64};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::track::track_remote::TrackRemote;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaKind {
    Audio,
    Video,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForwardedTrack {
    pub kind: MediaKind,
    pub id: String,
    pub codec: String,
    pub payload_type: u8,
    pub ssrc: u32,
}

impl ForwardedTrack {
    pub fn video_index(&self) -> Option<i32> {
        self.id.strip_prefix("video_")?.parse().ok()
    }
}

/// One registration per video index. Direct and forwarded pictures use the
/// same sinks, selected path, pause switch and keyframe clock.
pub struct VideoRegistry<S> {
    entries: StdMutex<HashMap<i32, Arc<VideoSource<S>>>>,
    pub changed: Notify,
}

impl<S> Default for VideoRegistry<S> {
    fn default() -> Self {
        Self {
            entries: StdMutex::default(),
            changed: Notify::new(),
        }
    }
}

pub struct VideoSource<S> {
    pub metadata: ForwardedTrack,
    pub index: i32,
    pub performance: S,
    pub sinks: Arc<Mutex<Vec<VideoFrameSink>>>,
    pub started: watch::Sender<bool>,
    pub keyframes: watch::Receiver<u64>,
    pub keyframe_tx: watch::Sender<u64>,
    pub nack_rtt_micros: Arc<AtomicU64>,
    pub picture: Arc<PicturePath>,
}

impl<S> VideoSource<S> {
    pub async fn add_sink(&self, sink: VideoFrameSink) {
        self.sinks.lock().await.push(sink);
    }

    pub fn start(&self) {
        self.started.send_replace(true);
    }

    pub fn pause(&self) {
        self.started.send_replace(false);
    }
}

impl<S> VideoRegistry<S> {
    pub fn get(&self, index: i32) -> Option<Arc<VideoSource<S>>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&index)
            .cloned()
    }

    pub fn all(&self) -> Vec<Arc<VideoSource<S>>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn register(
        &self,
        index: i32,
        metadata: &ForwardedTrack,
        performance: Arc<S>,
        nack_rtt_micros: u64,
        sink: Option<VideoFrameSink>,
    ) -> Option<Arc<VideoSource<S>>>
    where
        S: ReceiveStats + Clone + 'static,
    {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.contains_key(&index) {
            tracing::warn!(index, "duplicate live video track ignored");
            return None;
        }
        let (keyframe_tx, keyframes) = watch::channel(0);
        let source = Arc::new(VideoSource {
            metadata: metadata.clone(),
            index,
            performance: performance.as_ref().clone(),
            started: watch::channel(sink.is_some()).0,
            sinks: Arc::new(Mutex::new(sink.into_iter().collect())),
            keyframes,
            keyframe_tx,
            nack_rtt_micros: Arc::new(AtomicU64::new(nack_rtt_micros)),
            picture: Arc::new(PicturePath::new(performance)),
        });
        entries.insert(index, source.clone());
        drop(entries);
        self.changed.notify_waiters();
        Some(source)
    }
}

/// A preinstalled sink starts immediately. Windowed receivers instead select a
/// track and attach its decoder after the announcement.
pub struct VideoOutput<S> {
    pub performance: S,
    pub nack_rtt_micros: u64,
    pub recovery: Box<dyn RecoveryFeedback>,
    pub playout: Box<dyn Fn() -> Playout + Send + Sync>,
    pub initial_sink: Option<VideoFrameSink>,
}

pub struct AudioTrack {
    pub metadata: ForwardedTrack,
    pub clock_rate: u32,
    pub channels: u16,
    track: Arc<TrackRemote>,
}

impl AudioTrack {
    pub async fn receive(
        self,
        ready: Option<watch::Receiver<bool>>,
        deliver: Option<impl FnMut(Bytes, u32, u16)>,
    ) {
        receive_audio(self.track, ready, deliver).await;
    }
}

pub trait TrackOutput: Send + Sync + 'static {
    type Stats: ReceiveStats + Clone + 'static;
    fn tracks(&self) -> &VideoRegistry<Self::Stats>;
    fn video(&self, index: i32, track: &ForwardedTrack) -> VideoOutput<Self::Stats>;
    fn announced(&self, _track: ForwardedTrack) {}
    fn audio(&self, _track: AudioTrack) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// Install before the remote description. The caller retains the output for
/// the subscription's lifetime and cancels `stop` to retire its tasks.
pub fn attach(
    core: &ConnectionCore,
    workers: &Arc<SessionWorkers>,
    stop: CancellationToken,
    timing: &RtcpTiming,
    video_track_id: Option<String>,
    output: &Arc<impl TrackOutput>,
) {
    // The connection retains on_track even after close.
    let connection = Arc::downgrade(&core.connection);
    let workers = Arc::downgrade(workers);
    let output = Arc::downgrade(output);
    let timing = timing.clone();
    core.connection
        .on_track(Box::new(move |track, receiver, _| {
            let (Some(owner), Some(output)) = (workers.upgrade(), output.upgrade()) else {
                return Box::pin(async {});
            };
            let kind = match track.kind() {
                RTPCodecType::Video => MediaKind::Video,
                RTPCodecType::Audio => MediaKind::Audio,
                _ => return Box::pin(async {}),
            };
            let id = track.id();
            if kind == MediaKind::Video
                && video_track_id.as_ref().is_some_and(|wanted| wanted != &id)
            {
                return Box::pin(async {});
            }
            let workers = workers.clone();
            let stop = stop.clone();
            let connection = connection.clone();
            let timing = timing.clone();
            let _ = owner.spawn_in(stop.clone(), async move {
                let Some(connection) = connection.upgrade() else {
                    return;
                };
                let codec = track.codec().capability;
                let metadata = ForwardedTrack {
                    kind,
                    id,
                    codec: codec.mime_type,
                    payload_type: track.payload_type(),
                    ssrc: track.ssrc(),
                };
                if kind == MediaKind::Audio {
                    output
                        .audio(AudioTrack {
                            metadata,
                            clock_rate: codec.clock_rate,
                            channels: codec.channels,
                            track,
                        })
                        .await;
                    return;
                }
                let Some(index) = metadata.video_index().filter(|index| *index >= 0) else {
                    tracing::warn!(track_id = %metadata.id, "unrecognized video track identifier");
                    return;
                };
                let video = output.video(index, &metadata);
                let performance = Arc::new(video.performance);
                let Some(source) = output.tracks().register(
                    index,
                    &metadata,
                    performance.clone(),
                    video.nack_rtt_micros,
                    video.initial_sink,
                ) else {
                    return;
                };

                // TrackRemote narrows its parameters to the first media payload
                // type. Only the receiver retains the negotiated RTX apt table.
                let parameters = ReceiveParameters::of(&receiver.get_parameters().await);
                let extmap_allow_mixed =
                    connection
                        .local_description()
                        .await
                        .is_some_and(|description| {
                            description
                                .sdp
                                .lines()
                                .take_while(|line| !line.starts_with("m="))
                                .any(|line| line == "a=extmap-allow-mixed")
                        });
                let remote_ntp = Arc::new(StdMutex::new(RemoteNtpEstimator::new(Instant::now())));
                let Some(owner) = workers.upgrade() else {
                    return;
                };
                let _ = owner.spawn_in(
                    stop.clone(),
                    observe_remote_ntp(receiver, metadata.ssrc, Arc::clone(&remote_ntp), timing),
                );
                tracing::info!(track_id = %metadata.id, stream_id = %track.stream_id(),
                    codec = %metadata.codec, payload_type = metadata.payload_type,
                    ssrc = metadata.ssrc, "remote video track selected");
                output.announced(metadata);
                let _ = owner.spawn_in(
                    stop.clone(),
                    receive_video(
                        track,
                        source.started.subscribe(),
                        source.keyframe_tx.clone(),
                        VideoTrack {
                            workers,
                            stop,
                            parameters,
                            extmap_allow_mixed,
                            connection,
                            video_annexb_sinks: Arc::clone(&source.sinks),
                            performance,
                            nack_rtt_micros: Arc::clone(&source.nack_rtt_micros),
                            remote_ntp,
                            recovery: video.recovery,
                            playout: video.playout,
                            decrypt: None,
                            picture: Arc::clone(&source.picture),
                            source: 0,
                        },
                    ),
                );
            });
            Box::pin(async {})
        }));
}

/// Subscribe to a single video track without a native audio sink or a parked
/// decoder thread. The consumer completes each frame through its completion
/// token. Dropping the receiver retires this subscription. On disconnect,
/// close the owning workers even if no remote track has arrived yet.
pub fn video_only(
    core: &ConnectionCore,
    workers: &Arc<SessionWorkers>,
    timing: &RtcpTiming,
    track_id: &str,
) -> mpsc::UnboundedReceiver<EncodedVideoFrame> {
    let (sender, frames) = mpsc::unbounded_channel();
    let output = Arc::new(VideoOnly {
        sender,
        tracks: VideoRegistry::default(),
    });
    let stop = workers.shutdown.child_token();
    attach(
        core,
        workers,
        stop.clone(),
        timing,
        Some(track_id.to_owned()),
        &output,
    );
    workers.spawn(async move {
        output.sender.closed().await;
        stop.cancel();
    });
    frames
}

struct VideoOnly {
    sender: mpsc::UnboundedSender<EncodedVideoFrame>,
    tracks: VideoRegistry<NoFeedback>,
}

impl TrackOutput for VideoOnly {
    type Stats = NoFeedback;
    fn tracks(&self) -> &VideoRegistry<NoFeedback> {
        &self.tracks
    }

    fn video(&self, _index: i32, _track: &ForwardedTrack) -> VideoOutput<NoFeedback> {
        VideoOutput {
            performance: NoFeedback,
            nack_rtt_micros: RTP_DEFAULT_RTT.as_micros() as u64,
            recovery: Box::new(NoFeedback),
            playout: Box::new(|| Playout {
                delay: PlayoutDelay {
                    min: Duration::ZERO,
                    max: Duration::ZERO,
                },
                nack_patience: Duration::ZERO,
            }),
            initial_sink: Some(VideoFrameSink::Async(self.sender.clone())),
        }
    }
}

/// Without an application control channel, request keyframes for lost references.
#[derive(Clone, Copy)]
struct NoFeedback;
impl RecoveryFeedback for NoFeedback {
    fn enabled(&self) -> bool {
        false
    }
    fn send(&self, _: u32, _: &RecoverySnapshot, _: Option<u32>) -> bool {
        false
    }
}

impl ReceiveStats for NoFeedback {
    fn record_rtp_packet(&self, _: usize) {}
    fn record_primary_arrival(&self, _: u64) {}
    fn set_nack_state(&self, _: usize, _: u64) {}
    fn set_ingress_queue_packets(&self, _: usize) {}
    fn set_frame_buffer_frames(&self, _: usize) {}
    fn record_video_rtp_arrival(&self, _: u32) {}
    fn record_rtx_packet(&self, _: bool) {}
    fn record_fec_packet_received(&self) {}
    fn record_fec_recovered(&self, _: usize) {}
    fn record_predecode_drops(&self, _: usize) {}
    fn record_received_frame(
        &self,
        _: Duration,
        _: u32,
        _: Instant,
        _: bool,
        _: Option<u16>,
        _: Duration,
    ) {
    }
    fn set_switch_pending(&self, _: bool) {}
    fn set_playout_timing(&self, _: Duration, _: Duration, _: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_duplicate_track_cannot_replace_the_live_subscription() {
        let registry = VideoRegistry::default();
        let mut track = ForwardedTrack {
            id: "video_2".into(),
            kind: MediaKind::Video,
            codec: "video/H264".into(),
            payload_type: 96,
            ssrc: 110,
        };
        let index = track.video_index().unwrap();
        let (sender, _frames) = mpsc::unbounded_channel();
        let source = registry
            .register(
                index,
                &track,
                Arc::new(NoFeedback),
                50_000,
                Some(VideoFrameSink::Async(sender)),
            )
            .unwrap();
        assert!(*source.started.borrow());
        source.pause();
        source.keyframe_tx.send_replace(3);
        track.ssrc = 211;
        assert!(
            registry
                .register(index, &track, Arc::new(NoFeedback), 80_000, None)
                .is_none()
        );
        let original = registry.get(index).unwrap();
        assert_eq!(original.metadata.ssrc, 110);
        assert_eq!(original.sinks.lock().await.len(), 1);
        assert!(!*original.started.borrow());
        assert_eq!(*original.keyframes.borrow(), 3);
        source.start();
        assert!(*original.started.borrow());
    }

    #[tokio::test]
    async fn closing_workers_ends_video_only_even_before_a_track_arrives() -> anyhow::Result<()> {
        let (core, timing, _feedback) = super::super::open(
            Default::default(),
            crate::nat::Config {
                aggressive_punching: false,
                port_mapping: false,
                discovery: Arc::new(crate::nat::Discovery::new(|| None)),
            },
        )
        .await?;
        let workers = SessionWorkers::new();
        let mut frames = video_only(&core, &workers, &timing, "video_0");
        assert!(matches!(
            frames.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        workers.close().await;
        assert!(matches!(
            frames.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        core.close().await
    }
}
