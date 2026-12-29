//! Connection setup shared by viewers, transfers, diagnostics and forwarding rules.
use super::peer::SessionPeer;
use super::progress::{ConnectionProgressReporter, report_progress};
use super::tracks::{ForwardedTrack, MediaKind, RtpForwardConfig, RtpForwarder};
use super::video::{preferred_track, video_format};
use super::{cancellable, room_released, shared};
use crate::account::api::{DeviceInfo, RealtimeTicket};
use crate::account::client::{AccountClient, AccountDevice, AccountSession};
use crate::account::feature_ability::FeaturePolicy;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::controller::{
    StreamControlPreferences, connect_options, default_settings,
    handle::{StreamControlHandle, saved_preferences},
};
use crate::features::viewing_settings::store::{PreferenceWriter, ViewingSettingsStore};
use crate::i18n::t;
use crate::media::{
    ConnectionMediaOptions, ConnectionMediaProfile, LocalDisplayInfo, TransportChoice, VideoCodec,
};
use crate::session::signal::{
    SignalSession,
    driver::{NegotiationEvent, NetworkEvents},
    identity::Local,
    negotiation::ControlPurpose,
    presence_available,
};
use crate::transport::nat::NetworkProfile;
use anyhow::{Context, Result};
use farwing_net::rtc::VideoFrameSink;
use farwing_protocol::realtime::{IceServer, SessionStart};
use farwing_protocol::session::Decoder;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub type Connections<P> = shared::Pool<P, RtpForwarder>;

/// Local inputs to the shared session request.
pub struct MediaSupport {
    pub decoders: Vec<Decoder>,
    pub display_hdr: bool,
}

impl MediaSupport {
    fn session_start(
        &self,
        device_id: &str,
        profile: ConnectionMediaProfile,
        preferences: StreamControlPreferences,
        purpose: ControlPurpose,
        visit: &str,
        e2ee_only: bool,
    ) -> Result<SessionStart> {
        crate::session::signal::negotiation::build_session_start(
            device_id,
            connect_options(
                &self.decoders,
                profile,
                preferences,
                self.display_hdr,
                e2ee_only,
            ),
            purpose,
            visit,
        )
    }
}

/// A frontend owns its session pool and the native devices bound to each peer.
pub trait ConnectionPeer: AsRef<SessionPeer> + Send + Sync + Sized + 'static {
    fn sessions() -> &'static Connections<Self>;
    fn network() -> &'static NetworkProfile;
    fn local_display() -> Result<LocalDisplayInfo>;
    fn network_events() -> impl NetworkEvents<Path: Sync> + 'static;
    fn connect_signal(
        room: RealtimeTicket,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<SignalSession>> + Send;
    fn create(
        servers: Vec<IceServer>,
        transport: TransportChoice,
        profile: ConnectionMediaProfile,
    ) -> impl Future<Output = Result<Self>> + Send;
    fn media_support(profile: ConnectionMediaProfile, hdr_requested: bool) -> Result<MediaSupport>;
}

/// A service retains the application owner along with the signed-in account.
pub trait ServiceClient: AccountClient {
    type Peer: ConnectionPeer;
}

pub struct ControllerConnection<P: ConnectionPeer> {
    pub peer: Arc<P>,
    pub(super) forwarder: shared::ForwarderLease<P, RtpForwarder>,
    pub(super) profile: ConnectionMediaProfile,
    pub(super) preference_writer: Option<PreferenceWriter>,
    pub(super) local_preference_writer: Option<PreferenceWriter>,
}

pub struct ConnectionSummary {
    pub alias: String,
}

pub struct VideoInput {
    pub track: ForwardedTrack,
    pub index: i32,
    pub codec: VideoCodec,
    pub profile: ConnectionMediaProfile,
    pub performance: PerformanceMonitor,
}

pub struct PlaybackSummary {
    pub track_id: String,
    pub codec: &'static str,
}

