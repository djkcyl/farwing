//! Device presence and shared signalling connection ownership.
//! Controller-side media negotiation is compiled with the viewer.

use crate::account::api::RealtimeTicket;
use crate::account::server::ServerConfig;
use anyhow::{Context, Result, anyhow};
pub use failure::SignalFailure;
use failure::client_error;
pub use farwing_net::signal::SignalRole;
use farwing_net::signal::{Connect, Incoming, SignalTransport};
pub use farwing_net::signal::{SignalPushHandler, SocketState, router};
use farwing_protocol::realtime::{Envelope, Hello};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::timeout;
#[cfg(feature = "controller")]
mod controller;
#[cfg(feature = "controller")]
pub mod driver;
#[cfg(feature = "controller")]
pub mod ice;
#[cfg(feature = "controller")]
pub use controller::{CarrierRegistration, presence_available, wait_presence};
#[cfg(feature = "controller")]
pub use negotiation::ControlSessionInfo;
mod failure;
pub mod identity;
#[cfg(feature = "controller")]
pub mod negotiation;

#[cfg(any(feature = "controller", feature = "host"))]
pub(super) fn received_candidate(
    candidate: farwing_protocol::realtime::Candidate,
) -> Result<farwing_protocol::realtime::Candidate> {
    anyhow::ensure!(
        candidate.candidate.len() <= farwing_protocol::limits::MAX_CANDIDATE_BYTES,
        "ICE candidate exceeds the safety limit"
    );
    Ok(candidate)
}

pub struct SignalSession {
    transport: SignalTransport,
    hello: Hello,
    deferred: VecDeque<Incoming>,
    #[cfg(feature = "controller")]
    controller: controller::State,
    /// Host: direct participants sharing this signalling loop (§12).
    router: Option<std::sync::Arc<router::Router>>,
}

impl SignalSession {
    pub fn socket_state(&self) -> tokio::sync::watch::Receiver<SocketState> {
        self.transport.state_receiver()
    }

    /// Resolve the server for this ticket before opening the realtime link.
    pub async fn connect(
        ticket: RealtimeTicket,
        role: SignalRole,
        cancel: &tokio_util::sync::CancellationToken,
        push: Option<SignalPushHandler>,
        resolve: impl AsyncFnOnce(&RealtimeTicket) -> Result<ServerConfig>,
    ) -> Result<Self> {
        ticket.validate()?;
        let server = resolve(&ticket).await?;
        let connect_timeout = Duration::from_millis(u64::from(ticket.connect_timeout_ms.max(100)));
        let endpoints = ticket
            .endpoints()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for endpoint in &endpoints {
            let url = url::Url::parse(endpoint)
                .context(crate::i18n::t().session.realtime_address_invalid)?;
            anyhow::ensure!(
                server.accepts_endpoint(&url),
                "{}",
                crate::i18n::t().session.realtime_address_foreign
            );
        }
        let connect = Connect {
            endpoints,
            tls: server.tls(false)?,
            ticket: ticket.ticket().to_owned(),
            retry_delay_ms: ticket.retry_delay_ms,
        };
        let mut transport =
            SignalTransport::spawn(connect, role, push, crate::session::reconnect::signal_wait);
        let mut deferred = VecDeque::new();
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(anyhow!("signaling connection cancelled")),
            result = timeout(connect_timeout, async {
                loop {
                    match transport.next().await.map_err(client_error)? {
                        Incoming::Opened(hello) => return Ok::<_, anyhow::Error>(*hello),
                        message => deferred.push_back(message),
                    }
                }
            }) => result.map_err(|_| SignalFailure::Socket("initial connection deadline expired".into()).into()).and_then(|r| r),
        };
        let hello = match result {
            Ok(hello) => hello,
            Err(error) => {
                let _ = transport.close().await;
                return Err(error);
            }
        };
        tracing::debug!(?role, ?hello, "realtime connection established");
        Ok(Self::with_transport(transport, hello))
    }

    fn with_transport(transport: SignalTransport, hello: Hello) -> Self {
        Self {
            transport,
            hello,
            deferred: VecDeque::new(),
            router: None,
            #[cfg(feature = "controller")]
            controller: controller::State::default(),
        }
    }

    /// The `hello` of a connection that has no server.
    fn local_hello() -> Hello {
        Hello {
            epoch: 0,
            session_id: None,
            resume_token: String::new(),
            heartbeat_ms: farwing_protocol::direct::PING_INTERVAL_MS as u32,
            idle_timeout_ms: farwing_protocol::direct::IDLE_TIMEOUT_MS as u32,
            resumed: false,
            probe_nodes: Vec::new(),
        }
    }

    /// A host signalling loop without a server: only direct participants.
    pub fn offline(router: std::sync::Arc<router::Router>) -> Self {
        let mut session = Self::with_transport(SignalTransport::offline(), Self::local_hello());
        session.router = Some(router);
        session
    }

    /// Serve direct participants on this presence connection as well.
    #[cfg(feature = "host")]
    pub fn attach_router(&mut self, router: std::sync::Arc<router::Router>) {
        self.router = Some(router);
    }

    /// Whether session `sid` of this host belongs to a direct connection.
    #[cfg(feature = "host")]
    pub fn is_direct(&self, sid: &str) -> bool {
        self.router
            .as_ref()
            .is_some_and(|router| router.is_direct(sid))
    }

    #[cfg(feature = "host")]
    pub fn router(&self) -> Option<&std::sync::Arc<router::Router>> {
        self.router.as_ref()
    }

    /// A new HELLO replaces the physical connection without ending the presence.
    pub async fn next_presence(&mut self) -> Result<Option<Envelope>> {
        match self.next_event().await? {
            Incoming::Opened(hello) => {
                self.hello = *hello;
                Ok(None)
            }
            Incoming::Message(envelope) => Ok(Some(envelope)),
        }
    }

    pub async fn close(mut self) -> Result<()> {
        self.transport.close().await
    }

    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    pub fn replace_hello(&mut self, hello: Hello) {
        self.hello = hello;
    }

    pub fn defer(&mut self, events: &mut VecDeque<Incoming>) {
        self.deferred.append(events);
    }

    pub async fn next_event(&mut self) -> Result<Incoming> {
        if let Some(incoming) = self.deferred.pop_front() {
            return Ok(incoming);
        }
        match self.router.clone() {
            Some(router) => tokio::select! {
                incoming = self.transport.next() => incoming.map_err(client_error),
                Some(envelope) = router.recv() => Ok(Incoming::Message(envelope)),
            },
            None => self.transport.next().await.map_err(client_error),
        }
    }

    #[cfg(feature = "host")]
    pub fn send(&mut self, envelope: Envelope) -> Result<()> {
        let envelope = match &self.router {
            Some(router) => match router.route(envelope) {
                Ok(()) => return Ok(()),
                Err(envelope) => envelope,
            },
            None => envelope,
        };
        self.transport.send(envelope)
    }

    pub async fn send_connected(&mut self, envelope: Envelope) -> Result<()> {
        let envelope = match &self.router {
            Some(router) => match router.route(envelope) {
                Ok(()) => return Ok(()),
                Err(envelope) => envelope,
            },
            None => envelope,
        };
        self.transport
            .send_connected(envelope)
            .await
            .map_err(failure::submission_error)
    }
}
