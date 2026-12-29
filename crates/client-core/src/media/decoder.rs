//! Candidate order, advertised formats and decoder replacement policy.
use super::selection::ProcessingMode;
use super::video_format::VideoFormatSignature;
use super::{ConnectionMediaProfile, VideoCodec};
use anyhow::{Result, bail};
use farwing_protocol::session::Decoder;

pub mod pool;
pub mod stream;

/// Local implementation choices, never serialized as invented decoder IDs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecoderCandidate {
    Hardware { adapter: u64 },
    Software,
}

impl DecoderCandidate {
    pub fn preferred(
        codec: VideoCodec,
        mode: ProcessingMode,
        adapters: impl IntoIterator<Item = u64>,
        preferred_gpu: Option<u64>,
    ) -> Vec<Self> {
        let mut candidates = Vec::new();
        if mode.hardware() {
            for adapter in adapters {
                let candidate = Self::Hardware { adapter };
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
            if let Some(adapter) = preferred_gpu {
                candidates.sort_by_key(|candidate| *candidate != Self::Hardware { adapter });
            }
        }
        if mode.software() && matches!(codec, VideoCodec::H264 | VideoCodec::Av1) {
            candidates.push(Self::Software);
        }
        candidates
    }
}

/// Preserve native probe order, followed by the software fallback formats.
pub fn advertised(
    profile: ConnectionMediaProfile,
    hardware: &[(VideoCodec, Decoder)],
    software_av1: &[Decoder],
) -> Result<Vec<Decoder>> {
    let mode = profile.decoder.mode;
    let mut capabilities = Vec::new();
    if mode.hardware() {
        capabilities.extend(
            hardware
                .iter()
                .filter(|(codec, _)| profile.codec.accepts(*codec))
                .map(|(_, capability)| capability.clone()),
        );
    }
    if mode.software() && profile.codec.accepts(VideoCodec::H264) {
        // Advertising this ceiling still allows larger pictures on hardware fallback.
        for chroma444 in [false, true] {
            capabilities.push(Decoder {
                codec: farwing_protocol::session::Codec::H264,
                chroma444,
                bit10: false,
                width: 1920,
                height: 1080,
                hardware: false,
                av1_visible_size: true,
            });
        }
    }
    if mode.software() && profile.codec.accepts(VideoCodec::Av1) {
        capabilities.extend_from_slice(software_av1);
    }
    if capabilities.is_empty() {
        bail!("no decoder supports the selected codec and decoding mode");
    }
    Ok(capabilities)
}

pub fn supports(kind: DecoderCandidate, codec: VideoCodec, format: VideoFormatSignature) -> bool {
    match kind {
        DecoderCandidate::Hardware { .. } => {
            (format.chroma_format_idc == 1
                || matches!(codec, VideoCodec::H265 | VideoCodec::Av1)
                    && format.chroma_format_idc == 3)
                && format.bit_depth_luma == format.bit_depth_chroma
                && (format.bit_depth_luma == 8
                    || matches!(codec, VideoCodec::H265 | VideoCodec::Av1)
                        && format.bit_depth_luma == 10)
        }
        DecoderCandidate::Software => {
            farwing_codec::Format {
                codec,
                chroma: format.chroma_format_idc,
                depth: format.bit_depth_luma,
            }
            .can_decode()
                && format.bit_depth_luma == format.bit_depth_chroma
        }
    }
}

pub fn same_configuration(a: VideoFormatSignature, b: VideoFormatSignature) -> bool {
    a.chroma_format_idc == b.chroma_format_idc
        && a.bit_depth_luma == b.bit_depth_luma
        && a.coded_width == b.coded_width
        && a.coded_height == b.coded_height
        && a.visible_width == b.visible_width
        && a.visible_height == b.visible_height
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_only_advertises_the_h264_ceiling_and_probed_av1() {
        use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};

        let mut profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap();
        profile.decoder.mode = ProcessingMode::Software;
        let av1 = Decoder {
            codec: farwing_protocol::session::Codec::Av1,
            chroma444: false,
            bit10: true,
            width: 1280,
            height: 720,
            hardware: false,
            av1_visible_size: true,
        };
        let hardware = Decoder {
            hardware: true,
            ..av1.clone()
        };
        let offer = advertised(profile, &[(VideoCodec::Av1, hardware)], &[av1]).unwrap();
        assert_eq!(offer.len(), 3);
        assert!(offer.iter().all(|item| !item.hardware));
        assert_eq!((offer[0].width, offer[0].height), (1920, 1080));
        assert!(!offer[0].chroma444 && offer[1].chroma444);
        assert_eq!(offer[2].codec, farwing_protocol::session::Codec::Av1);
        assert!(offer[2].bit10);
    }

    #[test]
    fn gpu_order_is_stable_and_software_is_codec_specific() {
        use DecoderCandidate::{Hardware, Software};
        let adapters = [12, 14, 12, 15];
        let candidates = DecoderCandidate::preferred(
            VideoCodec::H264,
            ProcessingMode::Automatic,
            adapters,
            Some(14),
        );
        assert_eq!(
            candidates,
            [
                Hardware { adapter: 14 },
                Hardware { adapter: 12 },
                Hardware { adapter: 15 },
                Software
            ]
        );
        assert!(
            DecoderCandidate::preferred(VideoCodec::H265, ProcessingMode::Software, adapters, None)
                .is_empty()
        );
    }
}
