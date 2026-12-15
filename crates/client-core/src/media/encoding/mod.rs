//! Sending formats are negotiated independently from the SDP codec family.
use crate::media::video_color::{HdrMetadata, VideoColorSpace};

pub use farwing_net::send::{Codec, Format, FrameTiming};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Sdr,
    Hdr,
    /// The desktop's pixels as they are: G, B and R in the Y, U and V planes
    /// of a 4:4:4 picture (matrix_coefficients 0, full range). Only the
    /// lossless stream uses it, and it encodes losslessly.
    Rgb,
}
impl Color {
    pub fn is_hdr(self) -> bool {
        self == Self::Hdr
    }
    /// The lossless stream (`Rgb`).
    pub fn is_lossless(self) -> bool {
        self == Self::Rgb
    }
    pub fn space(self, metadata: Option<HdrMetadata>) -> VideoColorSpace {
        if self == Self::Rgb {
            VideoColorSpace {
                primaries: 1,
                transfer: 13,
                matrix: 0,
                range: 2,
                hdr_metadata: None,
            }
        } else if self == Self::Hdr {
            VideoColorSpace {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                range: 2,
                hdr_metadata: metadata,
            }
        } else {
            VideoColorSpace {
                primaries: 6,
                transfer: 4,
                matrix: 6,
                range: 1,
                hdr_metadata: None,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Backend {
    Nvidia,
    Amd,
    Intel,
    Software,
}
impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA NVENC",
            Self::Amd => "AMD AMF",
            Self::Intel => "INTEL QSV",
            Self::Software => "Farwing Rust",
        }
    }
    pub fn accepts(self, format: Format) -> bool {
        if !format.valid() {
            return false;
        }
        // NVENC and AMF expose Main profile in the current APIs. oneVPL has
        // High profile, but only a successful Query/Init and real output probe
        // can establish support on the selected Intel device.
        if format.codec == Codec::Av1
            && format.chroma == 3
            && matches!(self, Self::Nvidia | Self::Amd)
        {
            return false;
        }
        match self {
            // HEVC 44410 uses same-GPU planar CUDA input; AVC10 has no consumer.
            Self::Nvidia => !(format.depth == 10 && format.codec == Codec::H264),
            Self::Software => format.software().can_encode(),
            Self::Amd | Self::Intel => true,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Capability {
    pub adapter: u64,
    pub backend: Backend,
    pub format: Format,
    pub maximum: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QualityTarget {
    /// Selected quality/custom ceiling, independent of congestion feedback.
    pub bitrate: u32,
    /// Negotiated frame-rate limit, not the observed input frame rate.
    pub fps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    pub target: u32,
    pub peak: u32,
    pub fps: u32,
    /// The picture's size class; a change restarts at a keyframe.
    pub tier: crate::media::geometry::Tier,
    pub quality_target: QualityTarget,
    /// Cinema mode: a rate-control window of about a second lets busy
    /// scenes borrow bits from quiet ones, at the cost of latency.
    pub smooth: bool,
}

pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub timestamp_100ns: i64,
    pub is_new: bool,
    pub timing: Option<FrameTiming>,
    pub format: Format,
    pub color: crate::media::video_color::VideoColorSpace,
    /// Frame identity for `frame-meta`; set by the capture thread, not the
    /// encoder backend.
    pub meta: Option<crate::media::frame_meta::FrameMeta>,
    /// Long-term references as the backend actually coded them.
    pub ltr: LtrOutput,
}

impl From<Encoded> for farwing_net::send::VideoFrame {
    fn from(frame: Encoded) -> Self {
        Self {
            data: frame.data,
            keyframe: frame.keyframe,
            timestamp_100ns: frame.timestamp_100ns,
            is_new: frame.is_new,
            timing: frame.timing,
            format: frame.format,
            color: frame.color,
            meta: frame.meta,
        }
    }
}

/// What one frame should do with references
/// (`docs/protocol/rfi-ltr-brief.md` §6.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameControl {
    pub keyframe: bool,
    /// Keep this frame as long-term reference `slot`.
    pub mark_ltr: Option<u8>,
    /// Predict this frame only from long-term reference `slot`.
    pub use_ltr: Option<u8>,
}

/// Long-term references of a coded frame, as reported by the encoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LtrOutput {
    pub marked: Option<u8>,
    pub used: Option<u8>,
}

pub mod plan;
pub mod rate;
