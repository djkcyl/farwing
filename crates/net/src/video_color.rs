//! RTP color-space extension, mastering metadata and receive history.

pub(crate) use farwing_rtc_wire::COLOR_SPACE_URI;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoColorSpace {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub range: u8,
    pub hdr_metadata: Option<HdrMetadata>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HdrMetadata {
    pub max_luminance: u16,
    pub min_luminance: u16,
    pub chromaticity: [u16; 8],
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
}

impl VideoColorSpace {
    pub(crate) fn parse(payload: &[u8]) -> Option<Self> {
        if !matches!(payload.len(), 4 | 28) {
            return None;
        }
        let [primaries, transfer, matrix, flags] = payload[..4].try_into().ok()?;
        // Native setters reject undefined H.273 IDs. Reserved flag bits are
        // ignored, but each two-bit chroma-siting value must be 0, 1 or 2.
        if !matches!(primaries, 1 | 2 | 4..=12 | 22)
            || !matches!(transfer, 1 | 2 | 4..=18)
            || !matches!(matrix, 0..=2 | 4..=14)
            || (flags & 3) == 3
            || ((flags >> 2) & 3) == 3
        {
            return None;
        }
        let hdr_metadata = if payload.len() == 28 {
            // Validate the optional mastering metadata as the native parser
            // does. Keep it with the frame for HDR/SDR output selection.
            let word = |index| u16::from_be_bytes([payload[index], payload[index + 1]]);
            if word(4) > 20_000
                || word(6) > 50_000
                || (8..24).step_by(2).any(|index| word(index) > 50_000)
                || word(24) > 20_000
                || word(26) > 20_000
            {
                return None;
            }
            Some(HdrMetadata {
                max_luminance: word(4),
                min_luminance: word(6),
                chromaticity: std::array::from_fn(|index| word(8 + index * 2)),
                max_content_light_level: word(24),
                max_frame_average_light_level: word(26),
            })
        } else {
            None
        };
        Some(Self {
            primaries,
            transfer,
            matrix,
            range: (flags >> 4) & 3,
            hdr_metadata,
        })
    }
}

#[derive(Default)]
pub(crate) struct VideoColorHistory {
    last: Option<VideoColorSpace>,
}

impl VideoColorHistory {
    /// Only the frame's last packet carries color. A valid extension replaces
    /// the cache; a keyframe without one clears it; deltas inherit it.
    pub(crate) fn receive(
        &mut self,
        last_packet: bool,
        keyframe: bool,
        extension: Option<&[u8]>,
    ) -> Option<VideoColorSpace> {
        if !last_packet {
            return None;
        }
        let parsed = extension.and_then(VideoColorSpace::parse);
        if parsed.is_some() || keyframe {
            if self.last != parsed {
                tracing::debug!(previous = ?self.last, current = ?parsed, keyframe, "received video color-space change");
            }
            self.last = parsed;
        }
        self.last
    }
}
