//! Controller ICE events, transport policy and installation of the signed peer's answer.
use super::negotiation::{
    LOCAL_SEND_START_BPS, candidate_is_relay, from_candidate_init, negotiated_mixed_kcp_version,
    remote_opus, remove_relay_candidates_from_sdp, to_candidate_init, transport_feedback_interval,
};
use super::{ConnectionCore, connection_route, receive};
use crate::fct::ControlReceiver;
use crate::nat;
use crate::rtcp_timing::RtcpTiming;
use anyhow::{Context, Result, ensure};
use farwing_protocol::realtime::{Candidate, IceServer};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::{Mutex, broadcast, mpsc};
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::stats::StatsReportType;

pub use super::negotiation::OpusParameters;
pub use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState as PeerState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcePolicy {
    Auto,
    P2p,
    Relay,
}

pub fn has_turn(servers: &[IceServer]) -> bool {
    servers
        .iter()
        .flat_map(|server| &server.urls)
        .any(|url| url.to_ascii_lowercase().starts_with("turn"))
}

pub fn rtc_ice_servers(servers: &[IceServer]) -> Vec<RTCIceServer> {
    servers
        .iter()
        .map(|server| RTCIceServer {
            urls: server.urls.clone(),
            username: server.username.clone(),
            credential: server.credential.clone(),
        })
        .collect()
}

type StateListener = Box<dyn Fn(PeerState) + Send + Sync>;

pub struct ControllerPeer {
    core: ConnectionCore,
    rtcp_timing: RtcpTiming,
    connection_states: Mutex<mpsc::UnboundedReceiver<PeerState>>,
    state_listener: Arc<OnceLock<StateListener>>,
    local_candidate_tx: broadcast::Sender<Option<Candidate>>,
    p2p_only: AtomicBool,
    ice_servers: StdMutex<Vec<IceServer>>,
}

impl ControllerPeer {
    pub async fn new(servers: Vec<IceServer>, policy: IcePolicy, nat: nat::Config) -> Result<Self> {
        let settings = ConnectionCore::settings(nat.aggressive_punching);
        Self::open(servers, policy, nat, settings).await
    }

    pub async fn loopback() -> Result<Self> {
        let (settings, nat) = ConnectionCore::loopback_settings();
        Self::open(Vec::new(), IcePolicy::Auto, nat, settings).await
    }

