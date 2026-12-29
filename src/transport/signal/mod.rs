//! Native client assembly for signalling. Socket and request state live in the core.
use crate::account::api::RealtimeTicket;
use anyhow::Result;
use farwing_client_core::session::presence::Profile;
pub use farwing_client_core::session::signal::SignalRole;
pub(crate) use farwing_client_core::session::signal::SignalSession as Session;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::session::signal::router;
pub(crate) const PROFILE: Profile = Profile {
    server: crate::account::server::UPDATES,
    start_network: crate::transport::nat::start,
};
#[cfg(feature = "controller")]
pub use farwing_client_core::session::signal::ControlSessionInfo;

#[cfg(feature = "controller")]
#[path = "../../../apps/desktop/transport/controller.rs"]
mod controller;
#[cfg(feature = "desktop")]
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
    #[cfg(feature = "controller")]
    pub(crate) fn into_shared(self) -> Session {
        self.0
    }

    pub async fn connect(ticket: RealtimeTicket, role: SignalRole) -> Result<Self> {
        Self::connect_cancellable(ticket, role, &tokio_util::sync::CancellationToken::new()).await
    }

    pub(crate) async fn connect_cancellable(
        ticket: RealtimeTicket,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        PROFILE.connect(ticket, role, cancel, None).await.map(Self)
    }
}
