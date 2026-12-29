//! The current profile's direct connection records. With the background
//! service installed, access to the host's records still goes through the
//! resident pipe (`super::managed`).
#[cfg(feature = "desktop")]
use crate::account::api::DeviceList;
#[cfg(any(feature = "host", feature = "controller"))]
use crate::transport::NETWORK;
pub(crate) use crate::desktop::transport::direct::store::{clear_own_devices, save_device_list};
#[cfg(feature = "controller")]
pub(crate) use crate::desktop::transport::direct::store::known_host;
#[cfg(feature = "host")]
pub(crate) use crate::desktop::transport::direct::store::known_hosts;
#[cfg(feature = "host")]
use anyhow::Result;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::transport::direct::store::OwnDevice;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::transport::direct::store::device_id_of;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::transport::direct::store::{
    FriendDevice, TrustedDevice, with_view,
};

#[cfg(feature = "host")]
mod hosting;
#[cfg(feature = "host")]
pub(crate) use hosting::*;

#[cfg(feature = "host")]
pub(crate) fn forget_host(device_id: &str) -> Result<bool> {
    NETWORK.records.forget_host(device_id)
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
