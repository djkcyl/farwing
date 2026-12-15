//! Foreground observation and background account selection for a shared presence.
use super::{Owner, PresenceEvent, PresenceState, note_device_push};
use crate::account::auth::{CredentialStores, SessionStore};
use crate::account::device_change::relay::{Batch, Cursor};
use crate::features::host;
use crate::platform::presence;
#[cfg(feature = "desktop")]
use crate::session::{device_session::DeviceRuntime, host_client::HostClient};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    #[serde(default)]
    pub device_changes: Option<Batch>,
    pub assistance: host::assist::Snapshot,
    pub publication: crate::account::reporting::Snapshot,
    pub account: String,
    pub online: PresenceState,
    pub settings: host::HostSettings,
    pub status: host::Status,
    pub capabilities: Option<host::desktop::Capabilities>,
    /// What the hosting process uses for direct connections.
    #[serde(default)]
    pub direct: crate::transport::direct::managed::HostDirect,
    /// When this process next tries the server again (Unix milliseconds),
    /// if it is waiting.
    #[serde(default)]
    pub retry_at_ms: Option<i64>,
    /// Identifies this state: equal revisions, equal snapshots.
    #[serde(default)]
    pub revision: u64,
    /// Notification pushes this process received (`account::notices`).
    #[serde(default)]
    pub notices: u64,
}

pub(super) async fn observe(
    owner: &Owner,
    events: Sender<PresenceEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    // Re-read credentials on every check so account and storage handoffs take effect.
    let sessions = CredentialStores::for_profile().sessions()?;
    let mut device_cursor = None;
    // The service's notification pushes, as last seen.
    let mut notices = None::<u64>;
    // Keep the pending watch across account checks and user actions.
    let mut revision = None::<u64>;
    let generation = match owner {
        Owner::Account(account) => account.account_generation(),
        Owner::Host(client) => client.generation(),
    };
    let host = owner.host().map(|client| &client.host);
    let actions = host.map(|host| host.remote_actions());
    let mut check = tokio::time::interval(Duration::from_secs(1));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = None;
    // After a failed watch, the next one waits a moment.
    let mut next_watch = Instant::now();
    while !cancel.is_cancelled() {
        let maintaining = presence::maintaining();
        if watch.is_none() && !maintaining && Instant::now() >= next_watch {
            watch = Some(Box::pin(presence::snapshot(
                host.is_some_and(|host| host.assistance.ui_present()),
                device_cursor.clone(),
                crate::i18n::language().tag().to_owned(),
                revision,
            )));
        }
        let reply = tokio::select! {
            _ = cancel.cancelled() => break,
            _ = async { actions.as_ref().expect("guarded").notified().await }, if actions.is_some() => None,
            _ = check.tick() => None,
            reply = async { watch.as_mut().expect("guarded").await }, if watch.is_some() => {
                watch = None;
                Some(reply)
            }
        };
        if maintaining {
            continue;
        }
        let saved = sessions.load()?.map(|s| s.generation()).unwrap_or_default();
        match owner {
            Owner::Account(account) if saved != generation => {
                account.retire();
                break;
            }
            Owner::Host(client) if !client.matches_saved(&saved) => {
                client.retire();
                break;
            }
            _ => {}
        }
        // Several participants may be disconnected at once.
        while let Some(action) = host.and_then(|host| host.take_remote_action()) {
            if let Err(e) = presence::send_action(generation.clone(), action).await {
                let _ = events.send(PresenceEvent::Warning((crate::i18n::t()
                    .session
                    .warning_background_failed)(
                    &format!("{e:#}")
                )));
            }
        }
        let Some(reply) = reply else {
            continue;
        };
        match reply {
            Ok(Some(snapshot)) if snapshot.account == generation => {
                revision = Some(snapshot.revision);
                crate::session::reconnect::set_remote(snapshot.retry_at_ms.map(|at| {
                    let left = (at - chrono::Utc::now().timestamp_millis()).max(0) as u64;
                    Instant::now() + Duration::from_millis(left)
                }));
                crate::account::reporting::replace(snapshot.publication);
                if notices.is_some_and(|seen| seen != snapshot.notices) {
                    crate::account::notices::pushed();
                }
                notices = Some(snapshot.notices);
                crate::transport::direct::managed::sync_local_settings(&snapshot.direct.settings);
                crate::transport::direct::managed::remember(snapshot.direct);
                let _ = events.send(PresenceEvent::State(snapshot.online));
                if let Some(batch) = snapshot.device_changes {
                    device_cursor = Some(publish_changes(batch, &events));
                }
                if let Some(host) = host {
                    host.apply_remote(
                        snapshot.capabilities,
                        snapshot.status,
                        snapshot.settings,
                        snapshot.assistance,
                    )
                    .await;
                }
            }
            Ok(Some(_)) => {
                revision = None;
                next_watch = Instant::now() + Duration::from_millis(500);
                crate::session::reconnect::set_remote(None);
                device_cursor = None;
                let _ = events.send(PresenceEvent::State(PresenceState::Connecting));
            }
            Ok(None) => (),
            Err(e) => {
                revision = None;
                next_watch = Instant::now() + Duration::from_millis(500);
                // Installation intentionally replaces the endpoint; uninstall
                // hands ownership back to portable presence. Do not publish a
                // stale RPC failure after that handoff.
                if presence::maintaining() || !presence::managed() {
                    continue;
                }
                if let Some(host) = host {
                    host.remote_failed(format!("{e:#}"));
                }
                let _ = events.send(PresenceEvent::State(PresenceState::Offline));
            }
        }
    }
    Ok(())
}

