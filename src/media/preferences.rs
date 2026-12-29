//! Persistent defaults for this Windows user's controller; no account secrets.
use super::ConnectionMediaOptions;
use anyhow::{Context, Result};
fn path() -> Result<std::path::PathBuf> {
    Ok(crate::product::local_data_dir()
        .context("LOCALAPPDATA unavailable")?
        .join("media-preferences.json"))
}
/// When the settings file last changed (`None`: no file).
pub(crate) fn modified() -> Option<std::time::SystemTime> {
    std::fs::metadata(path().ok()?).ok()?.modified().ok()
}

pub fn load() -> Result<ConnectionMediaOptions> {
    Ok(farwing_client_core::media::preferences::load_from(&path()?)?.unwrap_or_default())
}

pub(crate) fn save(options: ConnectionMediaOptions) -> Result<()> {
    farwing_client_core::media::preferences::save_to(&path()?, options)
}
