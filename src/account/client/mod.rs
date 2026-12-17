//! The profile runtime owns registration, publication and local caches.
//! Account state, requests and cancellation live in the shared session.

#[cfg(windows)]
use std::sync::Mutex;

#[cfg(windows)]
use anyhow::bail;
use anyhow::{Context, Result};
use farwing_client_core::account::client::{AccountDevice, AccountSession};
use tokio_util::sync::CancellationToken;

use crate::account::api::{DeviceList, DevicePolicy, ServerApi};
#[cfg(windows)]
use crate::account::auth::SessionStore;
use crate::account::auth::{CredentialStores, KeyringSessionStore, LoginSession, NativeIdentity};
use crate::account::server::{ProfileServer, ServerConfig};
use crate::account::session_restore::RestoreTrigger;
use crate::i18n::t;
use crate::session::device_session::{DeviceHandle, DeviceRuntime};

pub use farwing_client_core::account::client::{LogoutOutcome, NoSavedSession, RestorationStage};

#[cfg(windows)]
mod publication;

pub struct ProfileDevice {
    device: DeviceHandle,
    #[cfg(windows)]
    publication: Mutex<publication::Sync>,
}

impl ProfileDevice {
    pub(super) fn new(device: DeviceHandle) -> Self {
        Self {
            device,
            #[cfg(windows)]
            publication: Mutex::new(publication::Sync::default()),
        }
    }
}

impl AccountDevice for ProfileDevice {
    type Store = KeyringSessionStore;

    fn sessions(&self) -> Result<Self::Store> {
        self.device.stores.sessions()
    }

    fn identity(&self) -> NativeIdentity {
        self.device.identity()
    }

    async fn ensure(&self, force: bool) -> Result<NativeIdentity> {
        self.device.ensure(force).await
    }

    async fn startup_retry_delay(&self) -> Result<std::time::Duration> {
        self.device.startup_retry_delay().await
    }

    async fn set_policy(&self, value: DevicePolicy) -> Result<()> {
        self.device.set_policy(value).await
    }

    async fn set_name(&self, expected_id: String, value: String) -> Result<()> {
        self.device.set_name(expected_id, value).await
    }

    fn save_device_list(&self, user_id: &str, list: &DeviceList) {
        crate::transport::direct::store::save_device_list(user_id, list);
    }

    #[cfg(windows)]
    fn publish(&self, session: &LoginSession, api: ServerApi, ended: CancellationToken) {
        self.schedule_publication(session, api, ended);
    }

    // Linux registers its device facts but does not publish a desktop wallpaper.
    #[cfg(target_os = "linux")]
    fn publish(&self, _: &LoginSession, _: ServerApi, _: CancellationToken) {}

    #[cfg(feature = "controller")]
    type Codes = crate::account::auth::AssistCodeStore;

    #[cfg(feature = "controller")]
    fn assist_codes(&self, user_id: &str) -> Result<Self::Codes> {
        Self::Codes::new(user_id)
    }
}

pub struct AuthenticatedClient {
    account: AccountSession<ProfileDevice>,
    owned_device: tokio::sync::Mutex<Option<DeviceRuntime>>,
}

impl std::ops::Deref for AuthenticatedClient {
    type Target = AccountSession<ProfileDevice>;

    fn deref(&self) -> &Self::Target {
        &self.account
    }
}

impl AuthenticatedClient {
    pub fn from_saved_session() -> Result<Self> {
        let runtime = DeviceRuntime::start(CredentialStores::for_profile())?;
        Self::load(runtime.handle(), Some(runtime), RestoreTrigger::DeviceStartup)
    }

    pub(crate) fn from_saved_session_with_device(
        device: DeviceHandle,
        trigger: RestoreTrigger,
    ) -> Result<Self> {
        Self::load(device, None, trigger)
    }

    fn load(
        device: DeviceHandle,
        owned_device: Option<DeviceRuntime>,
        restore_trigger: RestoreTrigger,
    ) -> Result<Self> {
        let account = AccountSession::load(ProfileDevice::new(device), ServerConfig::load, restore_trigger)?;
        Ok(Self {
            account,
            owned_device: tokio::sync::Mutex::new(owned_device),
        })
    }

    pub(crate) fn guest(device: DeviceHandle) -> Result<Self> {
        let server = ServerConfig::load()?.context(t().session.no_server_set)?;
        Ok(Self {
            account: AccountSession::guest(ProfileDevice::new(device), &server)?,
            owned_device: tokio::sync::Mutex::new(None),
        })
    }

    /// Like [`Self::guest`], with a device runtime of its own.
    pub(crate) fn guest_with_runtime() -> Result<Self> {
        let runtime = DeviceRuntime::start(CredentialStores::for_profile())?;
        let client = Self::guest(runtime.handle())?;
        *client.owned_device.try_lock().expect("new client") = Some(runtime);
        Ok(client)
    }

    #[cfg(feature = "controller")]
    pub(crate) fn viewing_settings_store(
        &self,
        publisher_id: &str,
    ) -> Result<crate::features::viewing_settings::ViewingSettingsStore> {
        crate::features::viewing_settings::ViewingSettingsStore::new(
            self.user_id(),
            publisher_id,
        )
    }
    #[cfg(feature = "controller")]
    pub(crate) fn port_mapping_store(
        &self,
        publisher_id: &str,
    ) -> Result<crate::features::port_mapping::store::Store> {
        crate::features::port_mapping::store::Store::new(self.user_id(), publisher_id)
    }
    #[cfg(feature = "controller")]
    pub(crate) fn file_transfer_store(
        &self,
        publisher_id: &str,
    ) -> Result<crate::features::file_transfer::Store> {
        crate::features::file_transfer::Store::new(self.user_id(), publisher_id)
    }

    pub(crate) async fn close_device_owner(&self) {
        if let Some(runtime) = self.owned_device.lock().await.take() {
            runtime.close().await;
        }
    }

    /// Finish process-owned initialization work without logging out the account.
    pub async fn close(&self) {
        #[cfg(windows)]
        {
            let publication = self
                .device()
                .publication
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .task
                .take();
            if let Some(task) = publication {
                task.abort();
                let _ = task.await;
            }
        }
        self.close_device_owner().await;
    }

    pub(crate) async fn logout_account(&self) -> LogoutOutcome {
        let outcome = self.account.logout_account().await;
        self.close_device_owner().await;
        outcome
    }

    /// Cache the friends' devices that may control this one, for admitting
    /// them on direct connections (`docs/access-model.md` §2.2).
    #[cfg(all(windows, feature = "host"))]
    pub(crate) async fn refresh_friend_access(&self) -> Result<()> {
        if self.is_guest() {
            bail!("{}", t().common.signed_out);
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
