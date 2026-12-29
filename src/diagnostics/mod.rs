//! Diagnostics ownership and module boundaries.

pub(crate) mod native;
pub use crate::desktop::diagnostics::logging;
pub use farwing_client_core::diagnostics::performance;

pub(crate) mod bundle;
pub(crate) mod remote;
