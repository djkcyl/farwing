//! Use the Windows host's identity, assistance and current LAN adapters.
use super::LocalDevice;
use crate::session::host_client::HostClient;
use crate::transport::NETWORK;
use crate::transport::signal::router::Router;
use anyhow::Result;
use farwing_client_core::features::host::assist;
use farwing_client_core::transport::direct::host::{Client, Listener, Supervisor};
use std::sync::{Arc, LazyLock};

static LISTENER: LazyLock<Listener> = LazyLock::new(Listener::default);

pub(crate) fn accepting() -> bool {
    listening_port().is_some()
}

pub(crate) fn listening_port() -> Option<u16> {
    LISTENER.port()
}

pub(crate) fn start(client: HostClient, router: Arc<Router>) -> Supervisor {
    LISTENER.start(client, router, &NETWORK)
}

impl Client for HostClient {
    fn direct_device(&self) -> Result<LocalDevice> {
        self.direct_device()
    }
    fn is_active(&self) -> bool {
        self.identity.is_active()
    }
    fn requested(&self) -> bool {
        self.host.requested()
    }
    fn assistance(&self) -> &assist::Handle {
        &self.host.assistance
    }
    fn account_user_id(&self) -> Option<String> {
        self.identity.account_user_id()
    }
    fn offline(&self) -> bool {
        self.offline()
    }
    async fn refresh_account_cache(&self) -> Result<()> {
        self.refresh_account_cache().await
    }
    fn lan_ipv4_addresses() -> Vec<std::net::Ipv4Addr> {
        crate::platform::network::lan_ipv4_addresses()
    }
}