    async fn open(
        servers: Vec<IceServer>,
        policy: IcePolicy,
        nat: nat::Config,
        settings: webrtc::api::setting_engine::SettingEngine,
    ) -> Result<Self> {
        let mut ice_url_schemes = BTreeMap::<String, usize>::new();
        for url in servers.iter().flat_map(|server| &server.urls) {
            let scheme = url
                .split_once(':')
                .map_or("unknown", |(scheme, _)| scheme)
                .to_ascii_lowercase();
            *ice_url_schemes.entry(scheme).or_default() += 1;
        }
        let mut ice_servers = rtc_ice_servers(&servers);
        if policy == IcePolicy::P2p {
            for server in &mut ice_servers {
                server
                    .urls
                    .retain(|url| url.to_ascii_lowercase().starts_with("stun:"));
            }
            ice_servers.retain(|server| !server.urls.is_empty());
        }
        tracing::debug!(
            transport = ?policy,
            ice_server_count = ice_servers.len(),
            ?ice_url_schemes,
            "creating native ICE transport"
        );
        let (core, rtcp_timing, feedback_interval_tx) = receive::open_with_settings(
            RTCConfiguration {
                ice_servers,
                ice_transport_policy: if policy == IcePolicy::Relay {
                    RTCIceTransportPolicy::Relay
                } else {
                    RTCIceTransportPolicy::All
                },
                ..Default::default()
            },
            nat,
            settings,
        )
        .await?;
        let (local_candidate_tx, _) = broadcast::channel(256);
        let candidates = local_candidate_tx.clone();
        core.on_local_candidate(move |candidate| {
            let _ = candidates.send(candidate.as_ref().map(from_candidate_init));
        });

        let connection = &core.connection;
        let (connection_state_tx, connection_states) = mpsc::unbounded_channel();
        let state_listener = Arc::new(OnceLock::<StateListener>::new());
        let listener = Arc::clone(&state_listener);
        connection.on_peer_connection_state_change(Box::new(move |state| {
            if let Some(ready) = listener.get() {
                ready(state);
            }
            let connection_state_tx = connection_state_tx.clone();
            // An initial estimate exists even without outgoing media. Unknown/Connecting
            // retain the last interval; a usable or lost secure transport updates it.
            let send_bitrate_bps = match state {
                PeerState::Connected => Some(LOCAL_SEND_START_BPS),
                PeerState::Disconnected | PeerState::Failed | PeerState::Closed => Some(0),
                _ => None,
            };
            if let Some(bitrate) = send_bitrate_bps {
                let interval = transport_feedback_interval(bitrate);
                if feedback_interval_tx.send_if_modified(|current| {
                    let changed = *current != interval;
                    *current = interval;
                    changed
                }) {
                    tracing::debug!(
                        send_bitrate_bps = bitrate,
                        interval_ms = interval.as_millis(),
                        "updated transport feedback budget"
                    );
                }
            }
            Box::pin(async move {
                tracing::debug!(%state, "WebRTC peer state changed");
                let _ = connection_state_tx.send(state);
            })
        }));
        connection.on_ice_connection_state_change(Box::new(move |state| {
            Box::pin(async move {
                tracing::debug!(%state, "ICE connection state changed");
            })
        }));
        connection.on_ice_gathering_state_change(Box::new(move |state| {
            Box::pin(async move {
                tracing::debug!(%state, "ICE gathering state changed");
            })
        }));
        connection.on_signaling_state_change(Box::new(move |state| {
            Box::pin(async move {
                tracing::debug!(%state, "WebRTC signaling state changed");
            })
        }));

        Ok(Self {
            core,
            rtcp_timing,
            connection_states: Mutex::new(connection_states),
            state_listener,
            local_candidate_tx,
            p2p_only: AtomicBool::new(policy == IcePolicy::P2p),
            ice_servers: StdMutex::new(servers),
        })
    }

    pub fn core(&self) -> &ConnectionCore {
        &self.core
    }

    pub fn rtcp_timing(&self) -> &RtcpTiming {
        &self.rtcp_timing
    }

    /// Register a synchronous observer once, before sending the initial offer.
    pub fn on_state(&self, hook: impl Fn(PeerState) + Send + Sync + 'static) {
        self.state_listener.get_or_init(|| Box::new(hook));
    }

    pub fn local_ice_candidates(&self) -> broadcast::Receiver<Option<Candidate>> {
        self.local_candidate_tx.subscribe()
    }

    pub fn ice_servers(&self) -> Vec<IceServer> {
        self.servers().clone()
    }

    fn servers(&self) -> std::sync::MutexGuard<'_, Vec<IceServer>> {
        self.ice_servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn has_relay(&self) -> bool {
        has_turn(&self.servers())
    }

    pub fn accept_manual_network_policy(&self) {
        self.p2p_only.store(false, Ordering::Release);
    }

    /// ICE uses the selected path's counters to compare it with the alternative.
    pub async fn report_media_to_ice(&self, expected: u64, arrived: u64, bytes: u64) {
        self.core
            .connection
            .sctp()
            .transport()
            .ice_transport()
            .report_media(expected, arrived, bytes)
            .await;
    }

    pub async fn selected_is_relay(&self) -> bool {
        self.core
            .connection
            .sctp()
            .transport()
            .ice_transport()
            .get_selected_candidate_pair()
            .await
            .is_some_and(|pair| {
                pair.local.typ == RTCIceCandidateType::Relay
                    || pair.remote.typ == RTCIceCandidateType::Relay
            })
    }

