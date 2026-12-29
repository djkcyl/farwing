//! Shared SESSION messages and Linux controller endpoints.
mod controller;
pub use controller::*;
pub use farwing_client_core::features::stream_control::MAX_CUSTOM_BITRATE_MBPS;
pub(crate) use farwing_client_core::features::stream_control::{camera, wire};
