//! Bind the shared multi-screen player to Linux decoder workers and egui viewports.
use super::{LinuxDecoder, Playback, VideoPicture};
use crate::features::stream_control::{RemoteScreen, StreamControlHandle};
use crate::i18n::t;
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::transport::rtc::{NativePeer, VideoFrameSink};
use anyhow::Result;
use farwing_client_core::session::controller::{
    connection::VideoInput,
    screens::{self, Decoder, Issue},
    viewing::VideoPlayer,
};
use std::sync::Arc;

pub(crate) struct LinuxVideo {
    decoder: LinuxDecoder,
    streams: ScreenStreams,
    viewport: egui::ViewportId,
}

impl LinuxVideo {
    pub(crate) async fn launch(
        peer: &Arc<NativePeer>,
        input: VideoInput,
        ctx: egui::Context,
        viewport: egui::ViewportId,
    ) -> Result<Self> {
        let profile = input.profile;
        let control = peer.stream_control_handle();
        let decoder = LinuxDecoder::start(
            ctx,
            profile,
            input.index,
            input.codec,
            input.performance,
            (profile.local_display.width, profile.local_display.height),
        )?;
        if let Some(screen) = control.snapshot().screens.iter()
            .find(|screen| screen.video_track_index == input.index)
        {
            decoder.bind_screen(screen);
        }
        let streams = ScreenStreams {
            playback: screens::Playback::new(peer, decoder.screen_id(), message),
            control,
            profile,
        };
        Ok(Self { decoder, streams, viewport })
    }

    pub(crate) fn into_playback(self) -> Playback {
        let decoder = Arc::new(self.decoder);
        self.streams.playback.register(decoder.clone());
        let picture = VideoPicture::new(decoder, self.viewport);
        Playback::video(self.streams, picture)
    }
}

impl VideoPlayer for LinuxVideo {
    fn video_sink(&self) -> VideoFrameSink {
        self.decoder.video_sink()
    }

    fn ensure_running(&self) -> Result<()> {
        self.decoder.ensure_running()
    }

    async fn startup(&mut self) -> Result<()> {
        self.decoder.startup().await
    }
}

#[derive(Clone)]
pub(super) struct ScreenStreams {
    pub(super) playback: Arc<screens::Playback<NativePeer, LinuxDecoder>>,
    control: StreamControlHandle,
    profile: ConnectionMediaProfile,
}

impl ScreenStreams {
    pub(super) fn control(&self) -> &StreamControlHandle {
        &self.control
    }

    pub(super) fn screen(&self, id: i32) -> Option<RemoteScreen> {
        self.playback.screens().into_iter().find(|screen| screen.id == id)
    }

    pub(super) fn open(
        &self,
        ctx: egui::Context,
        viewport: egui::ViewportId,
        screen: i32,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<Result<Arc<LinuxDecoder>>>,
    ) {
        let profile = self.profile;
        let context = ctx.clone();
        self.playback.open(
            screen,
            move |track, size| async move {
                let codec = match track.metadata.codec.to_ascii_lowercase().as_str() {
                    "video/h264" => VideoCodec::H264,
                    "video/h265" | "video/hevc" => VideoCodec::H265,
                    "video/av1" => VideoCodec::Av1,
                    value => anyhow::bail!((t().viewer.unsupported_video_codec)(value)),
                };
                LinuxDecoder::start(context, profile, track.index, codec, track.performance.clone(), size)
            },
            None,
            None,
            move || ctx.request_repaint_of(viewport),
        )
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
