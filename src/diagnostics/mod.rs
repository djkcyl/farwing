//! Diagnostics ownership and module boundaries.

mod native;
#[path = "../../apps/desktop/diagnostics/logging/mod.rs"]
pub mod logging;
pub use farwing_client_core::diagnostics::performance;

pub(crate) mod bundle;
pub(crate) mod remote;
