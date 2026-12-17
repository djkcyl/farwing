//! Target resolution, restored preferences and connection setup.
use super::{
    ConnectionProgressReporter, ConnectionSummary, ControllerConnection, assist,
    await_media_startup, cancellable, report_progress, shared, SESSIONS,
};
use farwing_client_core::session::controller::target;
#[cfg(windows)]
use farwing_client_core::session::controller::target::updated_target;
use crate::session::negotiation::ControlPurpose;
use crate::account::client::AuthenticatedClient;
use crate::i18n::t;
use crate::media::{
    ConnectionMediaOptions, ConnectionMediaProfile, LocalDisplayInfo, detect_local_display,
};
use anyhow::{Result, bail};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) struct ResolvedConnection {
    pub(super) client: Arc<AuthenticatedClient>,
    /// This connection's record (`docs/connection-records.md`): its
    /// sessions, reconnections included, make one.
    pub(super) visit: String,
    pub(super) target_device_id: String,
    pub(super) controller_device_id: String,
    pub(super) profile: ConnectionMediaProfile,
    pub(super) default_codec: crate::media::CodecPreference,
    pub(super) transport: crate::media::TransportChoice,
    pub(super) summary: ConnectionSummary,
    pub(super) assist: Option<assist::AssistConnection>,
    pub(super) preferences: Option<crate::features::stream_control::StreamControlPreferences>,
    pub(super) audio_preferences: Option<crate::media::audio::AudioSettings>,
    pub(super) target_platform: farwing_protocol::Platform,
    #[cfg(windows)]
    pub(super) refresh_after_upgrade: bool,
    pub(super) wallpaper_url: Option<String>,
}

impl ResolvedConnection {
    pub(super) fn target_image(&self) -> Option<(&str, &str)> {
        self.wallpaper_url.as_deref().map(|url| (self.target_device_id.as_str(), url))
    }

