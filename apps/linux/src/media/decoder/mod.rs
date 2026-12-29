mod linux;

pub(crate) use linux::{
    CpuVideoFrame as RenderSurface, DecoderCandidate, NativeVideoDecoder, PlaybackTarget,
    codec_preferences, detect_native_decoder_support, preferred_candidates, supports,
};

#[path = "../../../../desktop/media/decoder_output.rs"]
mod output;
pub(crate) use output::{DecodedBatch, DecodedFrame, DecoderOutputIssue, Picture};
