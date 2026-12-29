//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{device_change, feature_ability, power, session_restore};

pub mod auth;
pub mod client;
pub mod login;
pub(crate) mod reporting;
pub mod server;
