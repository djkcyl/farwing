//! Native media backends, preferences location and publication threads.

pub(crate) mod audio;
#[cfg(feature = "controller")]
pub(crate) mod decoder;
#[cfg(feature = "controller")]
pub(crate) mod decoder_pool;
#[cfg(feature = "controller")]
pub(crate) mod microphone;
pub mod preferences;
#[cfg(all(windows, feature = "publish"))]
pub(crate) mod publish;
pub mod selection;

pub use crate::platform::display::detect_local_display;
pub use farwing_client_core::media::{
    CodecPreference, ConnectionMediaOptions, FrameRateChoice, LocalDisplayInfo, TransportChoice,
    VideoCodec,
};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::media::{ConnectionMediaProfile, decode_api, decoder_result};
pub(crate) use farwing_client_core::media::{camera, geometry, video_color};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::media::desktop_tracks;
#[cfg(feature = "publish")]
pub(crate) use farwing_client_core::media::{capture, encoding};
// Frame encryption is used by publishing and by the host; a build that only
// views has it inside the shared session.
#[allow(unused_imports)]
pub(crate) use farwing_client_core::media::frame_crypto;
pub(crate) use farwing_net::av1;
#[cfg(feature = "controller")]
pub(crate) use farwing_net::{frame_meta, video_format};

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