fn publish_changes(batch: Batch, events: &Sender<PresenceEvent>) -> Cursor {
    if batch.resync || !batch.changes.is_empty() {
        note_device_push();
    }
    if batch.resync {
        let _ = events.send(PresenceEvent::DevicesResync);
    }
    for change in batch.changes {
        let _ = events.send(PresenceEvent::DeviceChanged(change));
    }
    batch.cursor
}

#[cfg(feature = "desktop")]
/// The device centre's view of this host now; `revision` hashes the rest.
pub(crate) fn snapshot(
    current: &HostClient,
    device_changes: &crate::account::device_change::relay::Relay,
    online: &PresenceState,
    device_cursor: Option<&Cursor>,
) -> Snapshot {
    let mut snapshot = Snapshot {
        device_changes: Some(device_changes.read(device_cursor)),
        assistance: current.host.assistance.snapshot(),
        publication: crate::account::reporting::snapshot(),
        account: current.generation(),
        online: online.clone(),
        settings: current.host.host_settings(),
        status: current.host.status(),
        capabilities: current.host.capabilities().map(|v| (*v).clone()),
        direct: crate::transport::direct::managed::HostDirect::current(),
        retry_at_ms: crate::session::reconnect::next().map(|at| {
            chrono::Utc::now().timestamp_millis()
                + at.saturating_duration_since(std::time::Instant::now())
                    .as_millis() as i64
        }),
        notices: crate::account::notices::pushes(),
        revision: 0,
    };
    // The retry time moves by a millisecond or two between two looks.
    let retry = snapshot.retry_at_ms.take();
    snapshot.revision = serde_json::to_vec(&snapshot).map_or(0, |bytes| {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        retry.map(|at| at / 1000).hash(&mut hasher);
        hasher.finish()
    });
    snapshot.retry_at_ms = retry;
    snapshot
}

#[cfg(feature = "desktop")]
pub(crate) enum Identity {
    Account(String),
    Guest(String),
    Local(String),
}

#[cfg(feature = "desktop")]
impl Identity {
    pub(crate) fn load(
        store: &impl SessionStore,
        device: &DeviceRuntime,
        serverless_checked: &mut Option<(Instant, bool)>,
    ) -> Result<Self> {
        if let Some(saved) = store.load()? {
            return Ok(Self::Account(saved.generation()));
        }
        let id = device.handle().identity().client_identity()?.client_id;
        let generation = format!("guest:{id}");
        // Keep the last known setting if it cannot be read during a transition.
        let local = match *serverless_checked {
            Some((at, known)) if at.elapsed() < Duration::from_secs(3) => known,
            previous => {
                let known = HostClient::serverless_setting()
                    .or(previous.map(|(_, known)| known))
                    .unwrap_or(false);
                *serverless_checked = Some((Instant::now(), known));
                known
            }
        };
        Ok(if local {
            Self::Local(generation)
        } else {
            Self::Guest(generation)
        })
    }

    pub(crate) fn generation(&self) -> &str {
        match self {
            Self::Account(id) | Self::Guest(id) | Self::Local(id) => id,
        }
    }

    pub(crate) fn matches(&self, client: &HostClient) -> bool {
        client.is_active()
            && match self {
                Self::Account(generation) => !client.is_local() && client.matches_saved(generation),
                Self::Guest(_) => client.is_guest(),
                Self::Local(_) => client.is_local(),
            }
    }

    pub(crate) fn restore(self, device: &DeviceRuntime) -> Result<HostClient> {
        use crate::account::client::AuthenticatedClient;
        use crate::account::session_restore::RestoreTrigger;
        match self {
            Self::Account(_) => AuthenticatedClient::from_saved_session_with_device(
                device.handle(),
                RestoreTrigger::DeviceStartup,
            )
            .map(|account| HostClient::signed_in(std::sync::Arc::new(account))),
            Self::Guest(_) => HostClient::guest(device.handle()),
            Self::Local(_) => HostClient::local(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::device_change::{DeviceChange, relay::Relay};

    #[test]
    fn device_changes_resume_at_the_published_cursor_and_resync_on_handoff() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut relay = Relay::new();
        let cursor = publish_changes(relay.read(None), &tx);
        assert!(matches!(rx.try_recv(), Ok(PresenceEvent::DevicesResync)));

        relay.push(DeviceChange::removed("test-device".into()));
        let cursor = publish_changes(relay.read(Some(&cursor)), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(PresenceEvent::DeviceChanged(change)) if change.id == "test-device")
        );
        let cursor = publish_changes(relay.read(Some(&cursor)), &tx);
        assert!(rx.try_recv().is_err());

        relay.reset();
        publish_changes(relay.read(Some(&cursor)), &tx);
        assert!(matches!(rx.try_recv(), Ok(PresenceEvent::DevicesResync)));
    }
}
