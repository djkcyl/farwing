//! Chat in the device center (`docs/protocol/chat-design.md` §12.1).
#[cfg(windows)]
pub(crate) mod cache;
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::chat::{emoji, list, markdown};
pub(crate) use farwing_client_core::features::chat::state;
pub(crate) mod service;

pub(crate) use service::ChatService;
#[cfg(windows)]
pub(crate) use service::ShareTarget;
#[cfg(feature = "desktop")]
pub(crate) use service::ImageKey;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use service::MicTest;
