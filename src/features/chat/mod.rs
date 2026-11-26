//! Chat in the device center (`docs/protocol/chat-design.md` §12.1).
#[cfg(windows)]
pub(crate) mod cache;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::chat::{emoji, list, markdown};
pub(crate) use farwing_client_core::features::chat::state;
pub(crate) mod service;

pub(crate) use service::{ChatService, ShareTarget};
#[cfg(feature = "desktop")]
pub(crate) use service::{ImageKey, MicTest};
