//! Bind the shared account to this profile, device runtime and local services.

pub use farwing_client_core::account::{api, assist, compat};
pub(crate) use farwing_client_core::account::{power, session_restore};

pub use crate::desktop::account::{auth, client, login, server};
pub(crate) use crate::desktop::account::reporting;

mod publication;
pub(crate) const PUBLISH: Option<client::Publish> = Some(publication::schedule);

#[cfg(feature = "host")]
pub(crate) use farwing_client_core::account::device_change;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::account::notices;
