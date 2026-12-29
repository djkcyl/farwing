//! Bind the shared multi-screen player to the native decoder and its window.
use super::{NativeViewerSession, ViewerDisplayHandle, ViewerLaunchConfig};
use crate::features::stream_control::{DisplayTopologyStatus, RemoteScreen, StreamControlHandle};
use crate::i18n::t;
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::transport::rtc::NativePeer;
use anyhow::{Result, bail};
use farwing_client_core::session::controller::screens::{Decoder, Issue, Playback};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct ScreenPlayback {
    pub(crate) device_switch: Option<super::device_switch::DeviceSwitcher>,
    playback: Arc<Playback<NativePeer, NativeViewerSession>>,
    control: StreamControlHandle,
    profile: ConnectionMediaProfile,
    alias: String,
}

impl ScreenPlayback {
    pub(crate) fn new(
        peer: &Arc<NativePeer>,
        profile: ConnectionMediaProfile,
        alias: &str,
        initial: i32,
    ) -> Self {
        Self {
            device_switch: None,
            playback: Playback::new(peer, initial, message),
            control: peer.stream_control_handle(),
            profile,
            alias: alias.to_owned(),
        }
    }

    pub(crate) fn topology(&self) -> DisplayTopologyStatus {
        self.playback.topology()
    }

    pub(crate) fn screens(&self) -> Vec<RemoteScreen> {
        self.playback.screens()
    }

    pub(crate) fn set_visible(&self, screens: Vec<i32>) {
        self.playback.set_visible(screens);
    }

    pub(crate) fn focus(&self, screen_id: i32) {
        self.playback.focus(screen_id);
    }

    pub(crate) fn register(&self, session: Arc<NativeViewerSession>) {
        self.playback.register(session);
    }

    pub(crate) fn close_decoders(&self) {
        self.playback.close_decoders();
    }

    pub(crate) fn open(
        &self,
        screen_id: i32,
        display: ViewerDisplayHandle,
        replace: Option<i32>,
        cancelled_pending: Option<i32>,
        ready: impl FnOnce() + Send + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<Result<Arc<NativeViewerSession>>>,
    ) {
        let alias = self.alias.clone();
        let profile = self.profile;
        let control = self.control.clone();
        self.playback.open(
            screen_id,
            move |track, (width, height)| async move {
                let mut session = NativeViewerSession::launch(ViewerLaunchConfig {
                    codec: codec(&track.metadata.codec)?,
                    decoder: profile.decoder,
                    title: format!("{}{alias}", crate::VIEWER_TITLE_PREFIX),
                    initial_width: width,
                    initial_height: height,
                    frame_rate: profile.stream_fps,
                    performance: track.performance.clone(),
                    stream_control: control,
                    display,
                })
                .await?;
                session.track_index = track.index;
                Ok(session)
            },
            replace,
            cancelled_pending,
            ready,
        )
    }
}

impl Decoder for NativeViewerSession {
    fn track_index(&self) -> i32 {
        self.track_index
    }
    fn screen_id(&self) -> i32 {
        self.screen_id()
    }
    fn bind_screen(&self, screen: &RemoteScreen) -> bool {
        self.bind_screen(screen)
    }
    fn is_software(&self) -> bool {
        self.is_software()
    }
    fn decode_paused(&self) -> bool {
        self.decode_paused()
    }
    async fn pause_software(&self) -> Result<()> {
        self.pause_software().await
    }
    fn resume_decode(&self) -> bool {
        self.resume_decode()
    }
    fn close(&self) {
        self.close_handle().close()
    }
}

fn message(issue: Issue) -> &'static str {
    let text = &t().viewer;
    match issue {
        Issue::Disconnected => text.display_disconnected,
        Issue::NoVideo => text.display_no_video,
        Issue::Closed => text.viewer_connection_closed,
        Issue::MappingChanged => text.display_mapping_changed,
        Issue::DecoderTimeout => text.screen_decoder_timeout,
    }
}

fn codec(value: &str) -> Result<VideoCodec> {
    match value.to_ascii_lowercase().as_str() {
        "video/h264" => Ok(VideoCodec::H264),
        "video/h265" | "video/hevc" => Ok(VideoCodec::H265),
        "video/av1" => Ok(VideoCodec::Av1),
        _ => bail!((t().viewer.unsupported_video_codec)(value)),
    }
}
