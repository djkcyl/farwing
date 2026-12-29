//! Server-assisted authorization and recovery for one controller visit.
use super::{
    cancellable,
    progress::{ConnectionProgressReporter, report_progress},
};
use crate::account::api::{ApiFailure, AssistJoined, ErrorCode};
use crate::account::assist::AssistRequest;
use crate::account::client::{AccountDevice, AccountSession};
use crate::i18n::t;
use crate::session::signal::identity::check_key;
use crate::transport::direct::client::{HostHistory, HostRecord};
use anyhow::{Context, Result, anyhow, bail};
use farwing_protocol::crypto;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct AssistConnection {
    request: AssistRequest,
    room: Option<AssistJoined>,
    /// The code was saved after the first successful connection.
    remembered: bool,
}

impl AssistConnection {
    /// A guest only gets its controller ID after the initial registration.
    pub async fn resolve<D: AccountDevice>(
        client: &AccountSession<D>,
        request: AssistRequest,
        reporter: Option<&ConnectionProgressReporter>,
    ) -> Result<(Self, String)> {
        request.validate()?;
        report_progress(reporter, 1, t().session.progress_reading_local, "");
        if client.is_guest() {
            client.ready().await?;
        } else {
            client.account_info().await?;
        }
        let controller_device_id = client.device_id();
        crate::account::api::validate_device_id(&controller_device_id)?;
        let connection = Self {
            request,
            room: None,
            remembered: false,
        };
        Ok((connection, controller_device_id))
    }

