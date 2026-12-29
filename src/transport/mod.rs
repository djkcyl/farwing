//! Transport ownership and module boundaries.

pub(crate) mod direct;
pub(crate) use crate::desktop::transport::{NETWORK, nat, transfer};
#[cfg(feature = "controller")]
pub mod rtc;
pub mod signal;
