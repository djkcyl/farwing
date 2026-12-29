//! The account, guest viewer and resident each own the runtime they start.
use super::auth::CredentialStores;
use crate::session::device_session::Registration;
use anyhow::Result;
use farwing_client_core::account::registration::runtime;

#[derive(Clone)]
pub(crate) struct DeviceHandle {
    pub(crate) stores: CredentialStores,
    queue: runtime::Handle,
}

impl std::ops::Deref for DeviceHandle {
    type Target = runtime::Handle;
    fn deref(&self) -> &Self::Target {
        &self.queue
    }
}

pub(crate) struct DeviceRuntime {
    stores: CredentialStores,
    runtime: runtime::Runtime,
}

impl DeviceRuntime {
    pub(crate) fn start(stores: CredentialStores) -> Result<Self> {
        let runtime = runtime::Runtime::start(stores.identities()?, Registration)?;
        Ok(Self { stores, runtime })
    }

    pub(crate) fn handle(&self) -> DeviceHandle {
        DeviceHandle {
            stores: self.stores.clone(),
            queue: self.runtime.handle(),
        }
    }

    pub(crate) async fn close(self) {
        self.runtime.close().await;
    }
}
