//! Transport ownership and module boundaries.

pub(crate) mod outbox;
pub(crate) mod direct;
pub(crate) mod nat;
#[cfg(feature = "controller")]
pub mod rtc;
pub mod signal;
pub(crate) use farwing_client_core::transport::transfer;
