//! Native client assembly for signalling. Socket and request state live in the core.
use crate::account::api::RealtimeTicket;
use anyhow::Result;
pub use farwing_client_core::session::signal::SignalRole;
pub(crate) use farwing_client_core::session::signal::SignalSession as Session;
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::session::signal::router;
pub(crate) use crate::desktop::transport::signal::PROFILE;
#[cfg(feature = "controller")]
pub use farwing_client_core::session::signal::ControlSessionInfo;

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
    pub async fn connect(ticket: RealtimeTicket, role: SignalRole) -> Result<Self> {
        let cancel = tokio_util::sync::CancellationToken::new();
        PROFILE.connect(ticket, role, &cancel, None).await.map(Self)
    }
}