    pub(super) async fn connect(
        &mut self,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        retries: &mut u32,
    ) -> Result<ControllerConnection> {
        let key = shared::key(&self.controller_device_id, &self.target_device_id);
        let _gate = SESSIONS.acquire_connection(&key, cancel).await?;
        #[cfg(windows)]
        if self.refresh_after_upgrade && self.assist.is_none() {
            target::wait_for_updated_target(
                &*self.client, &self.target_device_id, farwing_protocol::Platform::Windows,
                reporter, cancel,
            ).await?;
        }
        if self.assist.is_none()
            && let Some(session) = SESSIONS.get(&key)
        {
            let mut connection = ControllerConnection::from_shared(session, self.profile, true)?;
            let session = Arc::clone(&connection.forwarder.session);
            let setup = async {
                let handle = connection.stream_control_handle();
                // A file/port session can be created before any viewer. Its
                // input platform is still unset until viewing takes ownership.
                handle.mouse().set_keyboard_platform(self.target_platform);
                let store = self.client.viewing_settings_store(&self.target_device_id)?;
                if let Some(saved) = store.load().await? {
                    let preferences =
                        crate::features::stream_control::saved_preferences(saved);
                    if !handle.snapshot().ready {
                        let _ = handle.restore_preferences(preferences);
                    }
                }
                let mut audio =
                    store
                        .load_audio()
                        .await?
                        .unwrap_or(crate::media::audio::AudioSettings {
                            volume: 100,
                            muted: false,
                        });
                audio.muted |= self.profile.muted;
                handle.audio().set_settings(audio);
                handle.set_feature_policy(
                    self.client
                        .feature_catalog()
                        .policy(&self.target_device_id),
                );
                #[cfg(windows)]
                if self.target_platform == farwing_protocol::Platform::Windows {
                    handle.set_remote_upgrade(crate::features::remote_upgrade::RemoteUpgrade::new(cancel));
                }
                store.restore_device(&handle).await;
                connection.preference_writer = Some(store.clone().bind(handle.clone()));
                #[cfg(target_os = "linux")]
                handle.mouse().set_host_input_allowed(self.target_device_id != self.controller_device_id);
                connection.local_preference_writer = Some(store.bind_local_preferences(handle));
                #[cfg(windows)]
                if !self.profile.camera_only {
                    connection.activate_viewing().await?;
                }
                Ok(())
            };
            if let Err(error) =
                cancellable(cancel, await_media_startup(session.ended(), setup)).await
            {
                drop(session);
                return Err(connection.close_after_startup_error(error).await);
            }
            return Ok(connection);
        }
        if self.target_device_id == self.controller_device_id {
            bail!("{}", t().session.error_connect_to_self);
        }
        // Diagnostics: `FARWING_SIGNAL_PRESENCE=wait` lets a standalone
        // viewer's own presence connection come up first, so that the session
        // rides on it (§11).
        if std::env::var("FARWING_SIGNAL_PRESENCE").is_ok_and(|v| v.eq_ignore_ascii_case("wait")) {
            let ready = crate::transport::signal::wait_presence(
                &self.controller_device_id,
                self.client.user_id(),
                Duration::from_secs(10),
            )
            .await;
            tracing::info!(ready, "waited for the presence connection");
        }
        tracing::info!("creating server session");
        report_progress(reporter, 3, t().session.progress_creating_session, "");
        let mut pake_key = None;
        #[cfg(target_os = "linux")]
        let mut expected_host = None;
        let room = if let Some(assist) = &mut self.assist {
            let reply = assist
                .join(
                    &*self.client,
                    &self.controller_device_id,
                    &self.visit,
                    reporter,
                    cancel,
                    &crate::transport::direct::client::ProfileHistory,
                )
                .await?;
            pake_key = reply.pake_key;
            self.target_device_id = reply.host.device_id.clone();
            self.target_platform = reply.host.platform;
            if !reply.host.alias.is_empty() {
                self.summary.alias = reply.host.alias.clone();
            }
            #[cfg(target_os = "linux")]
            {
                expected_host = Some((reply.host.device_id, reply.host.public_key));
            }
            reply.ticket
        } else {
            target::join(
                &*self.client, &self.target_device_id, ControlPurpose::media(self.profile),
                &self.visit, retries, cancel, reporter,
            ).await?
        };
        #[cfg(windows)]
        if self.refresh_after_upgrade {
            // Rejoining the room establishes that the target is back online.
            // Refresh its real version before rebuilding feature policy.
            let devices = cancellable(cancel, self.client.list_devices()).await?;
            let device = updated_target(&devices, &self.target_device_id)?;
            anyhow::ensure!(device.platform == farwing_protocol::Platform::Windows, "{}", t().session.error_updated_platform_changed);
            self.refresh_after_upgrade = false;
        }
        let mut persistence_error = None;
        let store = match self.client.viewing_settings_store(&self.target_device_id) {
            Ok(store) => Some(store),
            Err(error) => {
                persistence_error = Some(error.to_string());
                None
            }
        };
        self.profile.codec = self.default_codec;
        // This device's saved choices (weak-network strategy, cinema, input)
        // go with the session request: the host starts with them.
        let mut saved_device = None;
        if let Some(store) = &store {
            match cancellable(cancel, store.load_device()).await {
                Ok(saved) => {
                    if !self.default_codec.restricted()
                        && let Some(codec) = saved.codec
                    {
                        self.profile.codec = codec;
                    }
                    saved_device = Some(saved);
                }
                Err(error) if cancel.is_cancelled() => return Err(error),
                Err(error) => persistence_error = Some(error.to_string()),
            }
        }
        if self.preferences.is_none()
            && let Some(store) = &store
        {
            match cancellable(cancel, store.load()).await {
                Ok(Some(settings)) => {
                    self.preferences = Some(
                        crate::features::stream_control::saved_preferences(settings),
                    )
                }
                Ok(None) => {}
                Err(error) if cancel.is_cancelled() => return Err(error),
                Err(error) => persistence_error = Some(error.to_string()),
            }
        }
        if let Some(device) = saved_device {
            let profile = self.profile;
            let preferences = self.preferences.get_or_insert_with(|| {
                crate::features::stream_control::saved_preferences(crate::features::stream_control::default_settings(profile))
            });
            preferences.device.get_or_insert(device);
        }
        let mut audio_persistence_error = None;
        if self.audio_preferences.is_none() {
            let mut audio = crate::media::audio::AudioSettings {
                volume: 100,
                muted: false,
            };
            if let Some(store) = &store {
                match cancellable(cancel, store.load_audio()).await {
                    Ok(Some(saved)) => {
                        tracing::debug!(?saved, "loaded audio settings for this device");
                        audio = saved;
                    }
                    Ok(None) => {}
                    Err(error) if cancel.is_cancelled() => return Err(error),
                    Err(error) => audio_persistence_error = Some(error.to_string()),
                }
            }
            // Startup --mute is temporary; only subsequent user edits persist.
            audio.muted |= self.profile.muted;
            self.audio_preferences = Some(audio);
        }
        if let Some(preferences) = self.preferences {
            self.profile.stream_fps = preferences
                .settings
                .frame_rate
                .value(self.profile.local_display);
            self.profile.decoder_fps_cap = self
                .profile
                .local_display
                .refresh_hz
                .max(self.profile.stream_fps);
        }

        let local = crate::transport::signal::identity::Local {
            identity: self.client.client_identity()?,
            pake: pake_key,
        };
        anyhow::ensure!(
            local.identity.device_id == self.controller_device_id,
            "{}",
            t().session.error_local_identity_changed
        );
        let session_id = room.session_id.clone();
        let mut connection = ControllerConnection::establish(
            room,
            local,
            self.profile,
            self.client
                .feature_catalog()
                .policy(&self.target_device_id),
            self.transport,
            self.preferences,
            self.audio_preferences.expect("resolved audio settings"),
            reporter,
            cancel,
            ControlPurpose::media(self.profile),
            #[cfg(target_os = "linux")]
            expected_host.as_ref().map(|(id, key)| (id.as_str(), key.as_str())),
        )
        .await?;
        connection.follow_forwarding(&self.client, session_id).await;
        let handle = connection.stream_control_handle();
        if self.assist.is_none() {
            SESSIONS.register(key, &connection.forwarder.session, self.client.ended());
        }
        #[cfg(windows)]
        if self.assist.is_none() && self.target_platform == farwing_protocol::Platform::Windows {
            handle.set_remote_upgrade(crate::features::remote_upgrade::RemoteUpgrade::new(cancel));
        }
        handle.mouse().set_keyboard_platform(self.target_platform);
        #[cfg(target_os = "linux")]
        handle.mouse().set_host_input_allowed(self.target_device_id != self.controller_device_id);
        handle.set_persistence_error(persistence_error);
        handle.set_audio_persistence_error(audio_persistence_error);
        connection.preference_writer = store.clone().map(|store| store.bind(handle.clone()));
        if let Some(store) = &store {
            store.restore_device(&handle).await;
            match store.load_microphone().await {
                Ok(quality) => {
                    handle.microphone().set_quality(quality)?;
                }
                Err(error) => handle.set_audio_persistence_error(Some(error.to_string())),
            }
        }
        connection.local_preference_writer =
            store.map(|store| store.bind_local_preferences(handle));
        Ok(connection)
    }
}

