//! Active decoder configuration and cancellation.

#![forbid(unsafe_code)]

#[cfg(windows)]
use crate::media::VideoCodec;

#[cfg(windows)]
/// Decoder selected by the candidate owner; this layer never falls back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DecoderMode {
    /// Decode on the selected hardware device.
    #[default]
    Hardware,
    /// Decode with the selected Rust software core.
    Software,
}

#[cfg(windows)]
/// Parameters for opening a video decoder session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDecoderConfig {
    /// Input video codec.
    pub codec: VideoCodec,
    /// Expected width (may be refined from bitstream).
    pub width: u32,
    /// Expected height (may be refined from bitstream).
    pub height: u32,
    /// Explicit hardware or software implementation.
    pub mode: DecoderMode,
    /// Annex-B codec parameter sets; may be empty until the first keyframe.
    pub extra_data: bytes::Bytes,
}

/// Shared decoder cancellation, independent of an executor.
#[derive(Clone)]
pub struct DecoderNotification {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DecoderNotification {
    pub fn new(cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self { cancelled }
    }

    #[cfg(windows)]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn shared_cancellation(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.cancelled.clone()
    }

    pub fn cancellation(&self) -> &std::sync::atomic::AtomicBool {
        &self.cancelled
    }
}

impl Default for DecoderNotification {
    fn default() -> Self {
        Self::new(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )))
    }
}
