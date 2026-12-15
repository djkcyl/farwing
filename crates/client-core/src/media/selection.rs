//! Local implementation preferences. Capabilities and hard limits remain separate.
use serde::{Deserialize, Serialize};
#[cfg(feature = "publish")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn candidate_rank(
    size: (u32, u32),
    hardware: bool,
    format_matches: bool,
    fps: u32,
    adapter: u64,
    preferred: Option<u64>,
    source: u64,
    codec: crate::media::encoding::Codec,
    depth: u8,
) -> (u64, bool, bool, u32, bool, bool, u8, u8) {
    (
        u64::from(size.0) * u64::from(size.1),
        hardware,
        format_matches,
        fps,
        Some(adapter) == preferred,
        adapter == source,
        match codec {
            crate::media::encoding::Codec::Av1 => 3,
            crate::media::encoding::Codec::H265 => 2,
            crate::media::encoding::Codec::H264 => 1,
        },
        depth,
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectionReason {
    #[default]
    Automatic,
    Preferred,
    MissingGpu,
    GpuFormat,
    CodecFormat,
    FailedCandidate,
}
impl SelectionReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => crate::i18n::t().session.selection_automatic,
            Self::Preferred => crate::i18n::t().session.selection_preferred,
            Self::MissingGpu => crate::i18n::t().session.selection_missing_gpu,
            Self::GpuFormat => crate::i18n::t().session.selection_gpu_format,
            Self::CodecFormat => crate::i18n::t().session.selection_codec_format,
            Self::FailedCandidate => crate::i18n::t().session.selection_failed_candidate,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GpuId {
    pub vendor: u32,
    pub device: u32,
    pub subsystem: u32,
    pub revision: u32,
    pub location: [u32; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessingMode {
    #[default]
    Automatic,
    Hardware,
    Software,
}
impl ProcessingMode {
    pub const ALL: [Self; 3] = [Self::Automatic, Self::Hardware, Self::Software];
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => crate::i18n::t().session.processing_automatic,
            Self::Hardware => crate::i18n::t().session.processing_hardware,
            Self::Software => crate::i18n::t().session.processing_software,
        }
    }
    pub fn hardware(self) -> bool {
        self != Self::Software
    }
    pub fn software(self) -> bool {
        self != Self::Hardware
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecoderPreference {
    pub mode: ProcessingMode,
    pub gpu: Option<GpuId>,
}
impl DecoderPreference {
    pub fn from_hardware(hardware: bool) -> Self {
        Self {
            mode: if hardware {
                ProcessingMode::Automatic
            } else {
                ProcessingMode::Software
            },
            gpu: None,
        }
    }
}

/// Map a persistent preference only when the inventory identifies a single device.
pub fn resolve_gpu_from(
    id: GpuId,
    adapters: impl IntoIterator<Item = (Option<GpuId>, u64)>,
) -> Option<u64> {
    let matches: Vec<_> = adapters
        .into_iter()
        .filter_map(|(candidate, adapter)| (candidate == Some(id)).then_some(adapter))
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        tracing::warn!(
            ?id,
            matches = matches.len(),
            "preferred GPU unavailable or ambiguous; using automatic selection"
        );
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_unique_gpu_identity_resolves_to_an_adapter() {
        let id = GpuId {
            vendor: 1,
            device: 2,
            subsystem: 3,
            revision: 4,
            location: [0, 1, 0],
        };
        let other = GpuId {
            location: [0, 2, 0],
            ..id
        };
        assert_eq!(
            resolve_gpu_from(id, [(Some(other), 7), (Some(id), 9)]),
            Some(9)
        );
        assert_eq!(resolve_gpu_from(id, [(Some(other), 7), (None, 9)]), None);
        assert_eq!(resolve_gpu_from(id, [(Some(id), 7), (Some(id), 9)]), None);
    }
}
