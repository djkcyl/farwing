//! Native OS/driver implementations. Product policy belongs to sessions/features.
//! Select the real backend here; no placeholder implementations for future OSes.
#[cfg(windows)]
pub(crate) mod network;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    camera, capture, decoder, display, display_hdr, encoder, graphics, source, surface, swapchain,
    transfer, video_shader,
};

/// This installation's platform for registration and direct connections.
#[cfg(windows)]
pub(crate) const PLATFORM: farwing_protocol::Platform = farwing_protocol::Platform::Windows;
