//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{power, session_restore};

pub mod auth;
pub mod client;
pub mod login;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::account::device_change;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::account::notices;
pub(crate) mod reporting;
pub mod server;