impl<P: ConnectionPeer> ControllerConnection<P> {
    pub fn session_peer(&self) -> &SessionPeer {
        self.peer.as_ref().as_ref()
    }
    pub(super) async fn close_after_startup_error(self, error: anyhow::Error) -> anyhow::Error {
        // Peer teardown can close RTP/decoder input before the signal task has
        // finished cleanup. Preserve the explicit leave instead of that symptom.
        match self.close().await {
            Err(ended) if room_released(&ended) => ended,
            _ => error,
        }
    }
    pub async fn connect_files<D: AccountDevice>(
        client: &AccountSession<D>,
        device: &DeviceInfo,
        policy: FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            ControlPurpose::FileTransfer,
        )
        .await
    }
    /// A session for the host's diagnostic bundle: needs only the
    /// diagnostics permission.
    pub async fn connect_diagnostics<D: AccountDevice>(
        client: &AccountSession<D>,
        device: &DeviceInfo,
        policy: FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            ControlPurpose::Diagnostics,
        )
        .await
    }
    /// A viewing session without a window or playback, for scripted input
    /// (`dev input`). Video is negotiated but no screen is captured.
    pub async fn connect_headless<D: AccountDevice>(
        client: &AccountSession<D>,
        device: &DeviceInfo,
        policy: FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let connection = Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            ControlPurpose::Viewing,
        )
        .await?;
        connection
            .stream_control_handle()
            .mouse()
            .set_keyboard_platform(device.platform);
        Ok(connection)
    }
    /// A session for the host's cameras only, without a window.
    pub async fn connect_headless_camera<D: AccountDevice>(
        client: &AccountSession<D>,
        device: &DeviceInfo,
        policy: FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            ControlPurpose::Camera,
        )
        .await
    }
    pub(crate) async fn connect_business<D: AccountDevice>(
        client: &AccountSession<D>,
        device: &DeviceInfo,
        policy: FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
        purpose: ControlPurpose,
    ) -> Result<Self> {
        let key = shared::key(&client.device_id(), &device.device_id);
        let _gate = P::sessions().acquire_connection(&key, cancel).await?;
        let display = P::local_display().unwrap_or(LocalDisplayInfo::FALLBACK);
        let mut profile = options.resolve(display)?;
        profile.camera_only = purpose == ControlPurpose::Camera;
        profile.headless = matches!(purpose, ControlPurpose::Viewing | ControlPurpose::Camera);
        if let Ok(store) = P::network()
            .data_dir()
            .and_then(|dir| ViewingSettingsStore::new(&dir, client.user_id(), &device.device_id))
            && let Ok(Some(settings)) = store.load().await
        {
            profile.stream_fps = settings.frame_rate.value(display);
            profile.decoder_fps_cap = display.refresh_hz.max(profile.stream_fps);
        }
        if let Some(session) = P::sessions().get(&key) {
            return Self::from_shared(session, profile, purpose.needs_media());
        }
        let presence = presence_available(&client.device_id(), client.user_id());
        let room = cancellable(
            cancel,
            client.join_device(&device.device_id, purpose.wire(), presence, ""),
        )
        .await?;
        let session_id = room.session_id.clone();
        let connection = Self::establish(
            room,
            Local::new(client.client_identity()?),
            profile,
            policy,
            options.transport,
            None,
            crate::media::audio::AudioSettings {
                volume: 0,
                muted: true,
            },
            None,
            cancel,
            purpose,
        )
        .await?;
        P::sessions().register(key, &connection.forwarder.session, client.ended());
        // The host may forward the picture through the server (§5.4 of
        // `docs/protocol/deployment-design.md`).
        connection.follow_forwarding(client, session_id).await;
        Ok(connection)
    }
    /// Follow the host's forwarding instructions for server session
    /// `session_id` (`docs/protocol/deployment-design.md` §5.4).
    pub(super) async fn follow_forwarding<D: AccountDevice>(
        &self,
        client: &AccountSession<D>,
        session_id: Option<String>,
    ) {
        let Some(session) = session_id else { return };
        match client.request(|api| async move { Ok(api) }).await {
            Ok(api) => self
                .session_peer()
                .start_forwarding(api, session, || P::network().load().aggressive_punching),
            Err(error) => tracing::warn!(%error, "no server API for forwarding"),
        }
    }
    pub(super) fn from_shared(
        session: Arc<shared::Session<P, RtpForwarder>>,
        profile: ConnectionMediaProfile,
        viewing: bool,
    ) -> Result<Self> {
        Ok(Self {
            peer: Arc::clone(&session.peer),
            forwarder: session.lease(viewing)?,
            profile,
            preference_writer: None,
            local_preference_writer: None,
        })
    }
    /// A camera session shows the host's first camera that can be opened.
    async fn open_first_camera(&self) -> Result<i32> {
        let handle = self.stream_control_handle();
        handle.wait_media_control().await?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let cameras = handle.cameras();
            if let Some(camera) = cameras.iter().find(|c| c.unavailable.is_empty()) {
                handle.open_camera(camera.id).await?;
                return Ok(camera.id);
            }
            if let Some(camera) = cameras.first() {
                anyhow::bail!("{}", camera.unavailable);
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "{}",
                t().camera.not_found
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    pub(super) async fn activate_viewing(&self) -> Result<()> {
        if self.profile.audio_only {
            return self.start_listening().await;
        }
        let handle = self.stream_control_handle();
        let screen = handle.wait_initial_screen().await?;
        handle.set_viewing_enabled(true);
        handle.set_screen_capture(screen, true).await?;
        handle.set_viewing_enabled(true);
        Ok(())
    }
    pub(super) async fn start_listening(&self) -> Result<()> {
        let handle = self.stream_control_handle();
        handle.wait_media_control().await?;
        self.session_peer().pause_video();
        handle.set_video_enabled(false).await?;
        self.forwarder.start_audio();
        handle.playback().start()?;
        self.performance_monitor()
            .set_decoder(t().session.audio_only);
        Ok(())
    }
    pub fn port_mapping_transport(
        &self,
    ) -> Arc<crate::features::port_mapping::transport::Transport> {
        self.session_peer().port_mapping()
    }
    async fn wait_hello(&self) -> Result<()> {
        let control = self.stream_control_handle();
        let changed = control.protocol_notifications();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let wake = changed.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                if control.handshake_status().connected {
                    break;
                }
                wake.await;
            }
        })
        .await
        .map_err(Into::into)
    }

    pub async fn wait_port_mapping_ready(&self) -> Result<()> {
        self.wait_hello()
            .await
            .context(t().session.error_port_forwarding_not_ready)?;
        self.port_mapping_transport().wait_ready().await
    }

    pub async fn wait_file_transfer_ready(&self) -> Result<()> {
        self.wait_hello()
            .await
            .context(t().features.transfer_connection_not_ready)?;
        self.stream_control_handle()
            .file_transfer()
            .wait_ready()
            .await
    }
    pub fn stream_control_handle(&self) -> StreamControlHandle {
        self.session_peer().stream_control().clone()
    }

    pub fn performance_monitor(&self) -> crate::diagnostics::performance::PerformanceMonitor {
        self.session_peer().performance_monitor()
    }

    pub async fn prepare_video(&mut self) -> Result<VideoInput> {
        let camera = if self.profile.camera_only {
            Some(self.open_first_camera().await?)
        } else {
            if self.profile.headless {
                // A headless session has no window to request its initial source.
                self.activate_viewing().await?;
            }
            None
        };
        let video = self.select_video_track(camera).await?;
        let (codec, index) = video_format(&video)?;
        self.session_peer().set_stream_video_stream(codec, index);
        self.stream_control_handle().begin_video(self.profile);
        let performance = self.performance_monitor().for_video_track(index as u64);
        let name = match codec {
            VideoCodec::H264 => "H.264/AVC",
            VideoCodec::H265 => "H.265/HEVC",
            VideoCodec::Av1 => "AV1",
        };
        performance.set_video_codec(format!("{name} · RTP PT {}", video.payload_type));
        Ok(VideoInput {
            track: video,
            index,
            codec,
            profile: self.profile,
            performance,
        })
    }

    pub async fn start_video(
        &self,
        ssrc: u32,
        sink: VideoFrameSink,
        reporter: Option<&ConnectionProgressReporter>,
    ) -> Result<u64> {
        self.forwarder.add_video_sink(sink).await;
        let generation = self.forwarder.video_keyframe_generation();
        self.forwarder.start();
        if !self.profile.headless
            && let Err(error) = self.stream_control_handle().playback().start()
        {
            tracing::warn!(%error, "native audio did not start; video remains available");
        }
        report_progress(reporter, 12, t().session.progress_waiting_picture, "");
        self.session_peer().request_keyframe(ssrc).await?;
        Ok(generation)
    }

    async fn select_video_track(&mut self, camera: Option<i32>) -> Result<ForwardedTrack> {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let snapshot = self.stream_control_handle().snapshot();
                let current = snapshot.remote_display.as_ref().map(|d| d.screen_id);
                let preferred = preferred_track(&snapshot.screens, current, camera);
                if let Some(index) = preferred {
                    if let Some(track) = self.forwarder.select_registered_video(index) {
                        return Ok::<_, anyhow::Error>(track);
                    }
                } else if camera.is_none() && let Some(track) = self.forwarder.selected_metadata() {
                    return Ok(track);
                }
                tokio::select! {
                    track = self.forwarder.next_track() => {
                        let track = track.context("remote RTP track channel closed")?;
                        if preferred.is_none() && camera.is_none() && track.kind == MediaKind::Video {
                            return Ok(track);
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await
        .context("remote device sent no video RTP within 12 seconds")?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn establish(
        room: RealtimeTicket,
        local: Local,
        profile: ConnectionMediaProfile,
        features: FeaturePolicy,
        transport: TransportChoice,
        preferences: Option<StreamControlPreferences>,
        audio_settings: crate::media::audio::AudioSettings,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        purpose: ControlPurpose,
    ) -> Result<Self> {
        tracing::info!(
            ?profile,
            ?transport,
            via_presence = room.via_presence,
            "establishing controller connection"
        );
        let signal = if room.via_presence {
            // The session rides on this process's presence connection (§11).
            let sid = room
                .session_id
                .as_deref()
                .context(t().session.error_session_without_id)?;
            report_progress(reporter, 4, t().session.progress_connecting_server, "");
            SignalSession::carried(&local.identity.device_id, sid)
                .context("signal over the presence connection")?
        } else {
            report_progress(reporter, 4, t().session.progress_connecting_server, "");
            P::connect_signal(room, cancel)
                .await
                .context("connect controller signaling")?
        };
        report_progress(reporter, 4, t().session.progress_server_connected, "");
        Self::establish_on(
            signal,
            local,
            profile,
            features,
            transport,
            preferences,
            audio_settings,
            reporter,
            cancel,
            purpose,
            "",
        )
        .await
    }

    /// Negotiate a session on an open signalling connection: the server's,
    /// or a host's direct endpoint (`docs/protocol/v2-design.md` §12).
    #[allow(clippy::too_many_arguments)]
    pub async fn establish_on(
        mut signal: SignalSession,
        local: Local,
        profile: ConnectionMediaProfile,
        features: FeaturePolicy,
        transport: TransportChoice,
        preferences: Option<StreamControlPreferences>,
        audio_settings: crate::media::audio::AudioSettings,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        purpose: ControlPurpose,
        visit: &str,
    ) -> Result<Self> {
        report_progress(
            reporter,
            5,
            t().session.progress_requesting,
            format!("{} FPS · {}", profile.stream_fps, profile.codec.label()),
        );
        let handshake = async {
            tracing::debug!(?profile, "starting session handshake");
            let initial =
                preferences.unwrap_or_else(|| saved_preferences(default_settings(profile)));
            let support = P::media_support(profile, initial.settings.hdr)?;
            tracing::info!(decoders = ?support.decoders, "offering native decoders");
            let start = support.session_start(
                &local.identity.device_id,
                profile,
                initial,
                purpose,
                visit,
                P::network().current().e2ee_only,
            )?;
            signal.start_controller(local, start).await
        };
        let control = match cancellable(cancel, handshake).await {
            Ok(control) => control,
            Err(error) => {
                let _ = signal.close().await;
                return Err(error).context("complete controller handshake");
            }
        };
        report_progress(
            reporter,
            5,
            t().session.progress_accepted,
            if control.force_relay {
                t().session.progress_relay_only
            } else {
                ""
            },
        );
        let transport = control.transport(transport);
        report_progress(reporter, 6, t().session.progress_preparing, "");
        let native = match P::create(control.ice_servers.clone(), transport, profile).await {
            Ok(peer) => Arc::new(peer),
            Err(error) => {
                let _ = signal.close().await;
                return Err(error).context("create native WebRTC peer");
            }
        };
        let peer: &SessionPeer = native.as_ref().as_ref();
        peer.stream_control().set_feature_policy(features);
        peer.stream_control().set_offer(&control.offer);
        peer.stream_control().set_viewing_enabled(matches!(
            purpose,
            ControlPurpose::Viewing | ControlPurpose::Camera
        ));
        if let Some(preferences) = preferences
            && let Err(error) = peer.stream_control().restore_preferences(preferences)
        {
            let _ = peer.close().await;
            let _ = signal.close().await;
            return Err(error);
        }
        // Restore before media can arrive or the playback window is exposed.
        peer.stream_control()
            .playback()
            .set_settings(audio_settings);
        peer.configure_network_control(
            transport,
            control.force_relay,
            crate::features::network_control::relay_denied(&control.relay),
        );
        let forward_config = RtpForwardConfig {
            video_track_id: None,
        };
        let forwarder = match peer.install_rtp_forwarder(forward_config).await {
            Ok(forwarder) => forwarder,
            Err(error) => {
                let _ = peer.close().await;
                let _ = signal.close().await;
                return Err(error).context("install decrypted RTP forwarder");
            }
        };
        report_progress(reporter, 7, t().session.progress_negotiating, "");
        let answer_installed = AtomicBool::new(false);
        // One line per stage: later candidates add no row of their own.
        let negotiation_progress = |event| match event {
            NegotiationEvent::OfferSent => {
                report_progress(reporter, 7, t().session.progress_waiting_response, "")
            }
            NegotiationEvent::LocalCandidateSent { count } => {
                if count == 1 {
                    report_progress(
                        reporter,
                        if answer_installed.load(Ordering::Acquire) {
                            8
                        } else {
                            7
                        },
                        t().session.progress_finding_route,
                        "",
                    );
                }
            }
            NegotiationEvent::AnswerInstalled => {
                answer_installed.store(true, Ordering::Release);
                report_progress(reporter, 8, t().session.progress_responded, "");
            }
            NegotiationEvent::RemoteCandidateInstalled { count } => {
                if count == 1 {
                    report_progress(reporter, 8, t().session.progress_choosing_route, "");
                }
            }
            NegotiationEvent::Connected => {
                report_progress(reporter, 8, t().session.progress_connected, "")
            }
        };
        if let Err(error) = cancellable(
            cancel,
            signal.negotiate(&control, peer, Some(&negotiation_progress)),
        )
        .await
        {
            let _ = peer.close().await;
            let _ = signal.close().await;
            return Err(error).context("negotiate native WebRTC session");
        }
        let route = peer.selected_route_details().await.unwrap_or_default();
        report_progress(reporter, 8, t().session.progress_route_chosen, route);
        peer.stream_control().network_control().connected(true);
        let (signal_shutdown, signal_shutdown_receiver) = oneshot::channel();
        let signal_peer = Arc::clone(&native);
        let signal_task = tokio::spawn(async move {
            signal
                .run_controller(
                    signal_peer.as_ref().as_ref(),
                    control,
                    P::network_events(),
                    signal_shutdown_receiver,
                )
                .await
        });
        tracing::info!("controller WebRTC negotiation complete");
        let session = P::sessions().start(native, forwarder, signal_shutdown, signal_task);
        Self::from_shared(session, profile, purpose.needs_media())
    }

    pub async fn keep_alive(mut self, mut shutdown: oneshot::Receiver<()>) -> Result<()> {
        let result = tokio::select! {
            result = self.forwarder.session.ended() => result,
            _ = &mut shutdown => Ok(()),
        };
        if let Some(writer) = &mut self.preference_writer {
            writer.finish().await;
        }
        if let Some(writer) = &mut self.local_preference_writer {
            writer.finish().await;
        }
        let closed = self.close().await;
        result.and(closed)
    }

    pub async fn close(mut self) -> Result<()> {
        if self.forwarder.viewing {
            let handle = self.stream_control_handle();
            handle.mouse().disable();
            handle.playback().suspend();
            // Local capture and clipboard permissions end before any network
            // wait. A shared file/port session must not keep a closing viewer's
            // microphone alive while screen-stop messages are backpressured.
            handle.set_viewing_enabled(false);
            if Arc::strong_count(&self.forwarder.session) > 1 {
                for screen in handle.snapshot().screens {
                    let _ = handle.set_screen_capture(screen.id, false).await;
                }
            }
        }
        let result = if Arc::strong_count(&self.forwarder.session) == 1 {
            self.forwarder.session.request_close();
            self.forwarder.session.ended().await
        } else {
            Ok(())
        };
        if let Some(writer) = &mut self.preference_writer {
            writer.finish().await;
        }
        if let Some(writer) = &mut self.local_preference_writer {
            writer.finish().await;
        }
        result
    }
}

pub async fn deliver_local_wake(
    action: crate::account::power::PowerAction,
    receipt: &mut crate::account::power::PowerReceipt,
    wake: impl AsyncFnOnce(&farwing_protocol::api::WolTarget) -> Result<u32>,
) {
    if action == crate::account::power::PowerAction::Wake
        && receipt.current_device_in_same_network == Some(true)
        && let Some(target) = &receipt.target
    {
        // The server may already have instructed other devices to help.
        let sent = wake(target).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "local Wake-on-LAN broadcast failed");
            0
        });
        receipt.local_packets = Some(sent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use farwing_protocol::api::Purpose;

    #[test]
    fn session_start_keeps_purpose_visit_and_decoder_requirements() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let decoder = Decoder {
            codec: farwing_protocol::session::Codec::H264,
            chroma444: false,
            bit10: false,
            width: 1920,
            height: 1080,
            hardware: false,
            av1_visible_size: false,
        };
        let id = "a2b3c4d5e6f7g2h3";
        for (purpose, wire, visit) in [
            (ControlPurpose::Viewing, Purpose::Desktop, "direct-visit"),
            (ControlPurpose::Audio, Purpose::Audio, ""),
            (ControlPurpose::Camera, Purpose::Camera, ""),
            (ControlPurpose::FileTransfer, Purpose::Files, ""),
            (ControlPurpose::PortMapping, Purpose::Ports, ""),
            (ControlPurpose::Diagnostics, Purpose::Diagnostics, ""),
        ] {
            let media = MediaSupport {
                decoders: vec![decoder],
                display_hdr: false,
            };
            let preferences = saved_preferences(default_settings(profile));
            let start = media.session_start(id, profile, preferences, purpose, visit, true)?;
            assert_eq!(start.purpose, Some(wire));
            assert_eq!(start.visit, visit);
            assert_eq!(start.options.decoders, [decoder]);
            assert!(start.options.e2ee_only);
            let empty = MediaSupport {
                decoders: Vec::new(),
                ..media
            };
            assert!(
                empty
                    .session_start(id, profile, preferences, purpose, visit, true)
                    .is_err()
            );
        }
        Ok(())
    }
}
