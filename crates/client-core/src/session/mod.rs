//! Role selection, online presence and session control.
#[cfg(feature = "controller")]
pub mod controller;
#[cfg(feature = "host")]
pub mod host;
pub mod presence;
pub mod reconnect;
pub mod signal;