    pub async fn selected_route_details(&self) -> Option<String> {
        let pair = self
            .core
            .connection
            .sctp()
            .transport()
            .ice_transport()
            .get_selected_candidate_pair()
            .await?;
        let route = connection_route(
            pair.local.typ,
            &pair.local.address,
            pair.remote.typ,
            &pair.remote.address,
        );
        let protocol = pair.local.protocol.to_string().to_uppercase();
        let relay = if route == "relay" {
            let relay_protocol = if !pair.local.relay_protocol.is_empty() {
                pair.local.relay_protocol.as_str()
            } else {
                pair.remote.relay_protocol.as_str()
            };
            if relay_protocol.is_empty() {
                String::new()
            } else {
                format!(" / {}", relay_protocol.to_uppercase())
            }
        } else {
            String::new()
        };
        Some(format!(
            "{route} · {protocol}{relay} · {}:{} → {}:{}",
            pair.local.address, pair.local.port, pair.remote.address, pair.remote.port,
        ))
    }

    pub async fn renew_ice_servers(&self, servers: Vec<IceServer>, relay: bool) -> Result<()> {
        *self.servers() = servers;
        if self.p2p_only.load(Ordering::Acquire) {
            return Ok(());
        }
        self.switch_ice_network(relay).await
    }

    pub async fn switch_ice_network(&self, relay: bool) -> Result<()> {
        let mut servers = rtc_ice_servers(&self.servers());
        if relay {
            for server in &mut servers {
                server
                    .urls
                    .retain(|url| url.to_ascii_lowercase().starts_with("turn"));
            }
            servers.retain(|server| !server.urls.is_empty());
            ensure!(
                !servers.is_empty(),
                "control ACK did not provide a relay server"
            );
        }
        let policy = if relay {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };
        self.core.configure_ice(servers, policy).await?;
        tracing::info!(
            relay_transport = if relay {
                "relay, TLS first"
            } else {
                "automatic"
            },
            "ICE network switch configuration applied"
        );
        Ok(())
    }

    pub async fn set_remote_answer(
        &self,
        sdp: String,
        restart: bool,
        receiver: ControlReceiver,
    ) -> Result<Option<OpusParameters>> {
        self.set_remote_answer_with(sdp, restart, receiver, Ok)
            .await
    }

    /// The return audio sender must be configured before the control receiver starts.
    pub async fn set_remote_answer_with<T>(
        &self,
        mut sdp: String,
        restart: bool,
        receiver: ControlReceiver,
        configure: impl FnOnce(Option<OpusParameters>) -> Result<T>,
    ) -> Result<T> {
        tracing::debug!(restart_ice = restart, "installing remote SDP answer");
        let version = negotiated_mixed_kcp_version(&sdp)?
            .context("the host answered without the control transport (FCT)")?;
        if self.p2p_only.load(Ordering::Acquire) {
            sdp = remove_relay_candidates_from_sdp(&sdp);
        }
        let answer =
            RTCSessionDescription::answer(sdp.clone()).context("parse remote SDP answer")?;
        let parameters = remote_opus(&answer)?;
        self.core
            .connection
            .set_remote_description(answer)
            .await
            .context("install remote SDP answer")?;
        self.core.remote_description_installed(&sdp).await;
        let output = configure(parameters)?;
        self.core.activate_control(Some(version), receiver)?;
        Ok(output)
    }

    pub async fn next_connection_state(&self) -> Option<PeerState> {
        self.connection_states.lock().await.recv().await
    }

    pub fn connection_state(&self) -> PeerState {
        self.core.connection.connection_state()
    }

    pub fn ice_connection_state(&self) -> RTCIceConnectionState {
        self.core.connection.ice_connection_state()
    }

    /// Changing the policy during checks can discard the only usable candidate generation.
    pub fn can_switch_ice_network(&self) -> bool {
        matches!(
            self.core.connection.ice_connection_state(),
            RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
        )
    }

