//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel, file data as `TRANSFER`/`FLOW` on
//! the bulk channel.
#[path = "../../../../desktop/file_transfer/local.rs"]
mod local;
mod native;
#[path = "../../../../desktop/file_transfer/service.rs"]
pub(crate) mod service;
#[path = "../../../../desktop/file_transfer/storage.rs"]
mod storage;
#[cfg(test)]
mod tests;
pub(crate) mod ui;
#[path = "../../../../desktop/file_transfer/window/mod.rs"]
mod window;

pub(crate) use farwing_client_core::features::file_transfer::{controller::Transport, model, wire};
