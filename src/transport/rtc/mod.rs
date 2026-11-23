//! Client adapters for the common RTC connection and its media tracks.

pub(crate) mod forward;
mod peer;
mod statistics;
mod tracks;

pub(crate) use farwing_net::rtc::{SessionWorkers, impair, recovery};
pub use farwing_protocol::peer::channel::ALL as DATA_CHANNEL_LABELS;
pub use farwing_protocol::realtime::IceServer;
pub(crate) use peer::DataChannels;
pub use peer::NativePeer;
pub(crate) use tracks::{
    EncodedVideoFrame, FrameSenderTiming, VideoFrameSink, VideoTrackSource,
};
#[cfg(windows)]
pub(crate) use tracks::VideoTrackSource;
pub use tracks::{ForwardedTrack, MediaKind, RtpForwardConfig, RtpForwarder};

pub(crate) fn std_mutex_lock<T>(lock: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
