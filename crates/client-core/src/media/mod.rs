//! Media settings, capabilities and policy independent of native devices.

pub mod audio;
pub mod bitrate;
pub mod camera;
pub mod capture;
#[cfg(feature = "controller")]
pub mod decode_api;
#[cfg(feature = "controller")]
pub mod decoder;
#[cfg(feature = "controller")]
pub mod decoder_result;
pub mod desktop_tracks;
#[cfg(feature = "publish")]
pub mod encoding;
pub mod frame_crypto;
pub mod geometry;
pub mod preferences;
mod profile;
#[cfg(feature = "publish")]
pub mod publish;
pub mod selection;
pub mod video_color;

#[cfg(feature = "publish")]
use farwing_net::frame_meta;
use farwing_net::{av1, video_format};
pub use profile::*;
