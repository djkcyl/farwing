//! A presentation queue for this viewer's decoded surfaces.
use super::DecodedVideoFrame;
use farwing_client_core::media::present_queue::{self, Picture};

pub(super) type PresentQueue = present_queue::PresentQueue<DecodedVideoFrame>;

pub(super) fn new() -> PresentQueue {
    PresentQueue::new(catch_up_override().unwrap_or(true))
}

impl Picture for DecodedVideoFrame {
    fn rtp_timestamp(&self) -> u32 {
        self.rtp_timestamp
    }
}

/// `FARWING_VIEWER_CATCHUP`: `Some(true)` / `Some(false)` forces catch-up
/// on / off; `None` follows the playback mode.
pub(super) fn catch_up_override() -> Option<bool> {
    static ON: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *ON.get_or_init(
        || match std::env::var("FARWING_VIEWER_CATCHUP").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        },
    )
}
