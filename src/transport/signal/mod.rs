//! Native client assembly for signalling. Socket and request state live in the core.
use crate::account::api::RealtimeTicket;
use crate::account::server::{ProfileServer as _, ServerConfig};
use anyhow::Result;
pub(crate) use farwing_client_core::session::signal::SignalSession as Session;
pub use farwing_client_core::session::signal::SignalRole;
#[cfg(all(windows, feature = "host"))]
pub(crate) use farwing_client_core::session::signal::router;
pub(crate) use farwing_client_core::session::signal::SignalPushHandler;
#[cfg(windows)]
pub(crate) use farwing_client_core::session::signal::SocketState;
#[cfg(feature = "controller")]
pub use farwing_client_core::session::signal::ControlSessionInfo;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::session::signal::{
    identity, presence_available, wait_presence,
};
#[cfg(feature = "controller")]
pub(crate) use controller::NegotiationEvent;
#[cfg(feature = "controller")]
mod controller;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use farwing_client_core::session::signal::SignalFailure;

pub struct SignalSession(Session);

impl From<Session> for SignalSession {
    fn from(session: Session) -> Self {
        Self(session)
    }
}

impl std::ops::Deref for SignalSession {
    type Target = Session;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for SignalSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl SignalSession {
    pub async fn connect(ticket: RealtimeTicket, role: SignalRole) -> Result<Self> {
        Self::connect_cancellable(ticket, role, &tokio_util::sync::CancellationToken::new()).await
    }

    pub(crate) async fn connect_cancellable(
        ticket: RealtimeTicket,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        Self::connect_observed(ticket, role, cancel, None).await
    }

    pub(crate) async fn connect_observed(
        ticket: RealtimeTicket,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
        push: Option<SignalPushHandler>,
    ) -> Result<Self> {
        let session = Session::connect(ticket, role, cancel, push, async |ticket| {
            let server = ServerConfig::require()?;
            Ok(crate::account::server_changed::follow_endpoint(&server, ticket)
                .await
                .unwrap_or(server))
        }).await?;
        crate::transport::nat::start();
        Ok(Self(session))
    }

    pub(crate) async fn close(self) -> Result<()> {
        self.0.close().await
    }
}
