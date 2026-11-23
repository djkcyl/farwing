use super::statistics::sample_network_performance;
use super::tracks::{PlaybackOutput, RtpForwardConfig, RtpForwarder, VideoTrackRegistry};
use super::SessionWorkers;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::StreamControlHandle;
use crate::media::desktop_tracks;
use crate::media::{TransportChoice, VideoCodec};
use anyhow::Result;
use farwing_net::channel::Channel;
use farwing_net::fct::ControlReceiver;
use farwing_net::rtc::{ConnectionCore, RTP_DEFAULT_RTT, send_picture_loss_indication};
use farwing_net::rtc::controller::{ControllerPeer, IcePolicy, PeerState};
use farwing_protocol::realtime::IceServer;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

pub(crate) struct DataChannels {
    pub(crate) port_mapping: Arc<crate::features::port_mapping::Transport>,
    pub(crate) _local_channels: Vec<Channel>,
    pub(crate) stream_control: StreamControlHandle,
    pub(crate) control_receiver: ControlReceiver,
    pub(crate) workers: Arc<SessionWorkers>,
}

pub struct NativePeer {
    pub(crate) rtc: ControllerPeer,
    pub(super) performance: PerformanceMonitor,
    pub(super) nack_rtt_micros: Arc<AtomicU64>,
    data_channels: DataChannels,
    pub(super) video_tracks: VideoTrackRegistry,
    /// The video tracks while the host forwards them through the server.
    pub(super) forwarding: Arc<super::forward::Forwarding>,
}

impl NativePeer {
    pub(crate) fn port_mapping(&self) -> Arc<crate::features::port_mapping::Transport> {
        Arc::clone(&self.data_channels.port_mapping)
    }

    pub(crate) async fn with_channels(
        ice_servers: Vec<IceServer>,
        transport: TransportChoice,
        bind: impl AsyncFnOnce(&ConnectionCore, PerformanceMonitor) -> Result<DataChannels>,
    ) -> Result<Self> {
        let policy = match transport {
            TransportChoice::Auto => IcePolicy::Auto,
            TransportChoice::P2p => IcePolicy::P2p,
            TransportChoice::Relay => IcePolicy::Relay,
        };
        let rtc = ControllerPeer::new(ice_servers, policy, crate::transport::nat::config()).await?;
        let core = rtc.core();
        let connection = &core.connection;
        let performance = PerformanceMonitor::new(crate::i18n::t().session.auto);
        let nack_rtt_micros = Arc::new(AtomicU64::new(
            RTP_DEFAULT_RTT.as_micros().min(u128::from(u64::MAX)) as u64,
        ));
        let (audio_track, audio_sender) = farwing_net::rtc::receive::add_tracks(
            core, desktop_tracks::AUDIO, desktop_tracks::VIDEO.len(),
        ).await?;
        let data_channels = bind(core, performance.clone()).await?;
        let stream_control = data_channels.stream_control.clone();
        rtc.on_state(move |state| stream_control.set_transport_connected(state == PeerState::Connected));
        let video_tracks = VideoTrackRegistry::default();
        let microphone = data_channels.stream_control.microphone().clone();
        data_channels.workers.spawn(async move {
            microphone.send(audio_track).await;
        });
        let microphone = data_channels.stream_control.microphone().clone();
        let reports = data_channels.stream_control.microphone().clone();
        let reports_sender = audio_sender.clone();
        let reports_connection = Arc::downgrade(connection);
        data_channels.workers.spawn(async move {
            reports
                .send_reports(reports_connection, reports_sender)
                .await;
        });
        data_channels.workers.spawn(async move {
            microphone.feedback(audio_sender).await;
        });
        data_channels.workers.spawn(sample_network_performance(
            Arc::clone(connection),
            performance.clone(),
            Arc::clone(&nack_rtt_micros),
            rtc.rtcp_timing().clone(),
            data_channels.stream_control.clone(),
            video_tracks.clone(),
        ));
        Ok(Self {
            rtc,
            performance,
            nack_rtt_micros,
            data_channels,
            video_tracks,
            forwarding: Arc::default(),
        })
    }

    pub(crate) fn forwarding_context(&self) -> (Arc<super::forward::Forwarding>, super::forward::HostSide) {
        let context = super::forward::HostSide {
            workers: Arc::downgrade(&self.data_channels.workers),
            stop: self.data_channels.workers.shutdown.child_token(),
            ice_servers: self.rtc.ice_servers(),
            tracks: self.video_tracks.clone(),
            rtt_micros: self.nack_rtt_micros.clone(),
        };
        (self.forwarding.clone(), context)
    }

    pub fn performance_monitor(&self) -> PerformanceMonitor {
        self.performance.clone()
    }

