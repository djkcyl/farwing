//! Decode-return categories consumed atomically by the receive-stream owner.
//! UU: CF8240 / CF87B0 -> 4F6CDE -> 1E7170 / 1E82FE.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VideoDecodeResult {
    Decoded,
    /// Official WebRTC `WEBRTC_VIDEO_CODEC_OK_REQUEST_KEYFRAME (4)`: the frame
    /// was accepted/decoded, and the decoder asks the sender for a keyframe.
    DecodedRequestKeyframe,
    /// The frame was NOT decoded and the decoder requires a keyframe to resume.
    RequestKeyframe,
    Error,
    InvalidInput,
    Uninitialized,
    Fallback,
}

impl VideoDecodeResult {
    pub(crate) const fn accepted(self) -> bool {
        matches!(self, Self::Decoded | Self::DecodedRequestKeyframe)
    }

    pub(crate) const fn counts_towards_fallback(self, keyframe: bool) -> bool {
        !matches!(
            self,
            Self::Decoded | Self::DecodedRequestKeyframe | Self::Fallback
        ) && (keyframe || matches!(self, Self::Error | Self::Uninitialized))
    }

    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        use crate::media::decode_api::DecodeError;
        match error.downcast_ref::<DecodeError>() {
            Some(DecodeError::Unsupported | DecodeError::HardwareFailure) => Self::Fallback,
            Some(DecodeError::NeedKeyframe) => Self::RequestKeyframe,
            Some(DecodeError::Closed | DecodeError::NoBackend) => Self::Uninitialized,
            Some(DecodeError::InvalidInput) => Self::InvalidInput,
            _ => Self::Error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_keyframe_is_not_accepted_while_decoded_request_keyframe_is() {
        assert!(VideoDecodeResult::Decoded.accepted());
        assert!(VideoDecodeResult::DecodedRequestKeyframe.accepted());
        assert!(!VideoDecodeResult::RequestKeyframe.accepted());
        assert!(!VideoDecodeResult::Error.accepted());
        assert!(!VideoDecodeResult::Fallback.accepted());

        // Missing-ref P-frame NeedKeyframe does not count toward decoder fallback,
        // whereas keyframe failure does.
        assert!(!VideoDecodeResult::RequestKeyframe.counts_towards_fallback(false));
        assert!(VideoDecodeResult::RequestKeyframe.counts_towards_fallback(true));
        assert!(!VideoDecodeResult::DecodedRequestKeyframe.counts_towards_fallback(true));
    }
}
