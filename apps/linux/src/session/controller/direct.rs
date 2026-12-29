//! The direct CLI uses the same profile adapter as a direct viewer window.
use super::ControllerConnection;
use crate::account::client::AuthenticatedClient;
use crate::media::ConnectionMediaOptions;
use anyhow::Result;
pub use direct::DirectRequest;
use farwing_client_core::session::controller::direct;
use farwing_protocol::direct::DirectHello;
use tokio_util::sync::CancellationToken;

pub(crate) async fn connect_headless(
    request: &DirectRequest,
    options: ConnectionMediaOptions,
    cancel: &CancellationToken,
) -> Result<(ControllerConnection, DirectHello)> {
    direct::connect_headless::<AuthenticatedClient>(request, options, cancel).await
}
