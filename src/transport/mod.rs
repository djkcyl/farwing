//! Transport ownership and module boundaries.

pub(crate) mod direct;
#[path = "../../apps/desktop/transport/nat/mod.rs"]
pub(crate) mod nat;
pub(crate) use nat::NETWORK;
#[cfg(feature = "controller")]
pub mod rtc;
pub mod signal;
pub(crate) use farwing_client_core::transport::transfer;
