//! Resolve the server for the active profile before opening its settings.
use crate::platform::credentials::server_directory;
use anyhow::Result;
use farwing_client_core::account::server_changed::ServerUpdates;

pub use farwing_client_core::account::server::*;

const URL_ENV: &str = "FARWING_SERVER_URL";
const PIN_ENV: &str = "FARWING_SERVER_PIN";

pub(crate) const UPDATES: ServerUpdates = ServerUpdates {
    load: ServerConfig::load,
    save: ServerConfig::save,
    overridden: ServerConfig::overridden,
};

/// A process override takes precedence even when the profile directory
/// is unavailable.
pub trait ProfileServer: Sized {
    fn load() -> Result<Option<Self>>;
    fn require() -> Result<Self> {
        Self::load()?.ok_or_else(|| anyhow::Error::new(NoServer))
    }
    fn save(&self) -> Result<()>;
    fn clear() -> Result<()>;
    fn overridden() -> bool {
        std::env::var_os(URL_ENV).is_some()
    }
}

impl ProfileServer for ServerConfig {
    fn load() -> Result<Option<Self>> {
        if let Some(url) = std::env::var_os(URL_ENV) {
            let url = url.to_string_lossy().into_owned();
            let pin = std::env::var(PIN_ENV).ok();
            return Self::new(&url, pin.as_deref(), None).map(Some);
        }
        Self::load_from(&server_directory()?)
    }

    fn save(&self) -> Result<()> {
        self.save_to(&server_directory()?)
    }

    fn clear() -> Result<()> {
        Self::clear_from(&server_directory()?)
    }
}
