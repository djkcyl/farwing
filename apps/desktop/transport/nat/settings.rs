//! NAT preferences of the active desktop profile.
use super::NETWORK;
pub(crate) use farwing_client_core::transport::nat::Settings;

pub(crate) fn current() -> Settings {
    NETWORK.current()
}

pub(crate) fn save(settings: Settings) -> anyhow::Result<()> {
    NETWORK.save(settings)
}
