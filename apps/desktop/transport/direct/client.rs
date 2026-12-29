//! Adapt the shared handshake to this profile and the application's signal owner.
use super::{LocalDevice, Target};
use crate::transport::NETWORK;
use anyhow::Result;
use farwing_client_core::transport::direct::client as handshake;
use farwing_protocol::direct::DirectHello;
use tokio_util::sync::CancellationToken;

pub(crate) async fn pair(
    target: &Target,
    device_id: &str,
    local: &LocalDevice,
    shown: impl FnOnce(String),
    agreed: tokio::sync::oneshot::Receiver<()>,
    cancel: &CancellationToken,
) -> Result<DirectHello> {
    handshake::pair(
        target,
        device_id,
        local,
        shown,
        agreed,
        cancel,
        &NETWORK.records,
    )
    .await
}
