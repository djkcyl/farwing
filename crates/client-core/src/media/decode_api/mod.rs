//! Decoder configuration, cancellation and errors.

mod error;
mod video;

pub use error::DecodeError;
pub use video::DecoderNotification;
#[cfg(windows)]
pub use video::{DecoderMode, VideoDecoderConfig};
