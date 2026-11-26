//! Resolve the local display and viewer settings for a server-assisted visit.
use super::{ConnectionProgressReporter, ConnectionSummary, ResolvedConnection};
use crate::account::assist::AssistRequest;
use crate::account::client::AuthenticatedClient;
use crate::media::{ConnectionMediaOptions, LocalDisplayInfo, detect_local_display};
use anyhow::Result;
use std::sync::Arc;

pub(super) use farwing_client_core::session::controller::assist::AssistConnection;
pub(crate) use farwing_client_core::session::controller::assist::target_label;

pub(super) async fn resolve(
    client: Arc<AuthenticatedClient>,
    alias: &str,
    options: ConnectionMediaOptions,
    request: AssistRequest,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<ResolvedConnection> {
    let (assist, controller_device_id) = AssistConnection::resolve(&*client, request, reporter).await?;
    let display = detect_local_display().unwrap_or_else(|error| {
        tracing::warn!(%error, "local display not detected; using 1080p60");
        LocalDisplayInfo::FALLBACK
    });
    #[cfg(target_os = "linux")]
    let display = LocalDisplayInfo::FALLBACK;
    let profile = options.resolve(display)?;
    Ok(ResolvedConnection {
        client,
        visit: uuid::Uuid::new_v4().simple().to_string(),
        target_device_id: String::new(),
        controller_device_id,
        profile,
        default_codec: profile.codec,
        transport: options.transport,
        summary: ConnectionSummary {
            alias: alias.into(),
        },
        assist: Some(assist),
        preferences: None,
        audio_preferences: None,
        target_platform: farwing_protocol::Platform::Unknown,
        #[cfg(windows)]
        refresh_after_upgrade: false,
        wallpaper_url: None,
    })
}
