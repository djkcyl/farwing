//! Hosting access grants in this process's network profile.
use super::{FriendDevice, TrustedDevice};
use crate::transport::NETWORK;
use anyhow::Result;

pub(crate) fn trusted() -> Vec<TrustedDevice> {
    NETWORK.records.trusted()
}

pub(crate) fn has_trusted() -> bool {
    NETWORK.records.has_trusted()
}

pub(crate) fn no_longer_trusted(public_key: &str) -> bool {
    NETWORK.records.no_longer_trusted(public_key)
}

pub(crate) fn find_trusted(public_key: &str) -> Option<TrustedDevice> {
    NETWORK.records.find_trusted(public_key)
}

pub(crate) fn replace_trusted(devices: Vec<TrustedDevice>) -> Result<()> {
    NETWORK.records.replace_trusted(devices)
}

pub(crate) fn touch_trusted(public_key: &str) {
    NETWORK.records.touch_trusted(public_key)
}

pub(crate) fn save_friend_devices(user_id: &str, host_device_id: &str, devices: Vec<FriendDevice>) {
    NETWORK
        .records
        .save_friend_devices(user_id, host_device_id, devices)
}
