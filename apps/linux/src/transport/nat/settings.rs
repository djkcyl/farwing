//! Windows applications and the resident service use their own active profiles.
use crate::transport::NETWORK;
pub(crate) use farwing_client_core::transport::nat::Settings;

pub(crate) fn current() -> Settings {
    NETWORK.current()
}

#[cfg(feature = "host")]
pub(crate) fn save(settings: Settings) -> anyhow::Result<()> {
    NETWORK.save(settings)
}
