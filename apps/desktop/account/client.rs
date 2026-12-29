//! The profile runtime owns registration, publication and local caches.
//! Account state, requests and cancellation live in the shared session.

use anyhow::{Context, Result};
use farwing_client_core::account::client::publication::Publisher;
use farwing_client_core::account::client::{AccountClient, AccountDevice, AccountSession};
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::account::api::{DeviceList, DevicePolicy, ServerApi};
use crate::account::auth::{
    CredentialStores, KeyringSessionStore, LoginSession, NativeIdentity,
};
use crate::account::server::{ProfileServer, ServerConfig};
use crate::account::session_restore::RestoreTrigger;
use crate::i18n::t;
use super::device::{DeviceHandle, DeviceRuntime};

pub use farwing_client_core::account::client::{LogoutOutcome, NoSavedSession, RestorationStage};

pub(crate) type Publish =
    fn(&DeviceHandle, &mut Publisher, &LoginSession, ServerApi, CancellationToken);

pub struct ProfileDevice {
    device: DeviceHandle,
    publication: Mutex<Publisher>,
}

impl ProfileDevice {
    pub(super) fn new(device: DeviceHandle) -> Self {
        Self {
            device,
            publication: Mutex::default(),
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

    fn publish(&self, session: &LoginSession, api: ServerApi, ended: CancellationToken) {
        if let Some(publish) = crate::account::PUBLISH {
            let mut task = self.publication.lock().unwrap_or_else(|e| e.into_inner());
            publish(&self.device, &mut task, session, api, ended);
        }
    }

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

impl AccountClient for AuthenticatedClient {
    type Device = ProfileDevice;

    fn account(&self) -> &AccountSession<ProfileDevice> {
        &self.account
    }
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

    pub(crate) async fn close_device_owner(&self) {
        if let Some(runtime) = self.owned_device.lock().await.take() {
            runtime.close().await;
        }
    }

    /// Finish process-owned initialization work without logging out the account.
    pub async fn close(&self) {
        let task = self
            .device()
            .publication
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_task();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.close_device_owner().await;
    }

    pub(crate) async fn logout_account(&self) -> LogoutOutcome {
        let outcome = self.account.logout_account().await;
        self.close_device_owner().await;
        outcome
    }
}
