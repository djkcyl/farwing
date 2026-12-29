//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{device_change, feature_ability, power, session_restore};

pub use crate::desktop::account::{auth, client, login, server};
pub(crate) use crate::desktop::account::reporting;

// This controller reports its device facts at registration only.
pub(crate) const PUBLISH: Option<client::Publish> = None;
