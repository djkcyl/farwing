//! Farwing audio, the same in every frontend: Opus, the jitter buffer,
//! mixing, resampling, echo cancellation, and the microphone and playback
//! that run them. Sound devices are opened through `cpal`; what one platform
//! adds to an output joins through [`playback::OutputHooks`]. The jitter
//! buffer is a C++ library, so this crate, unlike the client core, contains
//! `unsafe`.

pub mod dsp;
#[cfg(feature = "publish")]
pub mod desktop_mix;
#[cfg(feature = "publish")]
pub mod echo;
pub mod encoder;
#[cfg(feature = "publish")]
pub mod listen;
pub mod microphone;
pub mod mix;
pub mod neteq;
#[cfg(feature = "controller")]
pub mod playback;
pub mod sender;
#[cfg(all(feature = "controller", feature = "publish"))]
pub mod voice;
#[cfg(feature = "controller")]
pub mod waveform;

/// One 10-ms block at 48 kHz, per channel.
pub const BLOCK: usize = 480;
pub const MAX_SAMPLES: usize = 5_760;
pub const MAX_PACKET: usize = 65_535;
