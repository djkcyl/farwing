//! Account and device ownership independent of the platform credential store.
pub mod api;
pub mod assist;
pub mod auth;
pub mod client;
pub mod compat;
pub mod device_change;
pub mod feature_ability;
mod http;
pub mod login;
pub mod notices;
pub mod power;
#[cfg(feature = "host")]
pub mod records;
pub mod registration;
pub mod server;
pub mod session_restore;

/// Only facts that can be included in registration. Native diagnostics stay local.
#[derive(Clone, PartialEq)]
pub struct DeviceProfile {
    pub platform: farwing_protocol::Platform,
    pub name: String,
    pub os: String,
    pub hardware: Option<farwing_protocol::api::HardwareInfo>,
}
