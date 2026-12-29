//! Linux playback backends and controller media preferences.

#[cfg(feature = "controller")]
pub(crate) mod audio;
#[cfg(feature = "controller")]
pub(crate) mod decoder;
#[cfg(feature = "controller")]
#[path = "../../../desktop/media/decoder_pool.rs"]
pub(crate) mod decoder_pool;
pub mod preferences;

pub use crate::platform::display::detect_local_display;
#[cfg(feature = "controller")]
pub(crate) use farwing_audio::microphone;
pub use farwing_client_core::media::{
    CodecPreference, ConnectionMediaOptions, FrameRateChoice, LocalDisplayInfo, TransportChoice,
    VideoCodec, selection,
};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::media::{
    ConnectionMediaProfile, camera, decode_api, decoder_result, desktop_tracks, geometry, video_color,
};
#[cfg(feature = "controller")]
pub(crate) use farwing_net::video_format;

#[cfg(feature = "controller")]
pub(crate) fn local_display_or_default() -> LocalDisplayInfo {
    detect_local_display().unwrap_or_else(|error| {
        tracing::warn!(error = %format!("{error:#}"), "local display not detected; using 1080p60");
        LocalDisplayInfo::FALLBACK
    })
}
