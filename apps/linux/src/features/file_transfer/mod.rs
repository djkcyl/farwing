//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel, file data as `TRANSFER`/`FLOW` on
//! the bulk channel.
mod local;
pub(crate) mod service;
mod storage;
pub(crate) mod ui;

pub(crate) use farwing_client_core::features::file_transfer::{controller::Transport, model, wire};
