//! Local encoder constraints applied once when admitting a new connection.
use super::format::{Backend, Capability, Codec};
use crate::i18n::t;
use serde::{Deserialize, Serialize};

pub use crate::media::selection::ProcessingMode as EncoderMode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderCodec {
    #[default]
    Automatic,
    H264,
    H265,
    Av1,
}
impl EncoderCodec {
    pub const ALL: [Self; 4] = [Self::Automatic, Self::Av1, Self::H265, Self::H264];
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => t().features.host_codec_automatic,
            Self::H264 => t().features.host_codec_h264_only,
            Self::H265 => t().features.host_codec_h265_only,
            Self::Av1 => t().features.host_codec_av1_only,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodingSettings {
    pub mode: EncoderMode,
    pub codec: EncoderCodec,
    #[serde(default)]
    pub preferred_codec: crate::media::CodecPreference,
    #[serde(default)]
    pub gpu: Option<crate::media::selection::GpuId>,
    /// Process-wide host GPU High instead of the default Realtime policy.
    #[serde(default)]
    pub gpu_compatibility: bool,
}
impl EncodingSettings {
    pub fn accepts(self, capability: &Capability, only: Option<Backend>) -> bool {
        let software = capability.backend == Backend::Software;
        if only.is_some_and(|only| only != capability.backend) {
            return false;
        }
        (match self.mode {
            EncoderMode::Automatic => true,
            EncoderMode::Hardware => !software,
            EncoderMode::Software => software,
        }) && match self.codec {
            EncoderCodec::Automatic => true,
            EncoderCodec::H264 => capability.format.codec == Codec::H264,
            EncoderCodec::H265 => capability.format.codec == Codec::H265,
            EncoderCodec::Av1 => capability.format.codec == Codec::Av1,
        }
    }
    pub fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.preferred_codec.restricted(),
            "{}",
            t().features.host_preferred_codec_restricted
        );
        anyhow::ensure!(
            self.mode != EncoderMode::Software
                || matches!(self.codec, EncoderCodec::Automatic | EncoderCodec::H264),
            "{}",
            t().features.host_software_h264_only
        );
        Ok(())
    }
    pub fn select(
        self,
        capabilities: &[Capability],
        only: Option<Backend>,
    ) -> anyhow::Result<Vec<Capability>> {
        self.validate()?;
        let selected: Vec<_> = capabilities
            .iter()
            .filter(|capability| self.accepts(capability, only))
            .cloned()
            .collect();
        anyhow::ensure!(
            !selected.is_empty(),
            "{}",
            t().features.host_no_matching_encoder
        );
        Ok(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoding::Format;

    #[test]
    fn backend_filter_cannot_override_the_requested_mode() {
        let capabilities = [Backend::Intel, Backend::Software].map(|backend| Capability {
            adapter: 1,
            backend,
            format: Format::AVC,
            maximum: (1920, 1080),
        });
        let settings = EncodingSettings::default();
        assert_eq!(settings.select(&capabilities, None).unwrap().len(), 2);
        let selected = settings
            .select(&capabilities, Some(Backend::Software))
            .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].backend, Backend::Software);
        let hardware = EncodingSettings {
            mode: EncoderMode::Hardware,
            ..settings
        };
        assert!(
            hardware
                .select(&capabilities, Some(Backend::Software))
                .is_err()
        );
    }
}
