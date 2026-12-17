//! Native media backends, preferences location and publication threads.

pub(crate) mod audio;
#[cfg(feature = "controller")]
pub(crate) mod decoder;
#[cfg(feature = "controller")]
pub(crate) mod decoder_pool;
pub(crate) mod microphone;
pub mod preferences;
#[cfg(all(windows, feature = "publish"))]
pub(crate) mod publish;
pub mod selection;

pub use crate::platform::display::detect_local_display;
#[cfg(all(windows, feature = "publish"))]
pub(crate) use farwing_client_core::media::encoding;
pub use farwing_client_core::media::{
    CodecPreference, ConnectionMediaOptions, FrameRateChoice, LocalDisplayInfo, TransportChoice,
    VideoCodec,
};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::media::{ConnectionMediaProfile, decode_api, decoder_result};
#[cfg(windows)]
pub(crate) use farwing_client_core::media::capture;
pub(crate) use farwing_client_core::media::{
    camera, desktop_tracks, frame_crypto, geometry, video_color,
};
pub(crate) use farwing_net::{av1, frame_meta, video_format};

#[cfg(all(target_os = "linux", feature = "controller"))]
pub(crate) fn local_display_or_default() -> LocalDisplayInfo {
    detect_local_display().unwrap_or_else(|error| {
        tracing::warn!(error = %format!("{error:#}"), "local display not detected; using 1080p60");
        LocalDisplayInfo::FALLBACK
    })
}

/// Probe the local decoders in the background, before a viewer connects
/// with this decoding mode. `delay` lets a background start settle first.
#[cfg(feature = "controller")]
pub fn prepare_decoder_support(mode: selection::ProcessingMode, delay: std::time::Duration) {
    decoder::prepare_native_decoder_support(mode, delay);
}
