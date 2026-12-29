//! Direct and account device history for the active profile.
use crate::account::api::DeviceList;
use crate::transport::NETWORK;
use farwing_client_core::transport::direct::store::KnownHost;

pub(crate) fn known_hosts() -> Vec<KnownHost> {
    NETWORK.records.known_hosts()
}

#[cfg(feature = "controller")]
pub(crate) fn known_host(device_id: &str) -> Option<KnownHost> {
    NETWORK.records.known_host(device_id)
}

pub(crate) fn save_device_list(user_id: &str, list: &DeviceList) {
    NETWORK.records.save_device_list(user_id, list)
}

pub(crate) fn clear_own_devices() {
    NETWORK.records.clear_own_devices()
}
