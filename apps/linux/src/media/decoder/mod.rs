mod linux;

pub(crate) use linux::{
    CpuVideoFrame as RenderSurface, NativeVideoDecoder, PlaybackTarget,
    codec_preferences, detect_native_decoder_support,
};

#[path = "../../../../desktop/media/decoder_output.rs"]
mod output;
pub(crate) use output::{DecodedBatch, DecodedFrame, DecoderOutputIssue, Picture};
