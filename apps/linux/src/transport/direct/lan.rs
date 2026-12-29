//! LAN discovery with the current Windows adapters.
#[cfg(feature = "controller")]
use farwing_client_core::transport::direct::lan;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::transport::direct::lan::Found;

#[cfg(feature = "controller")]
pub(crate) async fn discover(wait: std::time::Duration) -> anyhow::Result<Vec<Found>> {
    lan::discover(wait, crate::platform::network::lan_ipv4_addresses()).await
}
