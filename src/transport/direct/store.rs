//! The current profile's direct connection records. With the background
//! service installed, access to the host's records still goes through the
//! resident pipe (`super::managed`).
use crate::account::api::DeviceList;
use crate::transport::NETWORK;
#[cfg(feature = "host")]
use anyhow::Result;
pub(crate) use farwing_client_core::transport::direct::store::KnownHost;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::transport::direct::store::OwnDevice;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::transport::direct::store::device_id_of;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::transport::direct::store::{
    FriendDevice, TrustedDevice, with_view,
};

#[cfg(any(feature = "host", all(target_os = "linux", feature = "controller")))]
mod hosting;
#[cfg(any(feature = "host", all(target_os = "linux", feature = "controller")))]
pub(crate) use hosting::*;

#[cfg(feature = "host")]
pub(crate) fn known_hosts() -> Vec<KnownHost> {
    NETWORK.records.known_hosts()
}

#[cfg(feature = "controller")]
pub(crate) fn known_host(device_id: &str) -> Option<KnownHost> {
    NETWORK.records.known_host(device_id)
}

#[cfg(feature = "host")]
pub(crate) fn forget_host(device_id: &str) -> Result<bool> {
    NETWORK.records.forget_host(device_id)
}

pub(crate) fn save_device_list(user_id: &str, list: &DeviceList) {
    NETWORK.records.save_device_list(user_id, list)
}

#[cfg(feature = "desktop")]
pub(crate) fn device_list(user_id: &str) -> Option<DeviceList> {
    NETWORK.records.device_list(user_id)
}

#[cfg(feature = "controller")]
pub(crate) fn own_devices(user_id: &str) -> Vec<OwnDevice> {
    NETWORK.records.own_devices(user_id)
}

#[cfg(feature = "controller")]
pub(crate) fn own_devices_account() -> Option<String> {
    NETWORK.records.own_devices_account()
}

pub(crate) fn clear_own_devices() {
    NETWORK.records.clear_own_devices()
}
