//! UU device_capability intersection and ordinary-viewer selection.
//!
//! Contract evidence: docs/official-440-controller-route.md.
//! Capability quality numbers are NOT CaptureSetting protobuf quality numbers.

use serde::{Deserialize, Serialize};

// UU SDK VideoCodec::AV1. Application CaptureSetting's use of this value is
// enabled only for two AV1-capable peers; older peers still negotiate 1/2.
pub(crate) const AV1_CODEC_ID: i32 = 5;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct CodecCapability {
    pub video_codec: i32,
    pub width: i32,
    pub height: i32,
    pub chroma_sampling: u8,
    pub bit_depth: u8,
    pub codec_impl: i32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct DisplayCapability {
    pub id: i32,
    pub fps: u32,
    #[serde(rename = "type")]
    pub kind: i32,
    pub hdr: i32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct DeviceCapability {
    #[serde(
        default,
        rename = "openuuyc_preferred_codec",
        skip_serializing_if = "Option::is_none"
    )]
    pub preferred_codec: Option<i32>,
    /// Decoder AND presentation support SDR10 independently from HDR.
    /// Older receivers advertised ten-bit decode but rendered it as PQ.
    pub openuuyc_sdr_10bit: bool,
    /// The receiver presents AV1 at a declared visible size. AV1 has no
    /// cropping syntax, and encoders limited to aligned pictures (AMD VCN4)
    /// pad instead; older receivers would show that padding.
    pub openuuyc_av1_visible_size: bool,
    pub ice_id: String,
    pub display_info: Vec<DisplayCapability>,
    pub video_codec_capability: Vec<CodecCapability>,
}

