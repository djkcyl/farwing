//! Controller requests, signalling reuse and offer generations.
use super::{ControlSessionInfo, SignalFailure, SignalSession, client_error};
use anyhow::{Context, Result};
use farwing_net::signal::{Carrier, Incoming, SignalTransport};
use farwing_protocol::realtime::{
    Candidate, Envelope, RtcCandidate, RtcDescription, SessionStart, SessionStarted, types,
};
use std::time::Duration;
use tokio::time::timeout;

const CONTROL_TIMEOUT: Duration =
    Duration::from_millis(farwing_protocol::timing::REQUEST_TIMEOUT_MS as u64);
pub(super) struct State {
    next_request: u64,
    /// Controller: generation of the latest offer (initial 1, +1 per restart).
    generation: u64,
    /// Controller on a direct connection: the address it dialed. The host's
    /// UDP host-candidate ports are also tried at this address, which reaches
    /// a host behind a router that forwards them (§12.3).
    dialed: Option<std::net::IpAddr>,
    derived: std::collections::HashSet<(std::net::IpAddr, u16)>,
    /// Request IDs are unique on the socket: sessions carried by one
    /// presence connection each have their own prefix.
    request_prefix: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_request: 1,
            generation: 0,
            dialed: None,
            derived: Default::default(),
            request_prefix: "c-".to_owned(),
        }
    }
}

/// The presence connection of this process that controller sessions of the
/// same device and account may ride on.
struct PresenceCarrier {
    device_id: String,
    user_id: String,
    carrier: Carrier,
    generation: u64,
}

static CARRIER: std::sync::Mutex<Option<PresenceCarrier>> = std::sync::Mutex::new(None);
static CARRIER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn carrier_slot() -> std::sync::MutexGuard<'static, Option<PresenceCarrier>> {
    CARRIER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps a presence connection offered to controller sessions; withdraws it
/// when dropped.
pub struct CarrierRegistration(u64);

impl Drop for CarrierRegistration {
    fn drop(&mut self) {
        let mut slot = carrier_slot();
        if slot.as_ref().is_some_and(|c| c.generation == self.0) {
            *slot = None;
        }
    }
}

/// `FARWING_SIGNAL_PRESENCE=off` makes every controller session open its own
/// realtime connection (diagnostics and A/B timing).
fn presence_reuse_enabled() -> bool {
    !std::env::var("FARWING_SIGNAL_PRESENCE").is_ok_and(|value| value.eq_ignore_ascii_case("off"))
}

/// Whether a controller session of `device_id` / `user_id` can be signalled
/// over this process's presence connection right now.
pub fn presence_available(device_id: &str, user_id: &str) -> bool {
    presence_reuse_enabled()
        && carrier_slot().as_ref().is_some_and(|c| {
            c.device_id == device_id && c.user_id == user_id && c.carrier.is_connected()
        })
}

