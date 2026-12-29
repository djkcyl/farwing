//! Bind a shared host identity to Windows profile credentials and services.
use super::device_session::DeviceHandle;
use crate::account::client::AuthenticatedClient;
use crate::account::server::{ProfileServer, ServerConfig};
use crate::features::host;
use crate::i18n::t;
use anyhow::{Result, bail};
use farwing_client_core::session::host::identity::Identity;
use std::sync::Arc;

type HostIdentity = Identity<AuthenticatedClient, host::wol::setup::Status>;

#[derive(Clone)]
pub(crate) struct HostClient(Arc<HostOwner>);

pub(crate) struct HostOwner {
    pub host: host::Handle,
    pub identity: HostIdentity,
}

impl std::ops::Deref for HostClient {
    type Target = HostOwner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::Deref for HostOwner {
    type Target = HostIdentity;

    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}

impl Drop for HostOwner {
    fn drop(&mut self) {
        self.host.retire();
    }
}

impl HostClient {
    pub(crate) fn signed_in(account: Arc<AuthenticatedClient>) -> Self {
        let mut host = host::Handle::load(account.user_id(), &account.device_id());
        host.bind_account(account.account_generation());
        let owner = Arc::new(HostOwner {
            identity: Identity::signed_in(Arc::clone(&account), &host),
            host,
        });
        // A login can outlive its hosting role (for example, in a viewer).
        let weak = Arc::downgrade(&owner);
        account.on_end(move || {
            if let Some(owner) = weak.upgrade() {
                owner.host.retire();
            }
        });
        Self(owner)
    }

    pub fn guest(device: DeviceHandle) -> Result<Self> {
        // The installation exists before its first registration returns a device ID.
        let id = device.identity().client_identity()?.client_id;
        let mut host = host::Handle::load_guest(&id);
        let identity = Identity::guest((*device).clone(), &id, ServerConfig::require, &host);
        host.bind_account(identity.generation());
        Ok(Self(Arc::new(HostOwner { host, identity })))
    }

    /// This installation signed out: a guest of the server, or a local host
    /// when there is no server or only direct connections are allowed (a
    /// guest would wait for a server and never accept a session).
    pub fn signed_out(device: DeviceHandle) -> Result<Self> {
        if Self::serverless() {
            Self::local()
        } else {
            Self::guest(device)
        }
    }
    /// A signed-out host does not use a server.
    pub fn serverless() -> bool {
        Self::serverless_setting().unwrap_or(true)
    }
    /// [`Self::serverless`], or `None` when the server setting cannot be
    /// read just now.
    pub fn serverless_setting() -> Option<bool> {
        let server = crate::account::server::ServerConfig::load().ok()?;
        Some(server.is_none() || crate::transport::nat::settings::current().serverless)
    }
    /// A host without a server: this profile's device key and settings, the
    /// device ID derived from the key unless it is registered.
    pub fn local() -> Result<Self> {
        let device = crate::transport::direct::local_device()?;
        let mut host = host::Handle::load_guest(&device.identity.client_id);
        let identity = Identity::local(device, &host);
        host.bind_account(identity.generation());
        Ok(Self(Arc::new(HostOwner { host, identity })))
    }

    /// No server is used: a local host, or "direct connections only".
    pub(crate) fn offline(&self) -> bool {
        self.is_local() || crate::transport::nat::settings::current().serverless
    }

    /// Refresh the account's device list and the friend devices that may
    /// control this one (the caches direct connections use).
    pub(crate) async fn refresh_account_cache(&self) -> Result<()> {
        match self.identity.account() {
            Some(c) if !self.offline() => {
                c.list_devices().await?;
                c.refresh_friend_access().await
            }
            _ => bail!("{}", t().session.error_no_account_connection),
        }
    }

    pub(crate) fn direct_device(&self) -> Result<crate::transport::direct::LocalDevice> {
        self.identity
            .direct_device(crate::transport::direct::local_device)
    }

    pub async fn close(&self) {
        self.identity
            .close(async |account| account.close().await)
            .await;
    }
}

impl AuthenticatedClient {
    /// Cache the friends' devices that may control this one, for admitting
    /// them on direct connections (`docs/access-model.md` §2.2).
    async fn refresh_friend_access(&self) -> Result<()> {
        if self.is_guest() {
            anyhow::bail!("{}", t().common.signed_out);
        }
        let list = self
            .request_waiting(|api| async move { api.friend_access().await })
            .await?;
        let devices = list
            .devices
            .into_iter()
            .map(|d| crate::transport::direct::store::FriendDevice {
                device_id: d.device_id,
                public_key: d.public_key,
                alias: d.alias,
                user_id: d.user_id,
                nickname: d.nickname,
                grants: d.grants,
            })
            .collect();
        crate::transport::direct::store::save_friend_devices(
            self.user_id(),
            &crate::transport::direct::local_device()?.identity.device_id,
            devices,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::api::ClientIdentity;
    use crate::transport::direct::LocalDevice;

    fn test_owner() -> Result<HostClient> {
        let device = LocalDevice::from_identity(
            ClientIdentity::new("local-test", "", &[7; 32])?,
            "local".to_owned(),
        )?;
        let host = host::Handle::default();
        let identity = Identity::local(device, &host);
        Ok(HostClient(Arc::new(HostOwner { host, identity })))
    }

    #[test]
    fn last_host_owner_retires_leases_even_if_the_settings_handle_survives() -> Result<()> {
        let owner = test_owner()?;
        let settings = owner.host.clone();
        let presence = owner.clone();
        let ended = owner.ended();
        settings.set_allowed(true);
        let request = presence.host.subscribe();
        let lease = presence.host.lease(request.borrow().as_ref().unwrap());
        drop(owner);
        assert!(lease.requested());
        drop(presence);
        assert!(!lease.requested());
        assert!(ended.is_cancelled());
        assert!(request.borrow().is_none());
        settings.set_allowed(true);
        assert!(!settings.requested());
        Ok(())
    }

    #[tokio::test]
    async fn idle_forwarding_releases_the_previous_host() -> Result<()> {
        use crate::features::host::forwarding;
        use std::time::Duration;
        let client = test_owner()?;
        let ended = client.ended();
        let participant = forwarding::ROOMS.register(
            1,
            farwing_client_core::features::host::forwarding::Subscription {
                client,
                session_id: "test".into(),
                allowed: false,
                e2ee_only: true,
            },
            Arc::default(),
            false,
            Vec::new(),
            Arc::new(|| false),
            Arc::default(),
        );
        drop(participant);
        tokio::time::timeout(Duration::from_secs(2), ended.cancelled()).await?;
        Ok(())
    }
}
