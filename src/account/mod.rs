//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::account::feature_ability;
pub(crate) use farwing_client_core::account::{device_change, notices, power, session_restore};

pub mod auth;
pub mod client;
pub mod login;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::account::records;
pub(crate) mod reporting;
pub mod server;
pub(crate) mod server_changed;
