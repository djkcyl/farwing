//! Native OS/driver implementations. Product policy belongs to sessions/features.
//! Select the real backend here; no placeholder implementations for future OSes.
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    capture, credentials, decoder, display, display_hdr, encoder, graphics, host_service, output,
    surface, suspend, swapchain, transfer, video_shader, wic as image_codec,
};
