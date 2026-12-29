//! Transport ownership and module boundaries.

use farwing_client_core::transport::nat::NetworkProfile;
use std::sync::LazyLock;

pub(crate) static NETWORK: LazyLock<NetworkProfile> = LazyLock::new(|| {
    NetworkProfile::new(crate::product::local_data_dir, crate::platform::network::current)
});

pub(crate) mod direct;
pub(crate) mod nat;
#[cfg(feature = "controller")]
pub mod rtc;
pub mod signal;
pub(crate) use farwing_client_core::transport::transfer;
