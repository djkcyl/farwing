//! Transport ownership and module boundaries.

#[cfg(feature = "controller")]
mod controller;
pub(crate) mod direct;
pub(crate) mod nat;
pub(crate) use nat::NETWORK;
#[cfg(feature = "controller")]
pub mod rtc;
pub mod signal;
pub(crate) use farwing_client_core::transport::transfer;
