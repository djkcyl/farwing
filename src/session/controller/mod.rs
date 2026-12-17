use crate::account::api::RealtimeTicket;
use crate::account::client::AuthenticatedClient;
use crate::account::power::{PowerAction, PowerReceipt};
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::StreamControlHandle;
use crate::i18n::t;
use crate::media::{
    ConnectionMediaOptions, ConnectionMediaProfile, LocalDisplayInfo, VideoCodec,
    detect_local_display,
};
use crate::transport::rtc::{
    ForwardedTrack, MediaKind, NativePeer, RtpForwardConfig, RtpForwarder,
    VideoFrameSink,
};
use crate::transport::signal::{NegotiationEvent, SignalRole, SignalSession};
use anyhow::{Context, Result};
use farwing_client_core::session::controller::video::{preferred_track, video_format};
use connection::ResolvedConnection;
#[cfg(windows)]
pub use connection::{connect_saved_alias, connect_saved_alias_with_progress};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
pub use direct::DirectRequest;
#[cfg(windows)]
pub(crate) use assist::target_label as assist_target_label;

pub use farwing_client_core::session::controller::progress::ConnectionProgressReporter;
pub(crate) use farwing_client_core::session::controller::{
    await_media_startup, cancellable, recovery, recovery_backoff, recovery_for, room_released,
    Recovery, RECOVERY_LIMIT,
};
#[cfg(windows)]
pub(crate) use farwing_client_core::session::controller::{retry_session_failure, room_replaced};
pub(crate) fn has_gui_connection(controller: &str, target: &str) -> bool {
    SESSIONS.get(&shared::key(controller, target)).is_some()
}
pub(crate) struct LocalConnectionActivity {
    pub viewing: bool,
    pub controlling: bool,
}
pub(crate) fn gui_connection_activity(
    controller: &str,
    target: &str,
) -> Option<LocalConnectionActivity> {
    SESSIONS.get(&shared::key(controller, target)).map(|session| LocalConnectionActivity {
        viewing: session.is_viewing(),
        controlling: session.peer.stream_control_handle().mouse().mode()
            != crate::features::remote_input::MouseMode::View,
    })
}
mod assist;
mod channels;
mod forwarding;
pub(crate) mod direct;
mod record;
#[cfg(target_os = "linux")]
pub(crate) use record::{VisitRecord, new_visit};
use farwing_client_core::session::controller::shared;
static SESSIONS: std::sync::LazyLock<shared::Pool<NativePeer, RtpForwarder>> =
    std::sync::LazyLock::new(shared::Pool::default);

pub(crate) fn request_audio_only(controller: &str, target: &str, enabled: bool) {
    if let Some(session) = SESSIONS.get(&shared::key(controller, target)) {
        session.peer.stream_control_handle().request_audio_only(enabled);
    }
}

pub(crate) async fn power_owned_device(
    client: &AuthenticatedClient,
    device: &crate::account::api::DeviceInfo,
    action: PowerAction,
    on_send: impl FnOnce(),
) -> Result<PowerReceipt> {
    let receipt = client.power_owned_device(device, action, on_send).await?;
    #[cfg(windows)]
    let receipt = {
        let mut receipt = receipt;
        deliver_local_wake(action, &mut receipt).await;
        receipt
    };
    Ok(receipt)
}

#[cfg(windows)]
async fn deliver_local_wake(action: PowerAction, receipt: &mut PowerReceipt) {
    if action == PowerAction::Wake
        && receipt.current_device_in_same_network == Some(true)
        && let Some(target) = &receipt.target
    {
        // The server may already have instructed other devices to help.
        let sent = crate::features::wol::wake_locally(target).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "local Wake-on-LAN broadcast failed");
            0
        });
        receipt.local_packets = Some(sent);
    }
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn local_wake_requires_server_confirmation_and_preserves_the_receipt_on_failure() {
    let mut receipt = PowerReceipt {
        assist_count: Some(2),
        target: Some(Default::default()),
        ..Default::default()
    };
    deliver_local_wake(PowerAction::Wake, &mut receipt).await;
    assert_eq!(receipt.local_packets, None);
    receipt.current_device_in_same_network = Some(true);
    deliver_local_wake(PowerAction::Reboot, &mut receipt).await;
    assert_eq!(receipt.local_packets, None);
    // An invalid target fails before enumerating interfaces or sending packets.
    deliver_local_wake(PowerAction::Wake, &mut receipt).await;
    assert_eq!(receipt.local_packets, Some(0));
    assert_eq!(receipt.assist_count, Some(2));
}

