//! Linux controller features.
pub(crate) mod chat;
pub(crate) mod clipboard;
pub(crate) mod file_transfer;
pub(crate) mod port_mapping;
#[path = "../../../desktop/remote_upgrade.rs"]
pub(crate) mod remote_upgrade;
pub mod stream_control;
pub(crate) use farwing_client_core::features::{participants, remote_input, viewing_settings};
