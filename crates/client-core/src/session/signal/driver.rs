//! One controller negotiation and recovery loop shared by native frontends.
use super::ice::{IceRecovery, NetworkEvent};
use super::negotiation::{RemoteRtc, parse_remote_rtc};
use super::{ControlSessionInfo, SignalFailure, SignalSession, identity, negotiation};
use crate::features::network_control::{NetworkControl, relay_denied};
use crate::media::{audio::encoder::Config as AudioConfig, desktop_tracks};
use anyhow::{Result, bail};
use farwing_net::fct::ControlReceiver;
use farwing_net::rtc::controller::{ControllerPeer, PeerState, has_turn};
use farwing_net::signal::Incoming;
use farwing_protocol::realtime::{
    Candidate, Envelope, SessionBudget, SessionRelays, SessionStart, network, types,
};
use std::collections::VecDeque;
use std::future::{Future, pending};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tokio::time::Instant;

/// A read-only controller need not start audio, input or UI telemetry.
pub trait ControllerEndpoint: Sync {
    fn rtc(&self) -> &ControllerPeer;
    fn network_control(&self) -> NetworkControl;
    fn control_receiver(&self) -> ControlReceiver;
    fn configure_microphone(&self, _config: Option<AudioConfig>) {}
    fn set_server_budget(&self, _kbps: u32) {}
    fn media_counts(&self) -> Option<(u64, u64, u64)> {
        None
    }
    fn retire_input(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
    fn close(&self) -> impl Future<Output = Result<()>> + Send {
        self.rtc().core().close()
    }
}

pub trait NetworkEvents: Send {
    type Path: PartialEq + Send;
    fn path(&self) -> Self::Path;
    fn next(&mut self) -> impl Future<Output = NetworkEvent> + Send;
}

enum Installed {
    Answer,
    Candidate,
}

/// The host answers once its screen and encoder are ready; a host that
/// must check its encoders again (a new display or resolution) takes
/// 10–15 s before answering.
const WEBRTC_ANSWER_TIMEOUT: Duration = Duration::from_secs(40);
/// After the answer, the connection itself.
const WEBRTC_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Default)]
struct NegotiationProgress {
    local_candidates_sent: usize,
    remote_candidates_installed: usize,
    remote_rtc_events: usize,
    answer_installed: bool,
}

#[derive(Clone, Debug)]
pub enum NegotiationEvent {
    OfferSent,
    LocalCandidateSent { count: usize },
    AnswerInstalled,
    RemoteCandidateInstalled { count: usize },
    Connected,
}

pub type NegotiationReporter<'a> = &'a (dyn Fn(NegotiationEvent) + Send + Sync);

fn report_negotiation(reporter: Option<NegotiationReporter<'_>>, event: NegotiationEvent) {
    if let Some(reporter) = reporter {
        reporter(event);
    }
}

/// The media connection failed; without the server's relays (the
/// session may not use them) that is the reason given.
fn peer_failure(info: &ControlSessionInfo, detail: String) -> SignalFailure {
    if info.relay.allowed {
        SignalFailure::Peer(detail)
    } else {
        SignalFailure::NoRelay(info.relay.reason.clone().unwrap_or_default())
    }
}

impl SignalSession {
    pub async fn start_controller(
        &mut self,
        local: identity::Local,
        start: SessionStart,
    ) -> Result<ControlSessionInfo> {
        let started = self.start_control(&start).await?;
        negotiation::accept_session(local, start, started)
    }

