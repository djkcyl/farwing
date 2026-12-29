//! Keep the Windows network watcher alive while the shared NAT monitor runs.
use crate::account::server::{ProfileServer as _, ServerConfig};
use crate::platform::network;
use crate::transport::NETWORK;
use farwing_client_core::transport::nat::run_monitor;
use farwing_net::nat::Config;
use std::sync::Arc;

pub(crate) mod settings;

pub(crate) fn config() -> Config {
    start();
    NETWORK.config()
}

/// One monitor per process, started by presence or the first standalone connection.
pub(crate) fn start() {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Some(monitor) = NETWORK.discovery.monitor() else {
        return;
    };
    runtime.spawn(async move {
        let changes = Arc::new(network::Changes::default());
        let _watcher = network::Watcher::new(changes.clone())
            .map_err(|error| tracing::debug!(%error, "NAT discovery without network notifications"))
            .ok();
        run_monitor(monitor, &changes.notify, ServerConfig::require).await;
    });
}
