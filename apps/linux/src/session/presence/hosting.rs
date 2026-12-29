//! Windows identity, access and direct-listener wiring for the shared host room.
use super::PresenceEvent;
use crate::account::{api::RealtimeTicket, client::AuthenticatedClient};
use crate::session::host_client::HostClient;
use anyhow::Result;
use farwing_client_core::{
    features::host::operations::power,
    session::{host::hosting, signal::router::Router},
    transport::direct::host::Supervisor,
};
use std::sync::{Arc, mpsc::Sender};
use tokio_util::sync::CancellationToken;

pub(super) async fn run(
    client: &HostClient,
    events: Sender<PresenceEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    hosting::run(client, crate::transport::signal::PROFILE, events, cancel).await
}

impl hosting::Backend for HostClient {
    type Account = AuthenticatedClient;
    fn account(&self) -> Option<Arc<AuthenticatedClient>> {
        self.identity.account()
    }
    async fn ticket(&self) -> Result<RealtimeTicket> {
        self.identity.presence_ticket().await
    }
    fn start_direct(&self, router: Arc<Router>) -> Supervisor {
        crate::transport::direct::host::start(self.clone(), router)
    }
    fn direct_enabled(&self) -> bool {
        crate::transport::nat::settings::current().direct
    }
    fn power(&self) -> &power::Handle {
        &self.host.power
    }
}
