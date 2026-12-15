//! Camera and screen-sharing quality levels and rate limits.
use super::parameters::Bounds;
use crate::media::encoding::{QualityTarget, Rate};
use crate::media::geometry::Tier;

/// The camera: 720p30 at most 1.2 Mbps and 320×180 at 15 fps, 80 kbps.
pub const CAM_HI: (u32, u32, u32) = (1280, 720, 1_200_000);
pub const CAM_LO: (u32, u32, u32) = (320, 180, 80_000);
pub const CAM_HI_FPS: u32 = 30;
pub const CAM_LO_FPS: u32 = 15;
/// A share's 720p30 copy, encoded while someone watches it.
pub const SCREEN_720: (u32, u32, u32) = (1280, 720, 3_000_000);

/// A screen share's picture: 720p or 1080p at 30 or 60 frames per second
/// (`chat-design.md` §8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Quality {
    P720F30,
    P720F60,
    P1080F30,
    P1080F60,
}

impl Quality {
    pub const ALL: [Quality; 4] = [Self::P720F30, Self::P720F60, Self::P1080F30, Self::P1080F60];

    /// Size limit, frames per second and rate limit.
    pub fn shape(self) -> ((u32, u32), u32, u32) {
        match self {
            Self::P720F30 => ((1280, 720), 30, 3_000_000),
            Self::P720F60 => ((1280, 720), 60, 4_000_000),
            Self::P1080F30 => ((1920, 1080), 30, 4_000_000),
            Self::P1080F60 => ((1920, 1080), 60, 6_000_000),
        }
    }

    /// As the voice state names it (`720p30`…).
    pub fn name(self) -> &'static str {
        match self {
            Self::P720F30 => "720p30",
            Self::P720F60 => "720p60",
            Self::P1080F30 => "1080p30",
            Self::P1080F60 => "1080p60",
        }
    }
}

pub fn bounds(maximum: u32) -> Bounds {
    Bounds {
        reservation: (maximum / 4).min(1_000_000),
        maximum,
        initial: maximum / 2,
        probe: 0,
    }
}

pub fn rate(bps: u32, fps: u32, tier: Tier) -> Rate {
    Rate {
        target: bps,
        peak: bps + bps / 2,
        fps,
        tier,
        quality_target: QualityTarget { bitrate: bps, fps },
        smooth: false,
    }
}
