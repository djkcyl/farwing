#[cfg(windows)]
pub(crate) mod diagnostics;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use linux::{
    CpuVideoFrame as RenderSurface, DecoderCandidate, NativeVideoDecoder, PlaybackTarget,
    codec_preferences, detect_native_decoder_support, preferred_candidates,
    prepare_native_decoder_support, supports,
};
#[cfg(windows)]
pub(crate) use windows::{
    NativeVideoDecoder, PROBE_SIZES, PlaybackTarget, RenderSurface, detect_native_decoder_support,
    prepare_native_decoder_support, software_slot,
};
#[cfg(windows)]
pub(super) use windows::preferred_candidates;
#[cfg(windows)]
pub(super) use farwing_client_core::media::decoder::{DecoderCandidate, supports};

pub(crate) enum Picture {
    Surface(RenderSurface),
    Cpu(farwing_codec::decoder::Frame),
}

impl Picture {
    /// Match the presenter's readback: hash visible rows only, excluding padding and planar chroma.
    pub(crate) fn luma_hash(&self, width: u32, height: u32) -> Option<u64> {
        use std::hash::Hasher;
        let frame = match self {
            Self::Surface(surface) => return surface.luma_hash(width, height).ok(),
            Self::Cpu(frame) => frame,
        };
        let (stride, _) = frame.format.layout(frame.coded_width as usize, frame.coded_height as usize)?;
        let visible = width as usize * (stride / frame.coded_width as usize);
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        for line in frame.data.chunks_exact(stride).take(height as usize) {
            hash.write(&line[..visible]);
        }
        Some(hash.finish())
    }
}

pub(crate) struct DecodedFrame {
    pub pts: i64,
    pub width: u32,
    pub height: u32,
    pub picture: Picture,
    pub ready_at: std::time::Instant,
}

#[derive(Default)]
pub(crate) struct DecodedBatch {
    pub frames: Vec<DecodedFrame>,
    pub input_error: Option<anyhow::Error>,
    pub output_issues: Vec<DecoderOutputIssue>,
}

pub(crate) enum DecoderOutputIssue {
    Dropped(i64),
    Failed {
        token: Option<i64>,
        error: anyhow::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn cpu_picture_hash_ignores_padding_and_planar_chroma() {
        let hash = |data: [u8; 12]| {
            Picture::Cpu(farwing_codec::decoder::Frame {
                pts: 0,
                width: 2,
                height: 2,
                coded_width: 4,
                coded_height: 2,
                format: farwing_codec::PixelFormat::Nv12,
                data: Bytes::copy_from_slice(&data),
            })
            .luma_hash(2, 2)
            .unwrap()
        };
        let first = hash([1, 2, 0, 0, 3, 4, 0, 0, 0, 0, 0, 0]);
        assert_eq!(first, hash([1, 2, 7, 7, 3, 4, 7, 7, 5, 6, 7, 8]));
        assert_ne!(first, hash([1, 2, 0, 0, 3, 9, 0, 0, 0, 0, 0, 0]));
    }
}