    pub async fn join<D: AccountDevice>(
        &mut self,
        client: &AccountSession<D>,
        controller_id: &str,
        visit: &str,
        reporter: Option<&ConnectionProgressReporter>,
        cancel: &CancellationToken,
        history: &impl HostHistory,
    ) -> Result<AssistJoined> {
        let resumed = if let Some(previous) = &self.room {
            report_progress(reporter, 3, t().session.progress_resuming, "");
            // Rebuilding keeps the verified target; only the single-use
            // realtime ticket of the same server session is renewed.
            let session_id = previous
                .ticket
                .session_id
                .clone()
                .context(t().session.error_cannot_resume)?;
            match cancellable(cancel, client.assist_refetch(&session_id)).await {
                Ok(ticket) => {
                    let resumed = AssistJoined {
                        ticket,
                        ..previous.clone()
                    };
                    validate_target(&self.request, &resumed, controller_id)?;
                    Some(resumed)
                }
                // The server session ended with the host (restart, sleep):
                // ask the same verified device again with this session's code.
                Err(error) if session_ended(&error) => {
                    tracing::info!(%error, "assistance session ended; authorizing again");
                    self.request.pending = None;
                    self.request
                        .expected_publisher_id
                        .get_or_insert_with(|| previous.host.device_id.clone());
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let mut reply = match resumed {
            Some(reply) => reply,
            None => {
                authorize(
                    client,
                    &self.request,
                    controller_id,
                    visit,
                    reporter,
                    cancel,
                    history,
                )
                .await?
            }
        };
        if reply.host.alias.trim().is_empty() {
            reply.host.alias = target_label(&self.request.target);
        }
        report_progress(
            reporter,
            3,
            t().session.progress_allowed,
            format!("{} · {}", reply.host.alias, reply.host.version),
        );
        self.room = Some(reply.clone());
        Ok(reply)
    }

    pub async fn remember_success<D: AccountDevice>(
        &mut self,
        client: &AccountSession<D>,
    ) -> Result<()> {
        // The code stays with the session: recovery may need to authorize again.
        if self.remembered || !self.request.has_code() {
            return Ok(());
        }
        let room = self
            .room
            .as_ref()
            .context(t().session.error_no_connected_session)?;
        client
            .remember_assist_code(
                self.request.target.clone(),
                room.host.device_id.clone(),
                self.request.connect_code.clone(),
            )
            .await?;
        self.remembered = true;
        Ok(())
    }
}

/// How a host reached through the server is called before its name is known.
pub fn target_label(target: &str) -> String {
    if crate::account::assist::is_short_number(target) {
        (t().session.target_short_number)(target)
    } else {
        (t().session.target_device)(&crate::account::api::device_id_text(target))
    }
}

/// The server no longer knows the assistance session.
fn session_ended(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ApiFailure>()
            .is_some_and(|failure| failure.code == ErrorCode::NotFound)
    })
}

fn validate_target(
    request: &AssistRequest,
    reply: &AssistJoined,
    controller_id: &str,
) -> Result<()> {
    reply.validate(controller_id)?;
    if !crate::account::assist::is_short_number(&request.target)
        && request.target != reply.host.device_id
    {
        bail!("{}", t().session.error_entry_identity_changed);
    }
    if request
        .expected_publisher_id
        .as_ref()
        .is_some_and(|id| id != &reply.host.device_id)
    {
        bail!("{}", t().session.error_entry_identity_changed);
    }
    Ok(())
}

async fn authorize<D: AccountDevice>(
    client: &AccountSession<D>,
    request: &AssistRequest,
    controller_id: &str,
    visit: &str,
    reporter: Option<&ConnectionProgressReporter>,
    cancel: &CancellationToken,
    history: &impl HostHistory,
) -> Result<AssistJoined> {
    let mut dispatched = false;
    let mut pending_request = String::new();
    let result = async {
        // The controller half of the PAKE: one instance per host code slot,
        // all derived from the typed code. The code itself never leaves.
        let (pending, states) = match &request.pending {
            Some(pending) => (pending.clone(), Vec::new()),
            None => {
                report_progress(reporter, 2, t().session.progress_requesting, "");
                let (states, messages): (Vec<_>, Vec<_>) = if request.has_code() {
                    (0..crypto::ASSIST_PAKE_SLOTS)
                        .map(|_| crypto::pake_start(&request.connect_code))
                        .unzip()
                } else {
                    Default::default()
                };
                dispatched = true;
                let pending =
                    cancellable(cancel, client.assist_join(&request.target, messages, false))
                        .await?;
                (pending, states)
            }
        };
        dispatched = true;
        pending_request = pending.request_id.clone();
        let key = if pending.trusted {
            // The host trusts this device: no code, no confirmation.
            None
        } else if pending.mode.needs_password() {
            if states.is_empty() {
                bail!(ApiFailure::new(
                    ErrorCode::AssistCodeRequired,
                    "access code required"
                ));
            }
            let key = states
                .into_iter()
                .zip(pending.pake.iter().zip(&pending.key_confirm))
                .filter_map(|(state, (message, confirm))| {
                    let key = state.finish(message).ok()?;
                    crypto::key_confirm_matches(&key, "host", &pending.request_id, confirm)
                        .then_some(key)
                })
                .next();
            let Some(key) = key else {
                // Wrong code: detected locally, nothing about it was sent.
                if !client.is_guest()
                    && let Err(error) = client
                        .reject_assist_code(&request.target, &request.connect_code)
                        .await
                {
                    tracing::warn!(%error, "could not clear rejected access code");
                }
                bail!(ApiFailure::new(
                    ErrorCode::AssistCodeInvalid,
                    "wrong access code"
                ));
            };
            Some(key)
        } else {
            None
        };
        let confirming = !pending.trusted && pending.mode.needs_confirmation();
        report_progress(
            reporter,
            3,
            if pending.trusted {
                t().session.progress_trusted
            } else if confirming {
                t().session.progress_waiting_confirmation
            } else {
                t().session.progress_code_accepted
            },
            "",
        );
        let confirm = key
            .map(|key| crypto::key_confirm(&key, "controller", &pending.request_id))
            .unwrap_or_default();
        let mut joined = cancellable(
            cancel,
            client.assist_accept(&pending.request_id, confirm, visit),
        )
        .await?;
        check_key(&joined.host.device_id, &joined.host.public_key)?;
        // Only the requested host may replace a pairing in the local history.
        validate_target(request, &joined, controller_id)?;
        joined.pake_key = key;
        // Listed under "最近与收藏", and reached without a code next time
        // when the host trusts this device.
        history.remember_host(HostRecord {
            device_id: &joined.host.device_id,
            public_key: &joined.host.public_key,
            name: &joined.host.alias,
            address: None,
            connect_id: crate::account::assist::is_short_number(&request.target)
                .then_some(request.target.as_str()),
            trusted: pending.trusted,
        });
        Ok(joined)
    }
    .await
    .map_err(|error| match crate::account::api::failure_code(&error) {
        // A specific reason (busy, locked, pairing declined…) says more.
        _ if error
            .downcast_ref::<ApiFailure>()
            .is_some_and(|failure| failure.reason.is_some()) =>
        {
            error
        }
        Some(ErrorCode::AssistCodeInvalid) => anyhow!("{}", t().session.error_code_invalid),
        Some(ErrorCode::AssistCodeRequired) => anyhow!("{}", t().session.error_code_required),
        Some(ErrorCode::AssistRejected) => anyhow!("{}", t().session.error_connection_declined),
        Some(ErrorCode::AssistUnavailable) => anyhow!("{}", t().session.error_assist_unavailable),
        Some(ErrorCode::Timeout) => anyhow!("{}", t().session.error_confirmation_timeout),
        _ => error,
    });
    if dispatched && !pending_request.is_empty() && (cancel.is_cancelled() || result.is_err()) {
        // Withdraw only the request started by this viewer. Never log out or
        // modify the target's allow-assistance settings.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            client.assist_cancel(&pending_request),
        )
        .await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistance_binds_device_ids_and_previously_resolved_short_numbers() -> Result<()> {
        use farwing_protocol::{
            Platform,
            api::{AssistHost, SessionTicket},
        };

        let public_key = crypto::DeviceKey::generate().public_key();
        let id = crypto::local_device_id(&public_key).unwrap();
        let reply = AssistJoined {
            host: AssistHost {
                device_id: id.clone(),
                public_key,
                platform: Platform::Windows,
                ..Default::default()
            },
            ticket: SessionTicket {
                session_id: "session".into(),
                ticket: format!("fwt_{}", "A".repeat(43)),
                endpoints: vec!["wss://example.test".into()],
                connect_timeout_ms: 1000,
                retry_delay_ms: 100,
                target: Default::default(),
            }
            .into(),
            pake_key: None,
        };
        let controller = "aaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbb";
        let direct = AssistRequest::new(&id, String::new())?;
        validate_target(&direct, &reply, controller)?;
        let different = AssistRequest::new(other, String::new())?;
        assert!(validate_target(&different, &reply, controller).is_err());

        let mut short = AssistRequest::new("123-456-789", String::new())?;
        validate_target(&short, &reply, controller)?;
        short.expected_publisher_id = Some(other.into());
        assert!(validate_target(&short, &reply, controller).is_err());
        Ok(())
    }

    #[test]
    fn only_a_missing_session_requests_fresh_authorization() {
        let failure = |code| anyhow::Error::new(ApiFailure::new(code, "")).context("renew ticket");
        assert!(session_ended(&failure(ErrorCode::NotFound)));
        for code in [ErrorCode::Network, ErrorCode::Timeout, ErrorCode::Forbidden] {
            assert!(!session_ended(&failure(code)));
        }
    }
}
