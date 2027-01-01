//! Persistent defaults for this user's controller; no account secrets.
use super::ConnectionMediaOptions;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

static FULLSCREEN_FLOATING_BALL: AtomicBool = AtomicBool::new(false);

pub(crate) fn fullscreen_floating_ball() -> bool {
    FULLSCREEN_FLOATING_BALL.load(Ordering::Acquire)
}

pub fn load() -> Result<ConnectionMediaOptions> {
    let options: ConnectionMediaOptions =
        crate::storage::load_section("media").context("读取编解码首选设置失败")?;
    FULLSCREEN_FLOATING_BALL.store(options.fullscreen_floating_ball, Ordering::Release);
    Ok(options)
}

pub(crate) fn save(options: ConnectionMediaOptions) -> Result<()> {
    options.validate()?;
    let options = ConnectionMediaOptions {
        audio_only: false,
        muted: false,
        ..options
    };
    crate::storage::save_section("media", &options).context("保存编解码首选设置失败")?;
    FULLSCREEN_FLOATING_BALL.store(options.fullscreen_floating_ball, Ordering::Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_ball_is_opt_in_and_survives_preference_round_trips() {
        let mut options: ConnectionMediaOptions =
            serde_json::from_slice(br#"{"frame_rate":"fps60"}"#).unwrap();
        assert!(!options.fullscreen_floating_ball);
        assert_eq!(options.frame_rate, crate::media::FrameRateChoice::Fps60);
        for enabled in [true, false] {
            options.fullscreen_floating_ball = enabled;
            let bytes = serde_json::to_vec(&options).unwrap();
            let decoded: ConnectionMediaOptions = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded, options);
        }
    }
}
