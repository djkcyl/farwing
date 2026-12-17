//! Chat in the device center (`docs/protocol/chat-design.md` §12.1).
#[cfg(windows)]
pub(crate) mod cache;
pub(crate) use farwing_client_core::features::chat::{emoji, state};
#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::chat::markdown;
pub(crate) mod list;
pub(crate) mod service;

pub(crate) use service::ChatService;
#[cfg(windows)]
pub(crate) use service::ShareTarget;
#[cfg(feature = "desktop")]
pub(crate) use service::ImageKey;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use service::MicTest;
