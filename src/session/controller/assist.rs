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
    let profile = options.resolve(display)?;
    Ok(ResolvedConnection {
        client,
        visit: super::record::new_visit(),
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

#[cfg(target_os = "linux")]
impl super::ControllerConnection {
    pub(crate) async fn connect_assistance(
        client: Arc<AuthenticatedClient>,
        mut request: AssistRequest,
        options: ConnectionMediaOptions,
        visit: &str,
        record: &super::VisitRecord,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(Self, String)> {
        use super::cancellable;
        if !client.is_guest() {
            (request.connect_code, request.expected_publisher_id) = cancellable(
                cancel,
                client.resolve_assist_code(
                    request.target.clone(),
                    std::mem::take(&mut request.connect_code),
                    request.expected_publisher_id.take(),
                ),
            )
            .await?;
        }
        let label = target_label(&request.target);
        let mut resolved = cancellable(
            cancel,
            resolve(Arc::clone(&client), &label, options, request, reporter),
        )
        .await?;
        visit.clone_into(&mut resolved.visit);
        let mut retries = 0;
        let connection = resolved.connect(reporter, cancel, &mut retries).await?;
        if !client.is_guest() && !cancel.is_cancelled()
            && let Some(assist) = &mut resolved.assist
            && let Err(error) = assist.remember_success(&*client).await
        {
            tracing::warn!(%error, "connected assistance code was not saved");
        }
        record.bind(
            Some(client),
            visit,
            &resolved.target_device_id,
            &resolved.controller_device_id,
            None,
        );
        Ok((connection, resolved.summary.alias))
    }
}
