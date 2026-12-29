//! Bind shared Wake-on-LAN delivery to this computer's physical interfaces.
use crate::i18n::t;
use crate::platform::wol as network;
use anyhow::Result;
use farwing_client_core::features::wol::Sent;
pub(crate) use farwing_client_core::features::wol::Target;

#[cfg(feature = "controller")]
pub(crate) async fn wake_locally(target: &farwing_protocol::api::WolTarget) -> Result<u32> {
    let target = Target::from_wire(target)?;
    Ok(send(target, || true).await?.sent)
}

pub(crate) async fn inventory() -> Result<Vec<network::Interface>> {
    tokio::task::spawn_blocking(network::inventory)
        .await
        .map_err(|_| anyhow::anyhow!(t().features.wol_network_read_interrupted))?
}

pub(crate) async fn send(
    target: Target,
    valid: impl Fn() -> bool + Send + 'static,
) -> Result<Sent> {
    target
        .send(
            inventory().await?,
            |i| (i.ip, i.prefix),
            move |interface, packet, destinations| {
                network::send(interface, packet, destinations, valid)
            },
        )
        .await
}
