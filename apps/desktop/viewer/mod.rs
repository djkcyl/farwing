//! Playback, presentation queues and controls independent of the native window.

pub(crate) mod annotation;
pub(crate) mod audio_view;
pub(crate) mod decode_pipeline;
pub(crate) mod frames;
pub(crate) mod hud;
pub(crate) mod participants;
mod performance_alerts;
mod performance_panel;
pub(crate) mod present_queue;
pub(crate) mod room_notices;
pub(crate) mod stream_menu;

use frames::{DecodedVideoFrame, FrameQueue, mutex_lock};
use present_queue::PresentQueue;
