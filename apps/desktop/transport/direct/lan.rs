//! LAN discovery with the current network adapters.
use farwing_client_core::transport::direct::lan;
pub(crate) use farwing_client_core::transport::direct::lan::Found;

pub(crate) async fn discover(wait: std::time::Duration) -> anyhow::Result<Vec<Found>> {
    lan::discover(wait, crate::platform::network::lan_ipv4_addresses()).await
}
