//! Client settings, system notifications and discovery endpoints for NAT traversal.

use crate::account::server::ProfileServer as _;
pub(crate) mod settings;

use crate::account::{api::ServerApi, server::ServerConfig};
use crate::platform::network;
use anyhow::{Context, Result};
use farwing_net::nat::{Config, Discovery};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

static DISCOVERY: LazyLock<Arc<Discovery>> =
    LazyLock::new(|| Arc::new(Discovery::new(network::current)));

pub(crate) fn config() -> Config {
    start();
    let settings = settings::load();
    Config {
        aggressive_punching: settings.aggressive_punching,
        port_mapping: settings.port_mapping,
        discovery: Arc::clone(&DISCOVERY),
    }
}

/// One monitor per process, started by presence or the first standalone connection.
pub(crate) fn start() {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Some(mut monitor) = DISCOVERY.monitor() else {
        return;
    };
    runtime.spawn(async move {
        let changes = Arc::new(network::Changes::default());
        let _watcher = network::Watcher::new(changes.clone())
            .map_err(|error| tracing::debug!(%error, "NAT discovery without network notifications"))
            .ok();
        loop {
            monitor.refresh(endpoints()).await;
            tokio::select! {
                _ = changes.notify.notified() => {
                    // Coalesce bursts of interface, address and route notifications.
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                _ = monitor.wait() => {}
            }
        }
    });
}

async fn endpoints() -> Result<Vec<String>> {
    let server = ServerConfig::require()?;
    let info = ServerApi::new(&server)?
        .server_info()
        .await
        .context("server information")?;
    Ok(info.features.nat_discovery)
}