/// Wait up to `limit` for a presence connection to become usable (a
/// standalone viewer starts its own at the same time as its first session).
pub async fn wait_presence(device_id: &str, user_id: &str, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if presence_available(device_id, user_id) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

impl SignalSession {
    /// Offer this presence connection to controller sessions of the same
    /// device and account in this process (`docs/protocol/v2-design.md` §11).
    pub fn carry_controller_sessions(
        &self,
        device_id: &str,
        user_id: &str,
    ) -> Option<CarrierRegistration> {
        let carrier = self.transport.carrier()?;
        let generation = CARRIER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        *carrier_slot() = Some(PresenceCarrier {
            device_id: device_id.to_owned(),
            user_id: user_id.to_owned(),
            carrier,
            generation,
        });
        tracing::debug!("presence connection offered to controller sessions");
        Some(CarrierRegistration(generation))
    }

    /// Controller session `session_id` of `device_id`, signalled over this
    /// process's presence connection.
    pub fn carried(device_id: &str, session_id: &str) -> Result<Self> {
        let carrier = carrier_slot()
            .as_ref()
            .filter(|c| c.device_id == device_id)
            .map(|c| c.carrier.clone())
            .ok_or_else(|| {
                SignalFailure::Socket(
                    crate::i18n::t()
                        .session
                        .online_connection_unavailable
                        .into(),
                )
            })?;
        let transport = SignalTransport::carried(&carrier, session_id)
            .map_err(client_error)
            .map_err(|error| SignalFailure::Socket(format!("{error:#}")))?;
        let mut hello = Self::local_hello();
        hello.session_id = Some(session_id.to_owned());
        let mut session = Self::with_transport(transport, hello);
        session.controller.request_prefix =
            format!("p{}-", session_id.get(..8).unwrap_or(session_id));
        Ok(session)
    }

    /// A controller's authenticated direct connection to a host
    /// (after the caller has authenticated the peer).
    pub fn direct<R, W>(reader: R, writer: W, dialed: std::net::IpAddr) -> Self
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let mut session =
            Self::with_transport(SignalTransport::direct(reader, writer), Self::local_hello());
        session.controller.dialed = Some(dialed);
        session
    }

    /// For a remote UDP host candidate: the same port at the dialed address.
    pub fn derived_candidate(&mut self, candidate: &Candidate) -> Option<Candidate> {
        let dialed = self.controller.dialed?;
        if dialed.is_loopback() {
            return None;
        }
        let fields: Vec<&str> = candidate.candidate.split_whitespace().collect();
        if fields.len() < 8
            || !fields[2].eq_ignore_ascii_case("udp")
            || fields[6] != "typ"
            || fields[7] != "host"
        {
            return None;
        }
        let address: std::net::IpAddr = fields[4].parse().ok()?;
        let port: u16 = fields[5].parse().ok()?;
        let priority: u32 = fields[3].parse().ok()?;
        if address == dialed
            || address.is_ipv4() != dialed.is_ipv4()
            || !self.controller.derived.insert((dialed, port))
        {
            return None;
        }
        let foundation = fields[0].strip_prefix("candidate:").unwrap_or(fields[0]);
        Some(Candidate {
            candidate: format!(
                "candidate:{foundation}d {} udp {} {dialed} {port} typ srflx raddr {address} rport {port}",
                fields[1],
                (100u32 << 24) | (priority & 0x00FF_FFFF),
            ),
            sdp_mid: candidate.sdp_mid.clone(),
            sdp_mline_index: candidate.sdp_mline_index,
            username_fragment: candidate.username_fragment.clone(),
        })
    }

    fn request_id(&mut self) -> String {
        let id = format!(
            "{}{}",
            self.controller.request_prefix, self.controller.next_request
        );
        self.controller.next_request += 1;
        id
    }

    pub async fn start_control(&mut self, start: &SessionStart) -> Result<SessionStarted> {
        let id = self.request_id();
        // A carried session names itself: the presence connection has no
        // session of its own.
        let start_envelope = Envelope::new(types::SESSION_START, start).with_id(id.clone());
        let start_envelope = match self
            .hello
            .session_id
            .clone()
            .filter(|_| self.controller.request_prefix != "c-")
        {
            Some(sid) => start_envelope.with_sid(sid),
            None => start_envelope,
        };
        let handshake = std::time::Instant::now();
        self.transport.send(start_envelope)?;
        let started = timeout(CONTROL_TIMEOUT, self.wait_reply(&id))
            .await
            .context("session handshake timed out")??;
        tracing::info!(
            carried = self.controller.request_prefix != "c-",
            elapsed_ms = handshake.elapsed().as_millis() as u64,
            "session.start acknowledged"
        );
        started.body().context("session.start ack is invalid")
    }

    /// Wait for `ack`/`error` of request `id`, deferring everything else.
    async fn wait_reply(&mut self, id: &str) -> Result<Envelope> {
        loop {
            match self.transport.next().await.map_err(client_error)? {
                Incoming::Message(envelope)
                    if envelope.re.as_deref() == Some(id)
                        && matches!(envelope.kind.as_str(), types::ACK | types::ERROR) =>
                {
                    if envelope.kind == types::ERROR {
                        let error: farwing_protocol::ErrorBody =
                            envelope.body().context("realtime error reply is invalid")?;
                        return Err(crate::account::api::ApiFailure::received(error).into());
                    }
                    return Ok(envelope);
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    pub fn send_offer(
        &mut self,
        info: &ControlSessionInfo,
        sdp: String,
        restart: bool,
        network: u8,
    ) -> Result<()> {
        self.controller.generation = if restart {
            self.controller.generation + 1
        } else {
            1
        };
        self.transport.send(
            Envelope::new(
                types::RTC_OFFER,
                RtcDescription {
                    attempt_id: info.attempt_id.clone(),
                    restart,
                    network,
                    sdp: info.binding.sign(sdp)?,
                },
            )
            .with_sid(&info.session_id)
            .with_generation(self.controller.generation),
        )
    }

    pub fn generation(&self) -> u64 {
        self.controller.generation
    }

    pub fn send_candidate(
        &mut self,
        info: &ControlSessionInfo,
        candidate: Candidate,
        relay_only: bool,
    ) -> Result<()> {
        if candidate.candidate.is_empty() {
            return Ok(());
        }
        if relay_only
            && !candidate
                .candidate
                .to_ascii_lowercase()
                .contains(" typ relay")
        {
            return Ok(());
        }
        tracing::trace!("sending local ICE candidate");
        self.transport.send(
            Envelope::new(
                types::RTC_CANDIDATE,
                RtcCandidate {
                    attempt_id: info.attempt_id.clone(),
                    candidate,
                },
            )
            .with_sid(&info.session_id)
            .with_generation(self.controller.generation),
        )
    }

    /// Whether an answer belongs to the latest offer generation.
    pub fn current_answer(&self, generation: u64) -> bool {
        generation == 0 || generation == self.controller.generation
    }
}
