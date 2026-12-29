use crate::diagnostics::performance::PerformanceMonitor;
use crate::media::decoder::RenderSurface;
use crate::media::video_color::RenderColor;
use crate::transport::rtc::FrameSenderTiming;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub(crate) struct DecodedVideoFrame {
    pub(crate) is_new_picture: Option<bool>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) surface: RenderSurface,
    pub(crate) color: RenderColor,
    pub(crate) received_at: Instant,
    pub(crate) decoded_at: Instant,
    pub(crate) assembly_delay: Duration,
    pub(crate) input_queue_delay: Duration,
    pub(crate) decode_pipeline_delay: Duration,
    pub(crate) sender_timing: FrameSenderTiming,
    pub(crate) rtp_timestamp: u32,
}

use super::PresentQueue;

// Presentation owns the pending decoded pictures (normally one; see
// `present_queue`). Replacing a picture releases its display lease; the
// decoder retains its own references.
pub(crate) type FrameQueue = Arc<Mutex<PresentQueue>>;

/// The presentation clock must not throttle decoding of reference pictures.
pub(crate) fn take_next_frame(
    queue: &mut PresentQueue,
    performance: &PerformanceMonitor,
) -> Option<DecodedVideoFrame> {
    let frame = queue.take();
    performance.set_presentation_queue_frames(queue.len());
    frame
}

pub(crate) fn mutex_lock<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
