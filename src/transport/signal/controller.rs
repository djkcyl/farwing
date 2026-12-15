//! Application bindings for the portable controller signaling loop.
use super::{ControlSessionInfo, SignalSession};
use crate::platform::network::{ConnectionEvents, Fingerprint};
use crate::transport::rtc::NativePeer;
use anyhow::Result;
use farwing_client_core::features::network_control::NetworkControl;
use farwing_client_core::media::audio::encoder::Config;
pub(crate) use farwing_client_core::session::signal::driver::NegotiationEvent;
use farwing_client_core::session::signal::driver::{ControllerEndpoint, NetworkEvents};
use farwing_client_core::session::signal::ice::NetworkEvent;
use farwing_net::fct::ControlReceiver;
use farwing_net::rtc::controller::ControllerPeer;
use std::sync::Arc;
use tokio::sync::oneshot;

impl NetworkEvents for ConnectionEvents {
    type Path = Option<Fingerprint>;

    fn path(&self) -> Self::Path {
        self.path()
    }

    async fn next(&mut self) -> NetworkEvent {
        self.next().await
    }
}

impl ControllerEndpoint for NativePeer {
    fn rtc(&self) -> &ControllerPeer {
        &self.rtc
    }

    fn network_control(&self) -> NetworkControl {
        self.stream_control_handle().network_control()
    }

    fn control_receiver(&self) -> ControlReceiver {
        self.control_receiver()
    }

    fn configure_microphone(&self, config: Option<Config>) {
        self.stream_control_handle().microphone().configure(config);
    }

    fn set_server_budget(&self, kbps: u32) {
        self.performance_monitor().set_server_budget(kbps);
    }

    fn media_counts(&self) -> Option<(u64, u64, u64)> {
        Some(self.performance_monitor().media_counts())
    }

    async fn retire_input(&self) {
        self.stream_control_handle().mouse().close().await;
    }

    async fn close(&self) -> Result<()> {
        self.close().await
    }
}

impl SignalSession {
    pub(crate) async fn keep_alive(
        self,
        shutdown: oneshot::Receiver<()>,
        peer: Arc<NativePeer>,
        info: ControlSessionInfo,
    ) -> Result<()> {
        self.0
            .run_controller(&*peer, info, ConnectionEvents::new(), shutdown)
            .await
    }
}
