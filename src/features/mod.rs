//! Features ownership and module boundaries.

#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) mod chat;
#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) mod voice;
pub(crate) mod clipboard;
pub(crate) mod drag_drop;
#[cfg(any(feature = "controller", feature = "host"))]
pub(crate) mod file_transfer;
#[cfg(feature = "host")]
pub(crate) mod host;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::features::remote_cursor;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::features::participants;
pub(crate) mod port_mapping;
#[cfg(feature = "controller")]
pub(crate) mod remote_input;
#[cfg(feature = "controller")]
pub(crate) use crate::desktop::remote_upgrade;
pub mod stream_control;
#[cfg(feature = "controller")]
pub(crate) mod viewing_settings;
pub(crate) mod wol;
