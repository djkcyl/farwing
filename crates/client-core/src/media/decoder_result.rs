//! Map local decoder failures into receiver feedback and fallback decisions.

use crate::media::decode_api::DecodeError;
pub use farwing_net::video_receiver::VideoDecodeResult;

pub fn should_fallback(errors: &mut u32, result: VideoDecodeResult, keyframe: bool) -> bool {
    use VideoDecodeResult::*;
    if result == Decoded {
        *errors = 0;
    } else if result != Fallback && (keyframe || matches!(result, Error | Uninitialized)) {
        *errors = errors.saturating_add(1);
    }
    *errors >= 5 || result == Fallback
}

pub fn from_error(error: &anyhow::Error) -> VideoDecodeResult {
    match error.downcast_ref::<DecodeError>() {
        Some(DecodeError::Unsupported | DecodeError::HardwareFailure) => {
            VideoDecodeResult::Fallback
        }
        Some(DecodeError::NeedKeyframe) => VideoDecodeResult::RequestKeyframe,
        Some(DecodeError::Closed | DecodeError::NoBackend) => VideoDecodeResult::Uninitialized,
        Some(DecodeError::InvalidInput) => VideoDecodeResult::InvalidInput,
        _ => VideoDecodeResult::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::{VideoDecodeResult::*, should_fallback};

    #[test]
    fn fallback_counts_failed_keyframes_and_clears_on_decode() {
        let mut errors = 0;
        assert!(!should_fallback(&mut errors, RequestKeyframe, false));
        assert_eq!(errors, 0);
        assert!(!should_fallback(&mut errors, Error, false));
        assert!(!should_fallback(&mut errors, Decoded, true));
        for _ in 0..4 {
            assert!(!should_fallback(&mut errors, RequestKeyframe, true));
        }
        assert!(should_fallback(&mut errors, Error, false));
        assert!(should_fallback(&mut 0, Fallback, false));
    }
}
