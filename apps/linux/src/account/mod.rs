//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{device_change, feature_ability, power, session_restore};

#[path = "../../../desktop/account/auth/mod.rs"]
pub mod auth;
#[path = "../../../desktop/account/client.rs"]
pub mod client;
#[path = "../../../desktop/account/login.rs"]
pub mod login;
#[path = "../../../desktop/account/reporting.rs"]
pub(crate) mod reporting;
#[path = "../../../desktop/account/server.rs"]
pub mod server;
