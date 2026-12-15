//! Native capture and playback for calls and channel video.
pub(crate) mod capture;
mod playback;
pub(crate) mod textures;

pub(crate) use playback::{Picture, decode_loop};
