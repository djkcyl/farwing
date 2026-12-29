//! Windows diagnostic export and the profile's download location.
#[cfg(feature = "host")]
mod host;
#[cfg(feature = "host")]
pub(crate) use host::start;
#[cfg(feature = "controller")]
pub(crate) use crate::desktop::diagnostics::remote as service;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::diagnostics::remote::{Phase, Snapshot};
