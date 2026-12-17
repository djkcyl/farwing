pub(crate) mod dsp;
#[cfg(all(windows, feature = "publish"))]
pub(crate) mod echo;
pub(crate) mod encoder;
pub(crate) mod mix;
pub(crate) mod neteq;
pub(crate) mod sender;
#[cfg(feature = "controller")]
pub(crate) mod waveform;

pub(crate) const BLOCK: usize = 480;
const MAX_SAMPLES: usize = 5_760;
const MAX_PACKET: usize = 65_535;

#[cfg(feature = "controller")]
mod playback;
#[cfg(feature = "controller")]
pub(crate) use playback::*;