pub(crate) async fn shutdown_services() {
    crate::features::port_mapping::service::shutdown_all().await;
    crate::features::file_transfer::service::shutdown_all().await;
    crate::diagnostics::remote::service::shutdown_all().await;
    SESSIONS.shutdown_all().await;
}

use farwing_client_core::session::controller::progress::report_progress;

pub struct ControllerConnection {
    peer: Arc<NativePeer>,
    forwarder: shared::ForwarderLease<NativePeer, RtpForwarder>,
    profile: ConnectionMediaProfile,
    preference_writer: Option<crate::features::viewing_settings::PreferenceWriter>,
    local_preference_writer: Option<crate::features::viewing_settings::PreferenceWriter>,
    #[cfg(target_os = "linux")]
    linux_account: Option<Arc<AuthenticatedClient>>,
}

pub struct ConnectionSummary {
    pub alias: String,
}

pub(crate) struct VideoInput {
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

impl ControllerConnection {
    async fn close_after_startup_error(self, error: anyhow::Error) -> anyhow::Error {
        // Peer teardown can close RTP/decoder input before the signal task has
        // finished cleanup. Preserve the explicit leave instead of that symptom.
        match self.close().await {
            Err(ended) if room_released(&ended) => ended,
            _ => error,
        }
    }
    pub(crate) async fn connect_mapping(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            crate::session::negotiation::ControlPurpose::PortMapping,
        )
        .await
    }
    pub(crate) async fn connect_files(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            crate::session::negotiation::ControlPurpose::FileTransfer,
        )
        .await
    }
    /// A session for the host's diagnostic bundle: needs only the
    /// diagnostics permission.
    pub(crate) async fn connect_diagnostics(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            crate::session::negotiation::ControlPurpose::Diagnostics,
        )
        .await
    }
    /// A viewing session without a window or playback, for scripted input
    /// (`dev input`). Video is negotiated but no screen is captured.
    pub(crate) async fn connect_headless(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let connection = Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            crate::session::negotiation::ControlPurpose::Viewing,
        )
        .await?;
        connection
            .stream_control_handle()
            .mouse()
            .set_keyboard_platform(device.platform);
        Ok(connection)
    }
    /// A session for the host's cameras only, without a window.
    pub(crate) async fn connect_headless_camera(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::connect_business(
            client,
            device,
            policy,
            options,
            cancel,
            crate::session::negotiation::ControlPurpose::Camera,
        )
        .await
    }

    async fn connect_business(
        client: &AuthenticatedClient,
        device: &crate::account::api::DeviceInfo,
        policy: crate::account::feature_ability::FeaturePolicy,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
        purpose: crate::session::negotiation::ControlPurpose,
    ) -> Result<Self> {
        let key = shared::key(&client.device_id(), &device.device_id);
        let _gate = SESSIONS.acquire_connection(&key, cancel).await?;
        let display = detect_local_display().unwrap_or(LocalDisplayInfo::FALLBACK);
        let mut profile = options.resolve(display)?;
        profile.camera_only = purpose == crate::session::negotiation::ControlPurpose::Camera;
        profile.headless = matches!(
            purpose,
            crate::session::negotiation::ControlPurpose::Viewing
                | crate::session::negotiation::ControlPurpose::Camera
        );
        if let Ok(store) = client.viewing_settings_store(&device.device_id)
            && let Ok(Some(settings)) = store.load().await
        {
            profile.stream_fps = settings.frame_rate.value(display);
            profile.decoder_fps_cap = display.refresh_hz.max(profile.stream_fps);
        }
        if let Some(session) = SESSIONS.get(&key) {
            return Self::from_shared(session, profile, purpose.needs_media());
        }
        let presence =
            crate::transport::signal::presence_available(&client.device_id(), client.user_id());
        let room = cancellable(
            cancel,
            client.join_device(&device.device_id, purpose.wire(), presence, ""),
        )
        .await?;
        let session_id = room.session_id.clone();
        let connection = Self::establish(
            room,
            crate::transport::signal::identity::Local::new(client.client_identity()?),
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
            #[cfg(target_os = "linux")]
            None,
        )
        .await?;
        SESSIONS.register(key, &connection.forwarder.session, client.ended());
        // The host may forward the picture through the server (§5.4 of
        // `docs/protocol/deployment-design.md`).
        connection.follow_forwarding(client, session_id).await;
        Ok(connection)
    }
    /// Follow the host's forwarding instructions for server session
    /// `session_id` (`docs/protocol/deployment-design.md` §5.4).
    pub(super) async fn follow_forwarding(
        &self,
        client: &AuthenticatedClient,
        session_id: Option<String>,
    ) {
        let Some(session) = session_id else { return };
        match client.request(|api| async move { Ok(api) }).await {
            Ok(api) => self.peer.start_forwarding(api, session),
            Err(error) => tracing::warn!(%error, "no server API for forwarding"),
        }
    }
    fn from_shared(
        session: Arc<shared::Session<NativePeer, RtpForwarder>>,
        profile: ConnectionMediaProfile,
        viewing: bool,
    ) -> Result<Self> {
        Ok(Self {
            peer: Arc::clone(&session.peer),
            forwarder: session.lease(viewing)?,
            profile,
            preference_writer: None,
            local_preference_writer: None,
            #[cfg(target_os = "linux")]
            linux_account: None,
        })
    }
    /// A camera session shows the host's first camera that can be opened.
    async fn open_first_camera(&self) -> Result<i32> {
        let id = self.first_camera().await?;
        self.stream_control_handle().open_camera(id).await?;
        Ok(id)
    }

    async fn first_camera(&self) -> Result<i32> {
        let handle = self.stream_control_handle();
        handle.wait_media_control().await?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let cameras = handle.cameras();
            if let Some(camera) = cameras.iter().find(|c| c.unavailable.is_empty()) {
                return Ok(camera.id);
            }
            if let Some(camera) = cameras.first() {
                anyhow::bail!("{}", camera.unavailable);
            }
            anyhow::ensure!(std::time::Instant::now() < deadline, "{}", t().camera.not_found);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    async fn activate_viewing(&self) -> Result<()> {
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
    async fn start_listening(&self) -> Result<()> {
        let handle = self.stream_control_handle();
        handle.wait_media_control().await?;
        self.peer.pause_video();
        handle.set_video_enabled(false).await?;
        self.forwarder.start_audio();
        handle.audio().start()?;
        self.performance_monitor().set_decoder(t().session.audio_only);
        Ok(())
    }
    pub(crate) fn port_mapping_transport(&self) -> Arc<crate::features::port_mapping::Transport> {
        self.peer.port_mapping()
    }
    pub(crate) async fn wait_port_mapping_ready(&self) -> Result<()> {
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
        .context(t().session.error_port_forwarding_not_ready)?;
        self.port_mapping_transport().wait_ready().await
    }
    pub fn stream_control_handle(&self) -> StreamControlHandle {
        self.peer.stream_control_handle()
    }

    pub fn performance_monitor(&self) -> crate::diagnostics::performance::PerformanceMonitor {
        self.peer.performance_monitor()
    }

    pub(crate) async fn prepare_video(&mut self) -> Result<VideoInput> {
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
        self.peer.set_stream_video_stream(codec, index);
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

    pub(crate) async fn start_video(
        &self,
        ssrc: u32,
        sink: VideoFrameSink,
        reporter: Option<&ConnectionProgressReporter>,
    ) -> Result<u64> {
        self.forwarder.add_video_sink(sink).await;
        let generation = self.forwarder.video_keyframe_generation();
        self.forwarder.start();
        if !self.profile.headless
            && let Err(error) = self.stream_control_handle().audio().start()
        {
            tracing::warn!(%error, "native audio did not start; video remains available");
        }
        report_progress(reporter, 12, t().session.progress_waiting_picture, "");
        self.peer.request_keyframe(ssrc).await?;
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
    pub(crate) async fn establish(
        room: RealtimeTicket,
        local: crate::transport::signal::identity::Local,
        profile: ConnectionMediaProfile,
        features: crate::account::feature_ability::FeaturePolicy,
        transport: crate::media::TransportChoice,
        preferences: Option<crate::features::stream_control::StreamControlPreferences>,
        audio_settings: crate::media::audio::AudioSettings,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        purpose: crate::session::negotiation::ControlPurpose,
        #[cfg(target_os = "linux")] expected_host: Option<(&str, &str)>,
    ) -> Result<Self> {
        tracing::info!(?profile, ?transport, via_presence = room.via_presence, "establishing controller connection");
        let signal = if room.via_presence {
            // The session rides on this process's presence connection (§11).
            let sid = room.session_id.as_deref().context(t().session.error_session_without_id)?;
            report_progress(reporter, 4, t().session.progress_connecting_server, "");
            crate::transport::signal::Session::carried(&local.identity.device_id, sid)
                .map(SignalSession::from)
                .context("signal over the presence connection")?
        } else {
            report_progress(reporter, 4, t().session.progress_connecting_server, "");
            SignalSession::connect_cancellable(room, SignalRole::Controller, cancel)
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
            #[cfg(target_os = "linux")]
            expected_host,
        )
        .await
    }

    /// Negotiate a session on an open signalling connection: the server's,
    /// or a host's direct endpoint (`docs/protocol/v2-design.md` §12).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn establish_on(
        mut signal: SignalSession,
        local: crate::transport::signal::identity::Local,
        profile: ConnectionMediaProfile,
        features: crate::account::feature_ability::FeaturePolicy,
        transport: crate::media::TransportChoice,
        preferences: Option<crate::features::stream_control::StreamControlPreferences>,
        audio_settings: crate::media::audio::AudioSettings,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        purpose: crate::session::negotiation::ControlPurpose,
        visit: &str,
        #[cfg(target_os = "linux")] expected_host: Option<(&str, &str)>,
    ) -> Result<Self> {
        report_progress(
            reporter,
            5,
            t().session.progress_requesting,
            format!("{} FPS · {}", profile.stream_fps, profile.codec.label()),
        );
        let handshake = async {
            tracing::debug!(?profile, "starting session handshake");
            let decoders = crate::media::decoder::detect_native_decoder_support(profile)?;
            tracing::info!(?decoders, "offering native decoders");
            let start = crate::session::negotiation::build_session_start(
                &local.identity.device_id,
                &decoders,
                profile,
                preferences,
                purpose,
                visit,
            )?;
            let control = signal.start_controller(local, start).await?;
            // Direct TLS and assistance grants have already authenticated a host.
            // The signed SDP must bind to that same identity, not just any valid key.
            #[cfg(target_os = "linux")]
            if let Some((device, key)) = expected_host {
                anyhow::ensure!(
                    control.binding.peer_device == device && control.binding.peer_key == key,
                    "{}",
                    t().session.error_entry_identity_changed
                );
            }
            Ok(control)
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
            if control.force_relay { t().session.progress_relay_only } else { "" },
        );
        let transport = control.transport(transport);
        report_progress(reporter, 6, t().session.progress_preparing, "");
        let peer = match channels::connect(
            control.ice_servers.clone(),
            transport,
            profile,
        )
        .await
        {
            Ok(peer) => Arc::new(peer),
            Err(error) => {
                let _ = signal.close().await;
                return Err(error).context("create native WebRTC peer");
            }
        };
        peer.stream_control_handle().set_feature_policy(features);
        peer.stream_control_handle().set_offer(&control.offer);
        peer.stream_control_handle()
            .set_viewing_enabled(matches!(
                purpose,
                crate::session::negotiation::ControlPurpose::Viewing
                    | crate::session::negotiation::ControlPurpose::Camera
            ));
        if let Some(preferences) = preferences
            && let Err(error) = peer
                .stream_control_handle()
                .restore_preferences(preferences)
        {
            let _ = peer.close().await;
            let _ = signal.close().await;
            return Err(error);
        }
        // Restore before media can arrive or the playback window is exposed.
        peer.stream_control_handle()
            .audio()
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
            NegotiationEvent::OfferSent => report_progress(reporter, 7, t().session.progress_waiting_response, ""),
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
            NegotiationEvent::Connected => report_progress(reporter, 8, t().session.progress_connected, ""),
        };
        if let Err(error) = cancellable(
            cancel,
            signal.negotiate(&control, &*peer, Some(&negotiation_progress)),
        )
        .await
        {
            let _ = peer.close().await;
            let _ = signal.close().await;
            return Err(error).context("negotiate native WebRTC session");
        }
        let route = peer
            .selected_route_details()
            .await
            .unwrap_or_default();
        report_progress(reporter, 8, t().session.progress_route_chosen, route);
        peer.stream_control_handle()
            .network_control()
            .connected(true);
        let (signal_shutdown, signal_shutdown_receiver) = oneshot::channel();
        let signal_peer = Arc::clone(&peer);
        let signal_task = tokio::spawn(signal.keep_alive(
            signal_shutdown_receiver,
            signal_peer,
            control,
        ));
        tracing::info!("controller WebRTC negotiation complete");
        let session = SESSIONS.start(peer, forwarder, signal_shutdown, signal_task);
        Self::from_shared(session, profile, purpose.needs_media())
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn start_linux_viewer(
        &mut self,
        ctx: egui::Context,
        viewport: egui::ViewportId,
    ) -> Result<crate::application::viewer::Playback> {
        use crate::application::viewer::{Playback, ScreenStreams};
        let control = self.stream_control_handle();
        if self.profile.audio_only {
            self.start_listening().await?;
            return Ok(Playback::audio(control));
        }
        control.set_viewing_enabled(true);
        let streams = ScreenStreams::new(&self.peer, self.profile);
        let screen = if self.profile.camera_only {
            self.first_camera().await?
        } else {
            streams.wait_primary().await?.id
        };
        streams.set_visible(vec![screen]);
        if self.profile.camera_only {
            control.open_camera(screen).await?;
        } else {
            control.set_screen_capture(screen, true).await?;
        }
        let picture = streams.open(ctx.clone(), viewport, screen).await?;
        self.forwarder.start_audio();
        if let Err(error) = control.audio().start() {
            tracing::warn!(%error, "could not start native audio playback");
        }
        Ok(Playback::video(streams, &ctx, viewport, screen, picture))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn switch_linux_audio(
        &mut self,
        audio_only: bool,
        ctx: egui::Context,
        viewport: egui::ViewportId,
    ) -> Result<crate::application::viewer::Playback> {
        let control = self.stream_control_handle();
        control.mouse().disable();
        if !audio_only {
            control.set_viewing_enabled(true);
            control.set_video_enabled(true).await?;
        }
        self.profile.audio_only = audio_only;
        self.start_linux_viewer(ctx, viewport).await
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_session_ended(
        &self,
    ) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        self.forwarder.session.end_waiter()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn retain_linux_account(&mut self, client: Arc<AuthenticatedClient>) {
        self.linux_account = Some(client);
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
            handle.audio().suspend();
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
        #[cfg(target_os = "linux")]
        if let Some(client) = self.linux_account.take() {
            client.close().await;
        }
        result
    }
}

mod connection;
#[cfg(windows)]
pub(crate) mod viewing;
