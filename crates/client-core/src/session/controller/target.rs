//! Select only devices available to this account and request a session
//! with the purpose the viewer will negotiate.
use super::{
    cancellable,
    progress::{ConnectionProgress, ConnectionProgressReporter, report_progress},
};
use crate::account::api::{ApiFailure, ErrorCode, RealtimeTicket};
use crate::account::client::{AccountDevice, AccountSession};
use crate::i18n::t;
use crate::session::signal::{negotiation::ControlPurpose, presence_available};
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub fn resolve<'a>(
    devices: &'a crate::account::api::DeviceList,
    alias: &str,
    target_id: Option<&str>,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<&'a crate::account::api::DeviceInfo> {
    if let Some(id) = target_id {
        crate::account::api::validate_device_id(id)?;
    }
    if target_id.map_or(devices.current_device.alias == alias, |id| {
        devices.current_device.device_id == id
    }) {
        bail!("{}", t().session.error_connect_to_self);
    }

    let matches = devices
        .devices
        .iter()
        .chain(&devices.shared)
        .filter(|device| target_id.map_or(device.alias == alias, |id| device.device_id == id))
        .collect::<Vec<_>>();
    let device = match matches.as_slice() {
        [] => bail!("{}", (t().session.error_no_device_named)(alias)),
        [device] => *device,
        _ => bail!("{}", (t().session.error_several_devices_named)(alias)),
    };
    if let Some(reporter) = reporter {
        reporter(ConnectionProgress::target(
            &device.device_id,
            &device.wallpaper_url,
        ));
    }
    if !device.platform.is_desktop() {
        bail!("{}", t().session.error_management_only_device);
    }
    if !device.is_connected() {
        bail!("{}", (t().session.error_device_offline)(alias));
    }
    if !device.controlled_support || !device.controllable {
        bail!("{}", (t().session.error_device_not_controllable)(alias));
    }
    if device.is_shared() && !device.granted(farwing_protocol::caps::VIEW) {
        bail!(
            "{}",
            (t().session.error_device_not_shared_for_viewing)(alias)
        );
    }
    Ok(device)
}

pub async fn join<D: AccountDevice>(
    client: &AccountSession<D>,
    target: &str,
    purpose: ControlPurpose,
    visit: &str,
    retries: &mut u32,
    cancel: &CancellationToken,
    reporter: Option<&ConnectionProgressReporter>,
) -> Result<RealtimeTicket> {
    loop {
        let presence = presence_available(&client.device_id(), client.user_id());
        match cancellable(
            cancel,
            client.join_device(target, purpose.wire(), presence, visit),
        )
        .await
        {
            Ok(room) => return Ok(room),
            Err(error) => {
                // Only retry outcomes the server marks as transient.
                let retryable = error.downcast_ref::<ApiFailure>().is_some_and(|failure| {
                    failure.code.retryable() && failure.code != ErrorCode::Network
                        || matches!(failure.code, ErrorCode::Conflict)
                });
                if cancel.is_cancelled() || !retryable || *retries >= 5 {
                    return Err(error);
                }
                *retries += 1;
                report_progress(
                    reporter,
                    3,
                    t().session.progress_requesting_session_again,
                    (t().session.progress_session_retry)(&error.to_string(), *retries),
                );
                cancellable(cancel, async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    Ok(())
                })
                .await?;
            }
        }
    }
}

pub const UPDATE_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Device-list online state is a hint, not proof that a new media peer exists.
/// Prefer an observed unavailable -> ready transition. When a fast restart's
/// offline interval was missed, confirm readiness across two spaced snapshots.
#[derive(Default)]
pub struct UpdateReadiness {
    unavailable_seen: bool,
    ready_since: Option<Instant>,
}
impl UpdateReadiness {
    pub fn observe(&mut self, ready: bool, now: Instant) -> bool {
        if !ready {
            self.unavailable_seen = true;
            self.ready_since = None;
            return false;
        }
        if self.unavailable_seen {
            return true;
        }
        now.saturating_duration_since(*self.ready_since.get_or_insert(now)) >= UPDATE_PROBE_INTERVAL
    }
}

/// The device being updated, among the account's own devices and those
/// friends share with it (a friend's device updates too).
pub fn updated_target<'a>(
    list: &'a crate::account::api::DeviceList,
    id: &str,
) -> Result<&'a crate::account::api::DeviceInfo> {
    list.devices
        .iter()
        .chain(&list.shared)
        .find(|device| device.device_id == id)
        .context(t().session.error_updated_device_missing)
}

pub async fn wait_for_updated_target<D: AccountDevice>(
    client: &AccountSession<D>,
    target: &str,
    expected: farwing_protocol::Platform,
    reporter: Option<&ConnectionProgressReporter>,
    cancel: &CancellationToken,
) -> Result<()> {
    // Only a previously authenticated ReportError(-6) enables this wait.
    // It polls ownership/readiness and never reissues an installation.
    // Closing the retained viewer cancels the wait immediately.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let operation = async {
        let mut readiness = UpdateReadiness::default();
        loop {
            let devices = client.list_devices().await?;
            let device = updated_target(&devices, target)?;
            device.validated_device_id()?;
            anyhow::ensure!(
                device.platform == expected,
                "{}",
                t().session.error_updated_platform_changed
            );
            if readiness.observe(
                device.is_connected() && device.controlled_support && device.controllable,
                std::time::Instant::now(),
            ) {
                tracing::info!("updated target advertises readiness; attempting media connection");
                return Ok(());
            }
            report_progress(reporter, 1, t().session.progress_waiting_update, "");
            tokio::time::sleep(UPDATE_PROBE_INTERVAL).await;
        }
    };
    cancellable(cancel, async {
        tokio::time::timeout_at(deadline, operation)
            .await
            .context(t().session.error_update_wait_timeout)?
    })
    .await
}

#[cfg(test)]
mod updated_target_tests {
    #[test]
    fn a_friends_device_is_found_after_its_update() {
        let device = |id: &str| {
            format!(
                r#"{{"device_id":"{id}","status":"online","platform":"windows","capabilities":["host"],"policy":{{"control":true}},"version":"0.1.3"}}"#
            )
        };
        let list: crate::account::api::DeviceList = serde_json::from_str(&format!(
            r#"{{"current_device":{},"own":[{}],"shared":[{}]}}"#,
            device("aaaaaaaaaaaaaaaa"),
            device("bbbbbbbbbbbbbbbb"),
            device("cccccccccccccccc")
        ))
        .unwrap();
        assert!(super::updated_target(&list, "bbbbbbbbbbbbbbbb").is_ok());
        assert!(super::updated_target(&list, "cccccccccccccccc").is_ok());
        assert!(super::updated_target(&list, "dddddddddddddddd").is_err());
    }
}
