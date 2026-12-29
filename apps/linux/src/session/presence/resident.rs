//! Foreground IPC and Windows identity binding for a shared presence.
#[cfg(feature = "desktop")]
use super::PresenceState;
use super::{Owner, PresenceEvent};
use crate::account::auth::{CredentialStores, KeyringSessionStore, SessionStore};
use crate::account::device_change::relay::Cursor;
use crate::features::host;
use crate::platform::presence;
#[cfg(feature = "desktop")]
use crate::session::{device_session::DeviceRuntime, host_client::HostClient};
use anyhow::Result;
use farwing_client_core::session::host::observer;
use std::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

pub(crate) type Snapshot = observer::Snapshot<
    crate::account::reporting::Snapshot,
    host::Status,
    crate::transport::direct::managed::HostDirect,
>;

pub(super) async fn observe(
    owner: &Owner,
    events: Sender<PresenceEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let sessions = CredentialStores::for_profile().sessions()?;
    let generation = match owner {
        #[cfg(feature = "controller")]
        Owner::Account(account) => account.account_generation(),
        Owner::Host(client) => client.generation(),
    };
    let host = owner.host().map(|client| &client.host);
    let actions = host.map(|host| host.remote_actions());
    observer::observe(
        Foreground {
            owner,
            sessions,
            host,
        },
        generation,
        actions,
        events,
        cancel,
    )
    .await
}

struct Foreground<'a> {
    owner: &'a Owner,
    sessions: KeyringSessionStore,
    host: Option<&'a host::Handle>,
}

impl observer::Observer for Foreground<'_> {
    type Publication = crate::account::reporting::Snapshot;
    type Status = host::Status;
    type Direct = crate::transport::direct::managed::HostDirect;

    fn maintaining(&self) -> bool {
        presence::maintaining()
    }
    fn managed(&self) -> bool {
        presence::managed()
    }

    fn login_current(&self, _generation: &str) -> Result<bool> {
        let saved = self
            .sessions
            .load()?
            .map(|s| s.generation())
            .unwrap_or_default();
        match self.owner {
            #[cfg(feature = "controller")]
            Owner::Account(account) if saved != _generation => account.retire(),
            Owner::Host(client) if !client.matches_saved(&saved) => client.retire(),
            _ => return Ok(true),
        }
        Ok(false)
    }
    fn take_action(&self) -> Option<host::RemoteAction> {
        self.host.and_then(|host| host.take_remote_action())
    }
    async fn send_action(&self, account: String, action: host::RemoteAction) -> Result<()> {
        presence::send_action(account, action).await
    }
    async fn snapshot(
        &self,
        cursor: Option<Cursor>,
        language: String,
        revision: Option<u64>,
    ) -> Result<Option<Box<Snapshot>>> {
        presence::snapshot(
            self.host.is_some_and(|host| host.assistance.ui_present()),
            cursor,
            language,
            revision,
        )
        .await
    }
    fn publication(&self, state: Self::Publication) {
        crate::account::reporting::replace(state);
    }
    fn direct(&self, state: Self::Direct) {
        crate::transport::direct::managed::sync_local_settings(&state.settings);
        crate::transport::direct::managed::remember(state);
    }
    async fn apply(
        &self,
        capabilities: Option<host::desktop::Capabilities>,
        status: Self::Status,
        settings: host::HostSettings,
        assistance: host::assist::Snapshot,
    ) {
        if let Some(host) = self.host {
            host.apply_remote(capabilities, status, settings, assistance)
                .await;
        }
    }
    fn failed(&self, error: String) {
        if let Some(host) = self.host {
            host.remote_failed(error);
        }
    }
}

#[cfg(feature = "desktop")]
/// The device centre's view of this host now; `revision` hashes the rest.
pub(crate) fn snapshot(
    current: &HostClient,
    device_changes: &crate::account::device_change::relay::Relay,
    online: &PresenceState,
    device_cursor: Option<&Cursor>,
) -> Snapshot {
    Snapshot {
        device_changes: Some(device_changes.read(device_cursor)),
        assistance: current.host.assistance.snapshot(),
        publication: crate::account::reporting::snapshot(),
        account: current.generation(),
        online: online.clone(),
        settings: current.host.host_settings(),
        status: current.host.status(),
        capabilities: current.host.capabilities().map(|v| (*v).clone()),
        direct: crate::transport::direct::managed::current(),
        retry_at_ms: crate::session::reconnect::next().map(|at| {
            chrono::Utc::now().timestamp_millis()
                + at.saturating_duration_since(std::time::Instant::now())
                    .as_millis() as i64
        }),
        notices: crate::account::notices::pushes(),
        revision: 0,
    }
    .with_revision()
}

#[cfg(feature = "desktop")]
use farwing_client_core::session::host::{
    resident::{Host, Identity},
    startup::Probe,
};

#[cfg(feature = "desktop")]
impl Host for HostClient {
    fn generation(&self) -> String {
        self.identity.generation()
    }

    fn matches(&self, identity: &Identity) -> bool {
        self.identity.is_active()
            && match identity {
                Identity::Account(generation) => !self.identity.is_local() && self.identity.matches_saved(generation),
                Identity::Guest(_) => self.identity.is_guest(),
                Identity::Local(_) => self.identity.is_local(),
            }
    }

    fn prepare(&self) -> Probe {
        crate::session::startup::start(&self.host)
    }

    fn connect(&self) -> super::ActivePresence {
        super::start_host(self.clone(), super::PresenceMode::InProcess)
    }

    fn retire_login(&self) {
        self.identity.retire();
    }

    fn stop_hosting(&self) {
        self.host.retire();
    }

    async fn close(&self) {
        HostClient::close(self).await;
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn restore(identity: Identity, device: &DeviceRuntime) -> Result<HostClient> {
    use crate::account::client::AuthenticatedClient;
    use crate::account::session_restore::RestoreTrigger;
    match identity {
        Identity::Account(_) => AuthenticatedClient::from_saved_session_with_device(
            device.handle(),
            RestoreTrigger::DeviceStartup,
        )
        .map(|account| HostClient::signed_in(std::sync::Arc::new(account))),
        Identity::Guest(_) => HostClient::guest(device.handle()),
        Identity::Local(_) => HostClient::local(),
    }
}
