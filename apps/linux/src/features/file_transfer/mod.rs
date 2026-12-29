//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel, file data as `TRANSFER`/`FLOW` on
//! the bulk channel.
mod native;
pub(crate) use storage::local::service;
#[path = "../../../../desktop/file_transfer/storage.rs"]
mod storage;
#[cfg(test)]
use storage::local;
#[cfg(test)]
mod tests;
pub(crate) mod ui;
use crate::desktop::file_transfer::window;

pub(crate) use farwing_client_core::features::file_transfer::{model, wire};