#[cfg(windows)]
pub async fn connect_saved_alias(
    alias: &str,
    options: ConnectionMediaOptions,
) -> Result<(ControllerConnection, ConnectionSummary)> {
    connect_saved_alias_with_progress(alias, options, None).await
}

#[cfg(windows)]
pub async fn connect_saved_alias_with_progress(
    alias: &str,
    options: ConnectionMediaOptions,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<(ControllerConnection, ConnectionSummary)> {
    let mut resolved = resolve_saved_connection(alias, options, reporter).await?;
    let mut retries = 0;
    let connection = resolved
        .connect(reporter, &CancellationToken::new(), &mut retries)
        .await;
    resolved.client.close().await;
    Ok((connection?, resolved.summary))
}

#[cfg(windows)]
pub(super) async fn resolve_saved_connection(
    alias: &str,
    options: ConnectionMediaOptions,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<ResolvedConnection> {
    let client = Arc::new(AuthenticatedClient::from_saved_session()?);
    let result =
        resolve_connection_with_client(Arc::clone(&client), alias, options, reporter, None).await;
    if result.is_err() {
        client.close().await;
    }
    result
}

#[cfg(windows)]
pub(super) async fn resolve_connection_with_client(
    client: Arc<AuthenticatedClient>,
    alias: &str,
    options: ConnectionMediaOptions,
    reporter: Option<&ConnectionProgressReporter>,
    target_id: Option<&str>,
) -> Result<ResolvedConnection> {
    report_progress(reporter, 1, t().session.progress_reading_local, "");
    report_progress(reporter, 2, t().session.progress_checking_device, "");
    let devices = client.list_devices().await?;
    let device = target::resolve(&devices, alias, target_id, reporter)?;
    let _gate = SESSIONS.connection_gate(&shared::key(&client.device_id(), &device.device_id))
        .lock_owned()
        .await;

    let display = detect_local_display().unwrap_or_else(|error| {
        tracing::warn!(error = %format!("{error:#}"), "local display not detected; using 1080p60");
        LocalDisplayInfo::FALLBACK
    });
    let profile = options.resolve(display)?;
    report_progress(
        reporter,
        2,
        t().session.progress_device_available,
        (t().session.progress_local_display)(
            display.width,
            display.height,
            display.refresh_hz,
            profile.stream_fps,
            profile.codec.label(),
        ),
    );
    let target_device_id = device.validated_device_id()?.to_owned();
    let controller_device_id = devices.current_device.validated_device_id()?.to_owned();
    let summary = ConnectionSummary {
        alias: device.alias.clone(),
    };
    Ok(ResolvedConnection {
        client,
        visit: super::record::new_visit(),
        target_device_id,
        controller_device_id,
        profile,
        default_codec: profile.codec,
        transport: options.transport,
        summary,
        assist: None,
        preferences: None,
        audio_preferences: None,
        target_platform: device.platform,
        refresh_after_upgrade: false,
        wallpaper_url: Some(device.wallpaper_url.clone()),
    })
}

#[cfg(target_os = "linux")]
impl ControllerConnection {
    /// The Linux device center already has the selected device and refreshes it on recovery.
    pub(crate) async fn connect_account_device(
        client: Arc<AuthenticatedClient>,
        device: crate::account::api::DeviceInfo,
        options: ConnectionMediaOptions,
        visit: &str,
        record: &super::VisitRecord,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        report_progress(reporter, 1, t().session.progress_reading_local, "");
        cancellable(cancel, client.ready()).await?;
        let controller_device_id = client.device_id();
        crate::account::api::validate_device_id(&controller_device_id)?;
        let target_device_id = device.validated_device_id()?.to_owned();
        if target_device_id == controller_device_id {
            bail!("{}", t().session.error_connect_to_self);
        }
        if !device.is_connected() {
            return Err(crate::account::api::ApiFailure::new(
                farwing_protocol::error::ErrorCode::DeviceOffline,
                (t().session.error_device_offline)(&device.alias),
            ).into());
        }
        if !device.platform.is_desktop() {
            bail!("{}", t().session.error_management_only_device);
        }
        if !device.controlled_support || !device.controllable {
            bail!("{}", (t().session.error_device_not_controllable)(&device.alias));
        }
        let profile = options.resolve(detect_local_display().unwrap_or(LocalDisplayInfo::FALLBACK))?;
        if device.is_shared() && !device.granted(ControlPurpose::media(profile).wire().required_cap()) {
            bail!("{}", (t().session.error_device_not_shared_for_viewing)(&device.alias));
        }
        let mut resolved = ResolvedConnection {
            client,
            visit: visit.to_owned(),
            target_device_id,
            controller_device_id,
            profile,
            default_codec: profile.codec,
            transport: options.transport,
            summary: ConnectionSummary { alias: device.alias },
            assist: None,
            preferences: None,
            audio_preferences: None,
            target_platform: device.platform,
            wallpaper_url: Some(device.wallpaper_url),
        };
        let mut retries = 0;
        let connection = resolved.connect(reporter, cancel, &mut retries).await?;
        record.bind(
            Some(resolved.client),
            visit,
            &resolved.target_device_id,
            &resolved.controller_device_id,
            None,
        );
        Ok(connection)
    }
}
