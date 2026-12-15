//! Voice channels and calls (`docs/protocol/chat-design.md` §7, §10).

pub(crate) mod capture;
pub(crate) mod engine;
pub(crate) use farwing_client_core::features::voice::keys;
pub(crate) mod session;
pub(crate) mod settings;
pub(crate) mod sounds;
pub(crate) mod uplink;
pub(crate) mod video;