    pub async fn ice_diagnostics(&self) -> String {
        let mut local = BTreeMap::<String, usize>::new();
        let mut remote = BTreeMap::<String, usize>::new();
        let mut pairs = BTreeMap::<String, usize>::new();
        let mut requests_sent = 0_u64;
        let mut responses_received = 0_u64;
        for report in self.core.connection.get_stats().await.reports.into_values() {
            match report {
                StatsReportType::LocalCandidate(candidate) => {
                    *local
                        .entry(format!("{:?}", candidate.candidate_type))
                        .or_default() += 1;
                }
                StatsReportType::RemoteCandidate(candidate) => {
                    *remote
                        .entry(format!("{:?}", candidate.candidate_type))
                        .or_default() += 1;
                }
                StatsReportType::CandidatePair(pair) => {
                    *pairs.entry(format!("{:?}", pair.state)).or_default() += 1;
                    requests_sent += pair.requests_sent;
                    responses_received += pair.responses_received;
                }
                _ => {}
            }
        }
        format!(
            "local={local:?}, remote={remote:?}, pairs={pairs:?}, checks_sent={requests_sent}, responses_received={responses_received}"
        )
    }

    pub async fn add_remote_candidate(&self, candidate: Candidate) -> Result<()> {
        if self.p2p_only.load(Ordering::Acquire) && candidate_is_relay(&candidate.candidate) {
            tracing::trace!(
                ?candidate,
                "ignoring remote relay candidate during P2P-only attempt"
            );
            return Ok(());
        }
        tracing::trace!(?candidate, "adding remote ICE candidate to peer");
        self.core
            .add_remote_candidate(to_candidate_init(candidate))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn p2p_retains_renewed_relays_until_manual_selection() -> Result<()> {
        let server = |port| IceServer {
            urls: vec![
                "stun:127.0.0.1:3478".into(),
                format!("turn:127.0.0.1:{port}?transport=udp"),
            ],
            username: "local".into(),
            credential: "test".into(),
        };
        let (settings, nat) = ConnectionCore::loopback_settings();
        let peer = ControllerPeer::open(vec![server(3478)], IcePolicy::P2p, nat, settings).await?;
        let pc = &peer.core().connection;
        let config = pc.get_configuration().await;
        assert_eq!(config.ice_servers[0].urls, ["stun:127.0.0.1:3478"]);
        assert!(peer.has_relay());
        peer.renew_ice_servers(vec![server(3479)], false).await?;
        assert_eq!(
            pc.get_configuration().await.ice_servers[0].urls,
            config.ice_servers[0].urls
        );
        // Setting an ICE policy requires the agent created by the initial offer.
        let _channels = peer.core().open_channels().await?;
        peer.core().offer(false, "audio_0").await?;
        peer.switch_ice_network(true).await?;
        peer.accept_manual_network_policy();
        let config = pc.get_configuration().await;
        assert_eq!(config.ice_transport_policy, RTCIceTransportPolicy::Relay);
        assert_eq!(
            config.ice_servers[0].urls,
            ["turn:127.0.0.1:3479?transport=udp"]
        );
        peer.renew_ice_servers(vec![server(3480)], false).await?;
        let config = pc.get_configuration().await;
        assert_eq!(config.ice_transport_policy, RTCIceTransportPolicy::All);
        assert_eq!(config.ice_servers[0].urls, server(3480).urls);
        peer.core().close().await
    }

    #[tokio::test]
    async fn answer_installs_audio_before_control_and_requires_fct() -> Result<()> {
        let peer = ControllerPeer::loopback().await?;
        let _audio = receive::add_tracks(peer.core(), "audio_0", 1).await?;
        let _channels = peer.core().open_channels().await?;
        let offer = peer.core().offer(false, "audio_0").await?;
        let (settings, nat) = ConnectionCore::loopback_settings();
        let (host, _, _) =
            receive::open_with_settings(RTCConfiguration::default(), nat, settings).await?;
        host.connection
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = host
            .answer("audio_0", Some(crate::fct::FCT_VERSION))
            .await?;
        let receiver: ControlReceiver = Arc::new(|_, _| Ok(()));
        let without = answer.replace("a=x-farwing-fct:", "a=x-omitted:");
        let rejected = peer
            .set_remote_answer(without, false, receiver.clone())
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("FCT"));
        assert!(peer.core().connection.remote_description().await.is_none());
        assert!(!peer.core().control.is_negotiated());
        peer.set_remote_answer_with(answer, false, receiver, |_| {
            assert!(!peer.core().control.is_negotiated());
            Ok(())
        })
        .await?;
        assert!(peer.core().control.is_negotiated());
        peer.core().close().await?;
        host.close().await
    }
}