    pub(crate) fn video_tracks(&self) -> VideoTrackRegistry {
        self.video_tracks.clone()
    }
    pub(crate) fn pause_video(&self) {
        for track in self.video_tracks.all() {
            track.pause();
        }
    }

    pub(crate) fn spawn_viewing_task(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.data_channels.workers.spawn(task);
    }

    pub(crate) fn stream_control_handle(&self) -> StreamControlHandle {
        self.data_channels.stream_control.clone()
    }

    pub(crate) fn set_stream_video_stream(&self, codec: VideoCodec, video_track_index: i32) {
        self.select_video_statistics(video_track_index);
        self.data_channels
            .stream_control
            .set_video_stream(codec, video_track_index);
    }

    pub(crate) fn select_viewed_video_track(&self, video_track_index: i32) {
        self.select_video_statistics(video_track_index);
        self.data_channels
            .stream_control
            .select_viewed_video_track(video_track_index);
    }

    pub(super) fn select_video_statistics(&self, video_track_index: i32) {
        if let Some(track) = self.video_tracks.get(video_track_index) {
            self.rtc.rtcp_timing().select_video(track.metadata.ssrc);
        }
        if let Ok(index) = u64::try_from(video_track_index) {
            self.performance.set_active_video_track(index);
        }
    }

    pub(crate) fn configure_network_control(
        &self,
        transport: TransportChoice,
        server_forced: bool,
        denied: Option<&'static str>,
    ) {
        self.stream_control_handle().network_control().configure(
            transport == TransportChoice::Relay,
            server_forced,
            self.rtc.has_relay(),
            denied,
        );
    }

    pub(crate) fn control_receiver(&self) -> ControlReceiver {
        self.data_channels.control_receiver.clone()
    }

    pub(crate) async fn selected_route_details(&self) -> Option<String> {
        self.rtc.selected_route_details().await
    }

    pub async fn request_keyframe(&self, media_ssrc: u32) -> Result<()> {
        tracing::debug!(media_ssrc, "keyframe requested");
        // A forwarded track gets its keyframes through the forwarder.
        let forwarded = self
            .video_tracks
            .all()
            .into_iter()
            .find(|source| source.metadata.ssrc == media_ssrc)
            .and_then(|source| self.forwarding.keyframe_target(source.index));
        if let Some((connection, ssrc)) = forwarded {
            let _ = send_picture_loss_indication(&connection, ssrc).await;
        }
        send_picture_loss_indication(&self.rtc.core().connection, media_ssrc).await
    }

    /// Install a decrypted-RTP forwarding callback. The returned channel emits
    /// negotiated codec/PT metadata needed by local media consumers.
    pub async fn install_rtp_forwarder(&self, config: RtpForwardConfig) -> Result<RtpForwarder> {
        let (announcement_tx, announcements) = mpsc::unbounded_channel();
        let (forwarding_started, audio_ready) = watch::channel(false);
        let stop = self.data_channels.workers.shutdown.child_token();
        let output = Arc::new(PlaybackOutput {
            tracks: self.video_tracks.clone(),
            announcements: announcement_tx,
            audio_ready,
            performance: self.performance.clone(),
            nack_rtt_micros: Arc::clone(&self.nack_rtt_micros),
            stream_control: self.data_channels.stream_control.clone(),
        });
        farwing_net::rtc::receive::attach(
            self.rtc.core(),
            &self.data_channels.workers,
            stop.clone(),
            self.rtc.rtcp_timing(),
            config.video_track_id,
            &output,
        );
        Ok(RtpForwarder {
            stop,
            announcements,
            forwarding_started,
            output,
            selected_video: None,
        })
    }

    pub async fn close(&self) -> Result<()> {
        self.data_channels.stream_control.microphone().close().await;
        #[cfg(windows)]
        self.data_channels.stream_control.file_transfer().close();
        #[cfg(windows)]
        self.data_channels.stream_control.diagnostics().close();
        #[cfg(windows)]
        self.data_channels.stream_control.clipboard().suspend();
        self.data_channels.port_mapping.close();
        self.data_channels.stream_control.mouse().close().await;
        self.data_channels.workers.close().await;
        self.data_channels.stream_control.audio().close().await;
        self.rtc.core().close().await
    }
}

impl Drop for NativePeer {
    fn drop(&mut self) {
        self.data_channels.stream_control.microphone().stop();
        #[cfg(windows)]
        self.data_channels.stream_control.diagnostics().close();
        #[cfg(windows)]
        self.data_channels.stream_control.clipboard().suspend();
        self.data_channels.stream_control.mouse().set_ready(false);
        // Normal paths await close(). This also retires application tasks on
        // an exceptional owner drop instead of leaving them to hold the peer.
        self.data_channels.workers.shutdown.cancel();
    }
}
