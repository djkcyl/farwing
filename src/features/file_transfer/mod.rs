//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel, file data as `TRANSFER`/`FLOW` on
//! the bulk channel.
#[cfg(all(windows, feature = "host"))]
pub(crate) mod host;
pub(crate) use farwing_client_core::features::file_transfer::{model, wire};
mod storage;
#[cfg(any(feature = "controller", feature = "host"))]
mod local;
#[cfg(feature = "controller")]
pub(crate) mod service;
#[cfg(feature = "desktop")]
pub(crate) mod ui;

#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::features::file_transfer::controller::Transport;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::features::file_transfer::lock;
