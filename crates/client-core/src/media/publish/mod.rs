//! Format negotiation, stream budgets and feedback-driven recovery.
use crate::media::geometry::Tier;

#[cfg(feature = "host")]
pub mod encode_group;
mod encoding_settings;
pub mod format;
pub mod parameters;
pub mod recovery;
#[cfg(feature = "host")]
pub mod send_control;
#[cfg(feature = "controller")]
pub mod video;

pub use encoding_settings::{EncoderCodec, EncoderMode, EncodingSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoConfig {
    pub fps: u32,
    pub requested_fps: u32,
    pub fps_limit: u32,
    /// The custom quality's bitrate (bps).
    pub bitrate: u32,
    pub quality: parameters::Quality,
    /// Where automatic quality starts.
    pub auto_tier: Tier,
    pub revision: u64,
    pub format: format::Format,
    pub color: format::Color,
    /// A size cap below what the decoder takes (the shared stream).
    pub requested_maximum: Option<(u32, u32)>,
    pub maximum: (u32, u32),
    pub maximum_fps: u32,
    /// The largest tier both sides take for this screen.
    pub maximum_tier: Tier,
    pub sending: bool,
    pub capturing: bool,
    pub cursor_capture: bool,
    pub weak_network: parameters::WeakNetwork,
    pub cinema: bool,
    /// Frame-rate cap while the controller's decoder falls behind; 0 = none.
    pub receiver_fps: u32,
    /// The codec the controller asked for from the session's start (its
    /// later settings keep it current); None lets the host choose.
    pub requested_codec: Option<format::Codec>,
}
impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            fps: 30,
            requested_fps: 30,
            fps_limit: 144,
            bitrate: 8_000_000,
            quality: parameters::Quality::Tier(Tier::P1080),
            auto_tier: Tier::P1080,
            revision: 0,
            format: format::Format::AVC,
            color: format::Color::Sdr,
            requested_maximum: None,
            maximum: (3840, 2160),
            maximum_fps: 144,
            maximum_tier: Tier::P2160,
            sending: true,
            capturing: true,
            cursor_capture: false,
            weak_network: parameters::WeakNetwork::Bitrate,
            cinema: false,
            receiver_fps: 0,
            requested_codec: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActiveEncoding {
    #[serde(default)]
    pub preferred_gpu: Option<crate::media::selection::GpuId>,
    #[serde(default)]
    pub preferred_codec: Option<farwing_protocol::session::Codec>,
    #[serde(default)]
    pub selection: crate::media::selection::SelectionReason,
    pub backend: format::Backend,
    pub adapter: u64,
    pub format: format::Format,
    pub size: (u32, u32),
    pub fps: u32,
    pub target_bps: u32,
}
