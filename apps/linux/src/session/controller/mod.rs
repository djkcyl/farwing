//! One connection pool for viewers and background controller services.
use crate::transport::rtc::NativePeer;
use farwing_client_core::session::controller::{connection::Connections, shared};
use std::sync::LazyLock;

#[path = "../../../../desktop/controller/channels.rs"]
mod channels;
#[path = "../../../../desktop/controller/peer.rs"]
mod peer;
pub(crate) mod devices;
mod viewing;

static SESSIONS: LazyLock<Connections<NativePeer>> = LazyLock::new(shared::Pool::default);

pub(crate) async fn shutdown_services() {
    crate::features::port_mapping::service::shutdown_all().await;
    crate::features::file_transfer::service::shutdown_all().await;
    crate::diagnostics::remote::service::shutdown_all().await;
    SESSIONS.shutdown_all().await;
}
