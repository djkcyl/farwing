//! Persistent defaults for this profile's controller; no account secrets.
use super::ConnectionMediaOptions;
#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;

fn path() -> Result<std::path::PathBuf> {
    let directory = crate::product::local_data_dir();
    #[cfg(windows)]
    let directory = directory.context("LOCALAPPDATA unavailable");
    Ok(directory?.join("media-preferences.json"))
}
/// When the settings file last changed (`None`: no file).
pub(crate) fn modified() -> Option<std::time::SystemTime> {
    std::fs::metadata(path().ok()?).ok()?.modified().ok()
}

pub fn load() -> Result<ConnectionMediaOptions> {
    farwing_client_core::media::preferences::load_from(&path()?)
}

pub(crate) fn save(options: ConnectionMediaOptions) -> Result<()> {
    farwing_client_core::media::preferences::save_to(&path()?, options)
}
