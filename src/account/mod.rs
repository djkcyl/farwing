//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{power, session_restore};

#[path = "../../apps/desktop/account/auth/mod.rs"]
pub mod auth;
#[path = "../../apps/desktop/account/client.rs"]
pub mod client;
#[path = "../../apps/desktop/account/login.rs"]
pub mod login;
mod publication;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::account::device_change;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::account::notices;
#[path = "../../apps/desktop/account/reporting.rs"]
pub(crate) mod reporting;
#[path = "../../apps/desktop/account/server.rs"]
pub mod server;
