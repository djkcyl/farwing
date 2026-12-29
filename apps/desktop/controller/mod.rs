//! Viewer, forwarding, transfer and diagnostics leases share one connection pool.
use crate::transport::rtc::NativePeer;
use farwing_client_core::session::controller::{connection::Connections, shared};
use std::sync::LazyLock;

mod channels;
mod peer;
pub(crate) mod stream_control;

static SESSIONS: LazyLock<Connections<NativePeer>> = LazyLock::new(shared::Pool::default);

pub(crate) async fn shutdown_services() {
    crate::features::port_mapping::service::shutdown_all().await;
    crate::features::file_transfer::service::shutdown_all().await;
    crate::diagnostics::remote::service::shutdown_all().await;
    SESSIONS.shutdown_all().await;
}
