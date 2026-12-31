//! Chat in the device center (`docs/protocol/chat-design.md` §12.1).
pub(crate) use farwing_client_core::features::chat::{emoji, list, markdown, state};
pub(crate) mod cache;
pub(crate) mod service;

pub(crate) use service::{ChatService, ImageKey, LinuxChatFrontend};
