//! Decoder configuration, cancellation and errors.

mod error;
mod video;

pub use error::DecodeError;
pub use video::{DecoderMode, DecoderNotification, VideoDecoderConfig};
