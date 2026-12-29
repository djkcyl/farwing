mod linux;

pub(crate) use linux::{
    CpuVideoFrame as RenderSurface, NativeVideoDecoder, PlaybackTarget,
    codec_preferences, detect_native_decoder_support,
};

pub(crate) use crate::desktop::media::decoder_output::{DecodedBatch, DecodedFrame, DecoderOutputIssue, Picture};