pub(crate) const QUALITY_DIMENSIONS: [(i32, i32); 4] =
    [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct FrameQualityCapability {
    pub video_codec: i32,
    pub chroma_sampling: u8,
    pub bit_depth: u8,
    pub max_width: i32,
    pub max_height: i32,
    pub max_frame_quality: i32,
    pub result: i32,
}

impl FrameQualityCapability {
    fn valid(self) -> bool {
        self.has_dimensions() && self.result == 0
    }

    fn has_dimensions(self) -> bool {
        self.max_width != 0 && self.max_height != 0
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct DualCapability {
    #[serde(skip)]
    pub preferred_codec: Option<i32>,
    pub remote_display_info: Vec<DisplayCapability>,
    pub local_display_info: Vec<DisplayCapability>,
    pub frame_quality_capability: Vec<FrameQualityCapability>,
    #[serde(skip)]
    preferred_hardware: Vec<FrameQualityCapability>,
    /// Both sides' raw rows, kept to explain a quality limit to the user.
    #[serde(skip)]
    local_codecs: Vec<CodecCapability>,
    #[serde(skip)]
    remote_codecs: Vec<CodecCapability>,
    /// The host is OpenUUYC: every release advertising SDR10 also takes
    /// native touch from a desktop controller.
    #[serde(skip)]
    #[cfg_attr(
        windows,
        allow(dead_code, reason = "Checked by Linux touch forwarding and tests.")
    )]
    pub openuuyc_host: bool,
}

impl DualCapability {
    pub(crate) fn negotiate(local: &DeviceCapability, remote: DeviceCapability) -> Self {
        let mut rows = Vec::with_capacity(8);
        let mut preferred_hardware = Vec::new();
        for video_codec in [1, 2, AV1_CODEC_ID] {
            if video_codec == AV1_CODEC_ID
                && (!local
                    .video_codec_capability
                    .iter()
                    .any(|c| c.video_codec == AV1_CODEC_ID)
                    || !remote
                        .video_codec_capability
                        .iter()
                        .any(|c| c.video_codec == AV1_CODEC_ID))
            {
                continue;
            }
            for chroma_sampling in [1, 3] {
                for bit_depth in [8, 10] {
                    let matches_format = |cap: &CodecCapability, native_only: bool| {
                        (cap.video_codec, cap.chroma_sampling, cap.bit_depth)
                            == (video_codec, chroma_sampling, bit_depth)
                            && (!native_only || !matches!(cap.codec_impl, 5 | 37))
                    };
                    let has_encoder = remote
                        .video_codec_capability
                        .iter()
                        .any(|cap| matches_format(cap, false));
                    let has_decoder = local
                        .video_codec_capability
                        .iter()
                        .any(|cap| matches_format(cap, false));
                    let best_tier = |native_only: bool| {
                        QUALITY_DIMENSIONS.iter().rposition(|&(width, height)| {
                            remote.video_codec_capability.iter().any(|cap| {
                                matches_format(cap, native_only)
                                    && cap.width >= width
                                    && cap.height >= height
                            }) && local.video_codec_capability.iter().any(|cap| {
                                matches_format(cap, native_only)
                                    && cap.width >= width
                                    && cap.height >= height
                            })
                        })
                    };
                    let (quality, result) = match (has_encoder, has_decoder) {
                        (true, true) => match best_tier(false) {
                            Some(index) => (index as i32 + 1, 0),
                            None => (-1, -3),
                        },
                        (true, false) => (-1, -1),
                        (false, true) => (-1, -2),
                        (false, false) => (-1, -3),
                    };
                    // 9ABEF0 emits the nominal tier, not the raw intersection.
                    // Failed rows have dimensions too; result must be checked.
                    let (max_width, max_height) = if quality > 0 {
                        QUALITY_DIMENSIONS[(quality - 1) as usize]
                    } else {
                        QUALITY_DIMENSIONS[1]
                    };
                    // Implementation 5 is the software encoder and 37 the
                    // software decoder. Keep this local preference out of UU's
                    // serialized capability contract.
                    if let Some(tier) = best_tier(true) {
                        let (max_width, max_height) = QUALITY_DIMENSIONS[tier];
                        preferred_hardware.push(FrameQualityCapability {
                            video_codec,
                            chroma_sampling,
                            bit_depth,
                            max_width,
                            max_height,
                            max_frame_quality: tier as i32 + 1,
                            result: 0,
                        });
                    }
                    rows.push(FrameQualityCapability {
                        video_codec,
                        chroma_sampling,
                        bit_depth,
                        max_width,
                        max_height,
                        max_frame_quality: quality,
                        result,
                    });
                }
            }
        }
        Self {
            openuuyc_host: remote.openuuyc_sdr_10bit,
            preferred_codec: local
                .preferred_codec
                .filter(|c| matches!(c, 1 | 2 | 5))
                .or(remote.preferred_codec.filter(|c| matches!(c, 1 | 2 | 5))),
            remote_display_info: remote.display_info,
            local_display_info: local.display_info.clone(),
            frame_quality_capability: rows,
            preferred_hardware,
            local_codecs: local.video_codec_capability.clone(),
            remote_codecs: remote.video_codec_capability,
        }
    }

    /// Whether this side (`local` = the decoder here, otherwise the peer's
    /// encoder) offers the colour format in hardware. Software rows
    /// (implementation 5 encodes, 37 decodes) stop at 1080p.
    pub(crate) fn hardware(&self, local: bool, chroma: u8, hdr: bool) -> bool {
        let caps = if local {
            &self.local_codecs
        } else {
            &self.remote_codecs
        };
        caps.iter().any(|cap| {
            cap.chroma_sampling == chroma
                && (cap.bit_depth >= 10) == hdr
                && !matches!(cap.codec_impl, 5 | 37)
        })
    }

    pub(crate) fn exact(
        &self,
        codec: i32,
        chroma: u8,
        hdr: bool,
    ) -> Option<FrameQualityCapability> {
        self.frame_quality_capability
            .iter()
            .rev()
            .copied()
            .find(|row| {
                row.video_codec == codec
                    && row.chroma_sampling == chroma
                    && (row.bit_depth >= 10) == hdr
            })
    }

    pub(crate) fn select(&self, chroma: u8, hdr: bool, quality: i32) -> FrameQualityCapability {
        let minimum = if matches!(quality, 0 | 5) { 0 } else { quality };
        let h264 = self.exact(1, chroma, hdr);
        let h265 = self.exact(2, chroma, hdr);
        let av1 = self.exact(AV1_CODEC_ID, chroma, hdr);
        let mut order = [AV1_CODEC_ID, 2, 1];
        order.sort_by_key(|codec| Some(*codec) != self.preferred_codec);
        for codec in order {
            if let Some(row) = self.preferred_hardware.iter().copied().find(|r| {
                r.video_codec == codec
                    && r.chroma_sampling == chroma
                    && (r.bit_depth >= 10) == hdr
                    && r.max_frame_quality >= minimum
                    && self
                        .exact(codec, chroma, hdr)
                        .is_some_and(|current| current.valid())
            }) {
                return row;
            }
        }
        for row in order
            .into_iter()
            .filter_map(|codec| self.exact(codec, chroma, hdr))
        {
            if row.valid() && row.max_frame_quality >= minimum {
                return row;
            }
        }
        [av1, h265, h264]
            .into_iter()
            .flatten()
            .filter(|r| r.valid())
            .max_by_key(|r| {
                (
                    r.max_frame_quality,
                    match r.video_codec {
                        5 => 3,
                        2 => 2,
                        _ => 1,
                    },
                )
            })
            .or_else(|| {
                [av1, h265, h264]
                    .into_iter()
                    .flatten()
                    .find(|r| r.has_dimensions())
            })
            .unwrap_or(FrameQualityCapability {
                video_codec: 2,
                chroma_sampling: 1,
                bit_depth: 8,
                max_width: 0,
                max_height: 0,
                max_frame_quality: 0,
                result: -3,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(width: i32, height: i32, chroma_sampling: u8, codec_impl: i32) -> CodecCapability {
        CodecCapability {
            video_codec: 1,
            width,
            height,
            chroma_sampling,
            bit_depth: 8,
            codec_impl,
        }
    }

    fn device(rows: Vec<CodecCapability>) -> DeviceCapability {
        DeviceCapability {
            video_codec_capability: rows,
            ..Default::default()
        }
    }

    #[test]
    fn software_decoder_explains_the_1080p_ceiling() {
        let local = device(vec![row(1920, 1080, 1, 37), row(1920, 1080, 3, 37)]);
        let remote = device(vec![row(3840, 2160, 1, 0), row(3840, 2160, 3, 0)]);
        let dual = DualCapability::negotiate(&local, remote);
        let selected = dual.select(1, false, 3);
        assert_eq!((selected.result, selected.max_frame_quality), (0, 2));
        assert!(!dual.hardware(true, 1, false));
        assert!(dual.hardware(false, 1, false));
    }

    #[test]
    fn hardware_decoder_reaches_the_encoder_limit() {
        let local = device(vec![row(3840, 2160, 1, 32), row(1920, 1080, 3, 37)]);
        let remote = device(vec![row(3840, 2160, 1, 0), row(3840, 2160, 3, 0)]);
        let dual = DualCapability::negotiate(&local, remote);
        assert_eq!(dual.select(1, false, 3).max_frame_quality, 4);
        assert!(dual.hardware(true, 1, false));
        assert!(!dual.hardware(true, 3, false));
    }

    fn cap(width: i32, height: i32) -> CodecCapability {
        CodecCapability {
            video_codec: 2,
            width,
            height,
            chroma_sampling: 1,
            bit_depth: 8,
            codec_impl: 1,
        }
    }

    #[test]
    fn negotiates_dimensions_componentwise_not_lexicographically() {
        let remote = DeviceCapability {
            video_codec_capability: vec![cap(3840, 1080)],
            ..Default::default()
        };
        let local = DeviceCapability {
            video_codec_capability: vec![cap(3840, 2160)],
            ..Default::default()
        };
        let dual = DualCapability::negotiate(&local, remote);
        let selected = dual.select(1, false, 0);
        assert_eq!(selected.result, 0);
        assert_eq!(selected.max_frame_quality, 2);
        assert_eq!((selected.max_width, selected.max_height), (1920, 1080));

        let remote_wide = DeviceCapability {
            video_codec_capability: vec![cap(1920, 1080)],
            ..Default::default()
        };
        let local_short = DeviceCapability {
            video_codec_capability: vec![cap(2560, 720)],
            ..Default::default()
        };
        let dual = DualCapability::negotiate(&local_short, remote_wide);
        let selected = dual.select(1, false, 0);
        assert_eq!(selected.result, 0);
        assert_eq!(selected.max_frame_quality, 1);
        assert_eq!((selected.max_width, selected.max_height), (1280, 720));
    }
}
