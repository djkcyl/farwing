//! Session startup and recovery shared by windowed and headless controllers.
pub mod assist;
pub mod progress;
pub mod shared;
pub mod target;
pub mod video;

use self::progress::{ConnectionProgress, ConnectionProgressReporter, RetryNow};
use crate::account::client::{AccountDevice, AccountSession};
use crate::i18n::t;
use crate::session::signal::SignalFailure;
use anyhow::{Result, anyhow};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub async fn cancellable<T>(
    cancel: &CancellationToken,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow!("connection cancelled")),
        result = future => result,
    }
}

pub fn retry_session_failure(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<SignalFailure>(), Some(failure) if !matches!(failure, SignalFailure::Kicked(_)))
}

/// How a lost or failed session is recovered (`docs/protocol/v2-design.md`
/// §11): rebuilt with backoff, or after waiting for the device to come back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Retry,
    WaitDevice,
    Fatal,
}

pub fn recovery(error: &anyhow::Error) -> Recovery {
    use crate::account::api::ApiFailure;
    use farwing_protocol::error::ErrorCode;
    for cause in error.chain() {
        if let Some(failure) = cause.downcast_ref::<SignalFailure>() {
            return match failure {
                // The host restarting or quitting comes back on its own.
                SignalFailure::Kicked(reason)
                    if reason == farwing_protocol::realtime::reason::HOST_CLOSED =>
                {
                    Recovery::WaitDevice
                }
                // The host lost this connection: build a new one.
                SignalFailure::Kicked(reason)
                    if reason == farwing_protocol::realtime::reason::CONNECTION_LOST =>
                {
                    Recovery::Retry
                }
                SignalFailure::Kicked(_) => Recovery::Fatal,
                SignalFailure::PublisherDisconnected => Recovery::WaitDevice,
                // Only the server's busy relay may free up.
                SignalFailure::NoRelay(reason)
                    if reason != farwing_protocol::realtime::relay_denied::BUSY =>
                {
                    Recovery::Fatal
                }
                _ => Recovery::Retry,
            };
        }
        if let Some(failure) = cause.downcast_ref::<ApiFailure>() {
            return match failure.code {
                ErrorCode::DeviceOffline => Recovery::WaitDevice,
                ErrorCode::Network | ErrorCode::Busy | ErrorCode::Internal => Recovery::Retry,
                _ => Recovery::Fatal,
            };
        }
    }
    Recovery::Fatal
}

/// Recovery of an assistance session. Its target is not in the device list
/// and its connect ID is unknown while the host restarts, so waiting for the
/// device becomes rebuilding with backoff (the saved code is reused).
fn assist_recovery(error: &anyhow::Error) -> Recovery {
    use crate::account::api::ApiFailure;
    use farwing_protocol::error::ErrorCode;
    match recovery(error) {
        Recovery::WaitDevice => Recovery::Retry,
        Recovery::Fatal
            if error.chain().any(|cause| {
                cause.downcast_ref::<ApiFailure>().is_some_and(|failure| {
                    matches!(failure.code, ErrorCode::NotFound | ErrorCode::DeviceOffline)
                })
            }) =>
        {
            Recovery::Retry
        }
        other => other,
    }
}

/// How a lost session of this kind recovers.
pub fn recovery_for(error: &anyhow::Error, assist: bool) -> Recovery {
    if assist {
        assist_recovery(error)
    } else {
        recovery(error)
    }
}

/// The viewer keeps recovering a lost session this long.
pub const RECOVERY_LIMIT: Duration = Duration::from_secs(300);

/// Delay before rebuild attempt `attempt` (1-based): 1, 2, 4, 8, then 15 s.
pub fn recovery_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1).min(4)).min(Duration::from_secs(15))
}

pub fn room_released(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<SignalFailure>(),
        Some(SignalFailure::Kicked(_))
    )
}

/// The same controller device took this session over in another window.
pub fn room_replaced(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<SignalFailure>(),
        Some(SignalFailure::Kicked(reason)) if reason == farwing_protocol::realtime::reason::REPLACED
    )
}

pub async fn await_media_startup<T>(
    ended: impl std::future::Future<Output = Result<()>>,
    startup: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        result = ended => Err(result.err().unwrap_or_else(|| anyhow!("{}", t().session.error_connection_ended))),
        result = startup => result,
    }
}