    /// Only a verified answer for the active generation may update the peer.
    async fn install_rtc(
        &mut self,
        info: &ControlSessionInfo,
        endpoint: &impl ControllerEndpoint,
        envelope: &Envelope,
        answered: bool,
    ) -> Result<Option<Installed>> {
        let rtc = match parse_remote_rtc(envelope, info) {
            Ok(Some(rtc)) => rtc,
            Ok(None) => return Ok(None),
            Err(error) if error.is::<negotiation::IdentityFailure>() => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "discarded invalid rtc message");
                return Ok(None);
            }
        };
        let peer = endpoint.rtc();
        match rtc {
            RemoteRtc::Answer {
                sdp,
                restart_ice,
                generation,
            } => {
                if !self.current_answer(generation) {
                    tracing::debug!(
                        generation,
                        current = self.generation(),
                        "discarded stale answer"
                    );
                    return Ok(None);
                }
                let result = peer
                    .set_remote_answer_with(
                        sdp,
                        restart_ice,
                        endpoint.control_receiver(),
                        |params| {
                            let config = params
                                .map(|p| AudioConfig::negotiated(&p.fmtp, p.ptime))
                                .transpose()?;
                            endpoint.configure_microphone(config);
                            Ok(())
                        },
                    )
                    .await;
                if let Err(error) = result {
                    tracing::warn!(%error, "remote answer rejected; awaiting a valid answer");
                    return Ok(None);
                }
                Ok(Some(Installed::Answer))
            }
            RemoteRtc::Candidate(candidate) if answered => {
                if let Err(error) = self.install_remote_candidate(peer, candidate).await {
                    tracing::warn!(%error, "discarded rejected remote ICE candidate");
                    return Ok(None);
                }
                Ok(Some(Installed::Candidate))
            }
            RemoteRtc::Candidate(_) => {
                tracing::debug!("discarded remote ICE candidate before initial answer");
                Ok(None)
            }
        }
    }

    /// Install a remote candidate, plus its derived candidate on a direct
    /// connection.
    async fn install_remote_candidate(
        &mut self,
        peer: &ControllerPeer,
        candidate: Candidate,
    ) -> Result<()> {
        let derived = self.derived_candidate(&candidate);
        peer.add_remote_candidate(candidate).await?;
        if let Some(derived) = derived {
            tracing::debug!("adding the dialed address of a direct host as a remote candidate");
            if let Err(error) = peer.add_remote_candidate(derived).await {
                tracing::debug!(%error, "derived direct candidate rejected");
            }
        }
        Ok(())
    }

    pub async fn negotiate(
        &mut self,
        info: &ControlSessionInfo,
        endpoint: &impl ControllerEndpoint,
        reporter: Option<NegotiationReporter<'_>>,
    ) -> Result<()> {
        let peer = endpoint.rtc();
        let mut local_candidates = peer.local_ice_candidates();
        let mut progress = NegotiationProgress::default();
        let offer = peer.core().offer(false, desktop_tracks::AUDIO).await?;
        tracing::debug!(sdp_bytes = offer.len(), "sending WebRTC offer");
        self.send_offer(info, offer, false, endpoint.network_control().ice_network())?;
        report_negotiation(reporter, NegotiationEvent::OfferSent);

        // Two deadlines: the host's answer, then the connection from it.
        let (answered_tx, mut answered) = tokio::sync::watch::channel(false);
        let result = {
            let exchange = self.exchange_ice(
                info,
                endpoint,
                &mut local_candidates,
                &mut progress,
                reporter,
                &answered_tx,
            );
            tokio::pin!(exchange);
            let deadline = tokio::time::sleep(WEBRTC_ANSWER_TIMEOUT);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    result = &mut exchange => break Ok(result),
                    _ = &mut deadline => break Err(()),
                    changed = answered.changed(), if !*answered.borrow() => {
                        if changed.is_ok() && *answered.borrow() {
                            deadline
                                .as_mut()
                                .reset(tokio::time::Instant::now() + WEBRTC_CONNECT_TIMEOUT);
                        }
                    }
                }
            }
        };
        match result {
            Ok(result) => result,
            Err(()) => {
                let ice = peer.ice_diagnostics().await;
                tracing::error!(
                    peer_state = %peer.connection_state(),
                    ice_state = %peer.ice_connection_state(),
                    local_candidates = progress.local_candidates_sent,
                    remote_rtc_events = progress.remote_rtc_events,
                    answer_installed = progress.answer_installed,
                    diagnostics = %ice,
                    "WebRTC connection timed out"
                );
                Err(peer_failure(
                    info,
                    format!(
                        "WebRTC did not connect in time (peer: {}, ICE: {}, local candidates sent: {}, remote rtc events: {}, answer installed: {}; {})",
                        peer.connection_state(),
                        peer.ice_connection_state(),
                        progress.local_candidates_sent,
                        progress.remote_rtc_events,
                        progress.answer_installed,
                        ice
                    ),
                )
                .into())
            }
        }
    }

    async fn restart_ice(
        &mut self,
        info: &ControlSessionInfo,
        endpoint: &impl ControllerEndpoint,
    ) -> Result<()> {
        let offer = endpoint
            .rtc()
            .core()
            .offer(true, desktop_tracks::AUDIO)
            .await?;
        self.send_offer(info, offer, true, endpoint.network_control().ice_network())?;
        tracing::info!(
            generation = self.generation(),
            "ICE restart offer sent; the keep-alive loop installs the answer and candidates while the old selected path remains active"
        );
        Ok(())
    }

    async fn apply_network_switch(
        &mut self,
        info: &ControlSessionInfo,
        endpoint: &impl ControllerEndpoint,
        relay: bool,
    ) -> Result<()> {
        let peer = endpoint.rtc();
        peer.switch_ice_network(relay).await?;
        endpoint.network_control().applied(relay);
        peer.accept_manual_network_policy();
        self.restart_ice(info, endpoint).await
    }

    async fn exchange_ice(
        &mut self,
        info: &ControlSessionInfo,
        endpoint: &impl ControllerEndpoint,
        local_candidates: &mut broadcast::Receiver<Option<Candidate>>,
        progress: &mut NegotiationProgress,
        reporter: Option<NegotiationReporter<'_>>,
        answered: &tokio::sync::watch::Sender<bool>,
    ) -> Result<()> {
        let peer = endpoint.rtc();

        let relay_only = endpoint.network_control().ice_network() == network::RELAY;
        let mut local_gathering_complete = false;
        let mut pending_events = VecDeque::new();

        loop {
            if peer.connection_state() == PeerState::Connected {
                self.defer(&mut pending_events);
                report_negotiation(reporter, NegotiationEvent::Connected);
                return Ok(());
            }
            tokio::select! {
                candidate = local_candidates.recv(), if !local_gathering_complete => {
                    match candidate {
                        Ok(Some(candidate)) => {
                            self.send_candidate(info, candidate, relay_only)?;
                            progress.local_candidates_sent += 1;
                            report_negotiation(
                                reporter,
                                NegotiationEvent::LocalCandidateSent {
                                    count: progress.local_candidates_sent,
                                },
                            );
                        }
                        Ok(None) => local_gathering_complete = true,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "local ICE candidate broadcast lagged during negotiation");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            local_gathering_complete = true;
                        }
                    }
                },
                incoming = self.next_event() => match incoming? {
                    Incoming::Message(envelope)
                        if matches!(envelope.kind.as_str(), types::RTC_ANSWER | types::RTC_CANDIDATE) =>
                    {
                        progress.remote_rtc_events += 1;
                        match self.install_rtc(info, endpoint, &envelope, progress.answer_installed).await? {
                            Some(Installed::Answer) => {
                                progress.answer_installed = true;
                                answered.send_replace(true);
                                report_negotiation(reporter, NegotiationEvent::AnswerInstalled);
                            }
                            Some(Installed::Candidate) => {
                                progress.remote_candidates_installed += 1;
                                report_negotiation(reporter, NegotiationEvent::RemoteCandidateInstalled {
                                    count: progress.remote_candidates_installed,
                                });
                            }
                            None => {}
                        }
                    }
                    other => pending_events.push_back(other),
                },
                state = peer.next_connection_state() => match state {
                    Some(PeerState::Connected) => {
                        self.defer(&mut pending_events);
                        report_negotiation(reporter, NegotiationEvent::Connected);
                        return Ok(())
                    },
                    Some(PeerState::Failed) => {
                        return Err(SignalFailure::Peer("native WebRTC peer failed during negotiation".into()).into());
                    }
                    Some(PeerState::Closed) => {
                        return Err(SignalFailure::Peer("native WebRTC peer closed during negotiation".into()).into());
                    }
                    None => bail!("native WebRTC connection state stream closed"),
                    Some(_) => {}
                }
            }
        }
    }

    /// The endpoint owns its media tasks. Stop local input before the signaling
    /// close, then drain the tasks and release the RTC peer.
    pub async fn run_controller(
        mut self,
        endpoint: &impl ControllerEndpoint,
        mut info: ControlSessionInfo,
        mut events: impl NetworkEvents,
        shutdown: oneshot::Receiver<()>,
    ) -> Result<()> {
        let signal_result = tokio::select! {
            biased;
            _ = shutdown => Ok(()),
            result = self.drive_controller(endpoint, &mut info, &mut events) => result,
        };
        endpoint.network_control().close();
        endpoint.retire_input().await;
        let socket_result = self.close().await;
        let peer_result = endpoint.close().await;
        signal_result.and(socket_result).and(peer_result)
    }

    async fn drive_controller(
        &mut self,
        endpoint: &impl ControllerEndpoint,
        info: &mut ControlSessionInfo,
        events: &mut impl NetworkEvents,
    ) -> Result<()> {
        let peer = endpoint.rtc();
        let mut candidates = peer.local_ice_candidates();
        let mut gathering = true;
        let mut recovery = IceRecovery::new(events.path());
        let network = endpoint.network_control();
        let mut manual = network.subscribe();
        let mut sample = tokio::time::interval_at(
            Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                Ok(()) = manual.changed() => {
                    let Some(relay) = *manual.borrow_and_update() else {continue};
                    if !peer.can_switch_ice_network() || !self.is_connected() {
                        network.fail(crate::i18n::t().session.route_switch_not_ready);
                        continue;
                    }
                    if info.force_relay && !relay {
                        network.fail(crate::i18n::t().session.route_relay_required);
                        continue;
                    }
                    match self.apply_network_switch(info, endpoint, relay).await {
                        Ok(()) => {
                            network.submitted(relay);
                            tracing::info!(relay, "manual network policy submitted");
                        }
                        Err(error) => {
                            tracing::warn!(%error, relay, "manual network switch failed");
                            network.fail(crate::i18n::t().session.route_switch_incomplete);
                        }
                    }
                }
                candidate = candidates.recv(), if gathering => {
                    match candidate {
                        Ok(Some(candidate)) => {
                            self.send_candidate(info, candidate, network.ice_network() == network::RELAY)?;
                        }
                        Ok(None) => tracing::debug!("local ICE candidate generation completed"),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "continual ICE candidate broadcast lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => gathering = false,
                    }
                }
                incoming = self.next_event() => match incoming? {
                    Incoming::Opened(hello) => {
                        self.replace_hello(*hello);
                        recovery.signaling_opened(peer.connection_state() == PeerState::Disconnected, Instant::now());
                    }
                    Incoming::Message(envelope) => match envelope.kind.as_str() {
                        types::RTC_ANSWER | types::RTC_CANDIDATE => {
                            self.install_rtc(info, endpoint, &envelope, true).await?;
                        }
                        types::SESSION_BUDGET => {
                            if let Ok(budget) = envelope.body::<SessionBudget>() {
                                endpoint.set_server_budget(budget.budget_kbps);
                            }
                        }
                        types::SESSION_RELAYS => {
                            let Ok(relays) = envelope.body::<SessionRelays>() else {
                                tracing::warn!("discarded invalid session.relays");
                                continue;
                            };
                            info.relay = relays.relay;
                            network.relays_changed(has_turn(&relays.ice_servers), relay_denied(&info.relay));
                            let relay = network.ice_network() == network::RELAY;
                            if let Err(error) = peer.renew_ice_servers(relays.ice_servers, relay).await {
                                tracing::warn!(%error, "renewed relays not applied");
                            }
                            if peer.selected_is_relay().await {
                                tracing::info!(relay = info.relay.allowed, "the session's relays changed; restarting ICE");
                                recovery.relays_replaced(Instant::now());
                            }
                        }
                        _ => {}
                    }
                },
                _ = sample.tick() => {
                    network.connected(peer.can_switch_ice_network());
                    network.observe_route(peer.selected_is_relay().await);
                    if let Some((expected, arrived, bytes)) = endpoint.media_counts() {
                        peer.report_media_to_ice(expected, arrived, bytes).await;
                    }
                }
                _ = async {
                    match recovery.deadline() {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => pending().await,
                    }
                } => {
                    if let Some(attempt) = recovery.restart_due(
                        peer.connection_state() == PeerState::Disconnected,
                        self.is_connected(),
                        || events.path(),
                    ) {
                        match self.restart_ice(info, endpoint).await {
                            Ok(()) => tracing::info!(attempt, "ICE restarted"),
                            Err(error) => tracing::warn!(%error, "ICE restart failed; waiting for ICE"),
                        }
                    }
                }
                event = events.next() => recovery.network_event(event, Instant::now()),
                state = peer.next_connection_state() => match state {
                    Some(PeerState::Connected) => recovery.connected(),
                    Some(PeerState::Disconnected) => {
                        recovery.disconnected(Instant::now());
                        tracing::warn!("native WebRTC peer connection temporarily disconnected; restarting ICE if it does not recover");
                    }
                    Some(PeerState::Failed) => {
                        return Err(peer_failure(info, "native WebRTC ICE connection failed".into()).into());
                    }
                    Some(PeerState::Closed) => bail!("native WebRTC peer connection closed"),
                    None => bail!("native WebRTC state stream ended"),
                    _ => {}
                }
            }
        }
    }
}
