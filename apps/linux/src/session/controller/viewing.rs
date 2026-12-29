//! Windows account and device ownership for shared viewing sessions.
use crate::account::client::AuthenticatedClient;
use crate::session::presence::{self, PresenceMode};
use anyhow::Result;
use farwing_client_core::session::controller::viewing::ViewerClient;
pub(crate) use farwing_client_core::session::controller::viewing::{
    Presentation, SwitchRequest, VideoPlayer, ViewerTarget, ViewingRequest,
    run_viewer_connection_owner,
};
use farwing_client_core::transport::direct::LocalDevice;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl ViewerClient for AuthenticatedClient {
    fn from_saved_session() -> Result<Self> {
        AuthenticatedClient::from_saved_session()
    }

    fn guest_with_runtime() -> Result<Self> {
        AuthenticatedClient::guest_with_runtime()
    }

    fn local_device() -> Result<LocalDevice> {
        crate::transport::direct::local_device()
    }

    async fn close(&self) {
        AuthenticatedClient::close(self).await
    }

    async fn run_presence(self: Arc<Self>, stop: CancellationToken, cancel: CancellationToken) {
        presence::start_account(self, PresenceMode::current())
            .run_viewer(stop, cancel)
            .await;
    }
}