/// Before rebuilding a lost session: back off, or wait until the device is
/// online again. A device push (presence) triggers the check at once; a slow
/// poll covers a process without a presence connection.
pub async fn wait_before_rebuild<D: AccountDevice>(
    client: &AccountSession<D>,
    target_device: &str,
    assist: bool,
    error: &anyhow::Error,
    attempt: u32,
    since: std::time::Instant,
    reporter: &ConnectionProgressReporter,
    cancel: &CancellationToken,
) -> Result<()> {
    let deadline = since + RECOVERY_LIMIT;
    let remaining = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
    };
    let retry = RetryNow::default();
    let skipped = || async {
        retry.requested().await;
        tracing::info!("reconnecting now at the user's request");
        Ok::<(), anyhow::Error>(())
    };
    if recovery_for(error, assist) == Recovery::WaitDevice {
        tracing::info!(attempt, %error, "waiting for the device to come back online");
        let mut pushes = crate::session::presence::device_pushes();
        loop {
            reporter(
                ConnectionProgress::working(
                    1,
                    t().session.progress_waiting_device,
                    (t().session.progress_device_offline_wait)(remaining()),
                )
                .with_retry(&retry),
            );
            let online = cancellable(cancel, async {
                Ok(client
                    .list_devices()
                    .await
                    .ok()
                    .and_then(|list| {
                        list.devices
                            .into_iter()
                            .chain(list.shared)
                            .find(|device| device.device_id == target_device)
                    })
                    .is_some_and(|device| device.is_connected()))
            })
            .await?;
            if online {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "{}",
                (t().session.error_device_not_back)(RECOVERY_LIMIT.as_secs() / 60)
            );
            let waited = cancellable(cancel, async {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => Ok(false),
                    Ok(()) = pushes.changed() => {
                        tracing::debug!("device push; checking whether the device is back");
                        Ok(false)
                    }
                    result = skipped() => result.map(|()| true),
                }
            })
            .await?;
            if waited {
                return Ok(());
            }
        }
    }
    let delay = recovery_backoff(attempt);
    tracing::info!(attempt, delay_ms = delay.as_millis(), %error, "rebuilding the session after a delay");
    reporter(
        ConnectionProgress::working(
            4,
            t().session.progress_reconnecting,
            (t().session.progress_retry_in)(&format!("{error:#}"), delay.as_secs(), attempt),
        )
        .with_retry(&retry),
    );
    cancellable(cancel, async {
        tokio::select! {
            _ = tokio::time::sleep(delay) => Ok(()),
            result = skipped() => result,
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_fifteen_seconds() {
        let delays: Vec<_> = (1..=7).map(|n| recovery_backoff(n).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 15, 15, 15]);
    }

    #[test]
    fn failures_map_to_recovery() {
        use crate::account::api::ApiFailure;
        use farwing_protocol::error::ErrorCode;
        let offline = anyhow::Error::new(ApiFailure::new(ErrorCode::DeviceOffline, ""))
            .context("create session");
        assert_eq!(recovery(&offline), Recovery::WaitDevice);
        let network = anyhow::Error::new(ApiFailure::new(ErrorCode::Network, ""));
        assert_eq!(recovery(&network), Recovery::Retry);
        let kicked = anyhow::Error::new(SignalFailure::Kicked(String::new()));
        assert_eq!(recovery(&kicked), Recovery::Fatal);
        let gone = anyhow::Error::new(SignalFailure::PublisherDisconnected);
        assert_eq!(recovery(&gone), Recovery::WaitDevice);
        assert_eq!(recovery(&anyhow::anyhow!("other")), Recovery::Fatal);
    }

    #[test]
    fn assistance_rebuilds_while_the_host_restarts() {
        use crate::account::api::ApiFailure;
        use farwing_protocol::error::ErrorCode;
        let unknown = anyhow::Error::new(ApiFailure::new(ErrorCode::NotFound, ""));
        assert_eq!(recovery_for(&unknown, false), Recovery::Fatal);
        assert_eq!(recovery_for(&unknown, true), Recovery::Retry);
        let gone = anyhow::Error::new(SignalFailure::PublisherDisconnected);
        assert_eq!(recovery_for(&gone, true), Recovery::Retry);
        let kicked = anyhow::Error::new(SignalFailure::Kicked(String::new()));
        assert_eq!(recovery_for(&kicked, true), Recovery::Fatal);
        let denied = anyhow::Error::new(ApiFailure::new(ErrorCode::Forbidden, ""));
        assert_eq!(recovery_for(&denied, true), Recovery::Fatal);
    }
}
