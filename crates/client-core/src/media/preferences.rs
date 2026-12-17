//! Connection defaults stored at the location selected by the application.
use super::ConnectionMediaOptions;
use anyhow::{Context, Result};
use std::path::Path;

pub fn load_from(path: &Path) -> Result<ConnectionMediaOptions> {
    Ok(crate::storage::read(path)
        .context(crate::i18n::t().session.media_settings_read_failed)?
        .unwrap_or_else(|| ConnectionMediaOptions {
            #[cfg(target_os = "linux")]
            frame_rate: super::FrameRateChoice::Fps30,
            ..Default::default()
        }))
}

pub fn save_to(path: &Path, options: ConnectionMediaOptions) -> Result<()> {
    options.validate()?;
    crate::storage::write(path, &options)
        .context(crate::i18n::t().session.media_settings_save_failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{CodecPreference, FrameRateChoice, selection::ProcessingMode};

    #[test]
    fn persist_defaults_without_session_flags_and_keep_valid_file_on_error() {
        let path =
            std::env::temp_dir().join(format!("farwing-media-{}.json", uuid::Uuid::new_v4()));
        let initial = load_from(&path).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(initial.frame_rate, FrameRateChoice::Fps30);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(initial, ConnectionMediaOptions::default());
        let saved = ConnectionMediaOptions {
            frame_rate: FrameRateChoice::Fps90,
            codec: CodecPreference::H265,
            ..Default::default()
        };
        save_to(
            &path,
            ConnectionMediaOptions {
                audio_only: true,
                camera_only: true,
                muted: true,
                ..saved
            },
        )
        .unwrap();
        let mut invalid = saved;
        invalid.decoder.mode = ProcessingMode::Software;
        assert!(save_to(&path, invalid).is_err());
        assert_eq!(load_from(&path).unwrap(), saved);
        crate::storage::remove(&path).unwrap();
    }
}
