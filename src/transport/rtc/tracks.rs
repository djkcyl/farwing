//! Application audio output, track statistics and viewing subscriptions.
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::StreamControlHandle;
use crate::media::desktop_tracks;
pub(crate) use farwing_net::rtc::{EncodedVideoFrame, FrameSenderTiming, VideoFrameSink};
use farwing_net::rtc::receive::{AudioTrack, TrackOutput, VideoOutput, VideoRegistry, VideoSource};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub use farwing_client_core::session::controller::video::{ForwardedTrack, MediaKind};

pub(crate) type VideoTrackRegistry = Arc<VideoRegistry<PerformanceMonitor>>;
pub(crate) type VideoTrackSource = VideoSource<PerformanceMonitor>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpForwardConfig {
    /// `None` registers every negotiated video track for screen selection.
    pub video_track_id: Option<String>,
}

pub struct RtpForwarder {
    pub(super) stop: CancellationToken,
    pub(super) announcements: mpsc::UnboundedReceiver<ForwardedTrack>,
    pub(super) forwarding_started: watch::Sender<bool>,
    pub(super) output: Arc<PlaybackOutput>,
    pub(super) selected_video: Option<Arc<VideoTrackSource>>,
}

pub(super) struct PlaybackOutput {
    pub tracks: VideoTrackRegistry,
    pub announcements: mpsc::UnboundedSender<ForwardedTrack>,
    pub audio_ready: watch::Receiver<bool>,
    pub performance: PerformanceMonitor,
    pub nack_rtt_micros: Arc<AtomicU64>,
    pub stream_control: StreamControlHandle,
}

impl TrackOutput for PlaybackOutput {
    type Stats = PerformanceMonitor;

    fn tracks(&self) -> &VideoRegistry<PerformanceMonitor> {
        &self.tracks
    }

    fn video(&self, index: i32, track: &ForwardedTrack) -> VideoOutput<PerformanceMonitor> {
        let performance = self.performance.for_video_track(index as u64);
        performance.set_video_codec(format!("{} · RTP PT {}", track.codec, track.payload_type));
        let audio = self.stream_control.audio();
        VideoOutput {
            performance,
            nack_rtt_micros: self.nack_rtt_micros.load(Ordering::Relaxed),
            recovery: Box::new(self.stream_control.clone()),
            playout: Box::new(move || audio.video_playout(false)),
            initial_sink: None,
        }
    }

    fn announced(&self, track: ForwardedTrack) {
        let _ = self.announcements.send(track);
    }

    async fn audio(&self, track: AudioTrack) {
        let audio = self.stream_control.audio();
        match track.metadata.id.as_str() {
            desktop_tracks::MICROPHONE => {
                let voice = match audio.add_voice() {
                    Ok(voice) => voice,
                    Err(error) => {
                        tracing::warn!(%error, "host microphone not played");
                        return;
                    }
                };
                let mut packets = 0u64;
                track.receive(None, Some(|data, timestamp, sequence| {
                    packets += 1;
                    if packets == 1 {
                        tracing::info!("host microphone heard");
                    }
                    voice.receive(data, timestamp, sequence);
                })).await;
                voice.end();
                tracing::info!(packets, "host microphone track ended");
            }
            desktop_tracks::AUDIO => {
                let generation = audio.select_source(&track.metadata.codec, track.clock_rate, track.channels);
                self.announced(track.metadata.clone());
                let deliver = generation.map(|generation| move |data, timestamp, sequence| {
                    audio.receive(generation, data, timestamp, sequence);
                });
                track.receive(Some(self.audio_ready.clone()), deliver).await;
            }
            _ => {}
        }
    }
}

impl Drop for RtpForwarder {
    fn drop(&mut self) {
        // Join handles remain with NativePeer until its explicit close, even
        // when the media consumer disappears before the signaling owner.
        self.stop.cancel();
    }
}

impl RtpForwarder {
    pub(crate) fn select_registered_video(&mut self, index: i32) -> Option<ForwardedTrack> {
        let source = self.output.tracks.get(index)?;
        let metadata = source.metadata.clone();
        self.selected_video = Some(source);
        Some(metadata)
    }
    pub(crate) fn selected_metadata(&self) -> Option<ForwardedTrack> {
        self.selected_video.as_ref().map(|v| v.metadata.clone())
    }
    pub async fn next_track(&mut self) -> Option<ForwardedTrack> {
        // PlaybackOutput holds the sender while the owner still has this lease.
        let track = tokio::select! {
            _ = self.stop.cancelled() => return None,
            track = self.announcements.recv() => track?,
        };
        if track.kind == MediaKind::Video && self.selected_video.is_none() {
            self.selected_video = track.video_index().and_then(|index| self.output.tracks.get(index));
        }
        Some(track)
    }

    pub fn video_keyframe_generation(&self) -> u64 {
        self.selected_video
            .as_ref()
            .map_or(0, |track| *track.keyframes.borrow())
    }

    pub async fn wait_for_video_keyframe_after(&mut self, generation: u64, wait: Duration) -> bool {
        let Some(track) = &self.selected_video else {
            return false;
        };
        let mut video_keyframes = track.keyframes.clone();
        tokio::time::timeout(wait, async {
            loop {
                if *video_keyframes.borrow() > generation {
                    return true;
                }
                if video_keyframes.changed().await.is_err() {
                    return false;
                }
                video_keyframes.borrow_and_update();
            }
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) async fn add_video_sink(&self, sink: VideoFrameSink) {
        self.selected_video
            .as_ref()
            .expect("video selected before attaching sink")
            .add_sink(sink)
            .await;
    }

    pub fn start(&self) {
        self.forwarding_started.send_replace(true);
        if let Some(track) = &self.selected_video {
            track.start();
        }
    }
    pub(crate) fn start_audio(&self) {
        self.forwarding_started.send_replace(true);
    }
}

impl Default for RtpForwardConfig {
    fn default() -> Self {
        Self {
            video_track_id: Some("video_0".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use farwing_net::rtc::PicturePath;

    #[test]
    fn the_wanted_connection_takes_over_at_its_keyframe() {
        let picture = PicturePath::new(std::sync::Arc::new(
            crate::diagnostics::performance::PerformanceMonitor::new(""),
        ));
        assert!(picture.admit(0, false));
        // Joining a room: the forwarder's frames wait for a keyframe while
        // the host's go on.
        picture.want(1);
        assert!(!picture.admit(1, false));
        assert!(picture.admit(0, false));
        assert!(picture.needed(1) && picture.needed(0));
        assert!(picture.admit(1, true));
        assert_eq!(picture.shown(), 1);
        assert!(!picture.admit(0, true));
        assert!(!picture.needed(0));
        // Another layer through a second connection.
        picture.want(2);
        assert!(picture.admit(1, false));
        assert!(!picture.admit(2, false));
        assert!(picture.admit(2, true));
        assert!(!picture.admit(1, true) && !picture.needed(1));
        // Leaving: back to the host's at its keyframe.
        picture.want(0);
        assert!(picture.admit(2, false));
        assert!(!picture.admit(0, false));
        assert!(picture.admit(0, true));
        assert_eq!(picture.shown(), 0);
        assert!(!picture.admit(2, true));
    }
}
