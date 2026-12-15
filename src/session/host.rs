//! Host role of the presence connection: every controller and viewer of this
//! device is one participant with its own media peer (`docs/protocol/v2-design.md`
//! §4). Participants never displace each other; the display layout is shared.
use super::host_client::HostClient;
use crate::features::host::desktop;
use crate::features::host::peer::Peer;
use crate::i18n::t;
use farwing_net::rtc::negotiation::{from_candidate_init, to_candidate_init};
use crate::transport::signal::SignalSession;
use anyhow::{Context, Result};
use farwing_client_core::session::host::{Admissions, Attempt, RemoteRtc};
use farwing_protocol::api::Relation;
use farwing_protocol::realtime::{Envelope, SessionEnd, reason, types};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;

enum Event {
    Change,
    Candidate(String, RTCIceCandidateInit),
    Poll,
    Prepared(String, Result<PreparedPeer>),
    Power(crate::features::host::power::Event),
}
struct PreparedPeer {
    peer: Peer,
}

/// One connected controller or viewer, keyed by its server session.
struct Participant {
    attempt: Attempt,
    /// The participant's lease with its bound capabilities.
    granted: crate::features::host::Lease,
    peer: Option<Peer>,
    /// Cancels the preparation task while it runs.
    preparing: Option<tokio_util::sync::CancellationToken>,
}

/// Host status while the server cannot be reached but direct connections can.

/// The "direct connections only" notice, in whichever language it was set.
fn is_direct_only(message: &str) -> bool {
    crate::i18n::Language::ALL
        .iter()
        .any(|language| crate::i18n::messages(*language).session.host_direct_only == message)
}

/// Tell the server whether this host accepts connections. An unreachable
/// server holds requests until it returns; that must not hold this session
/// (direct connections, closing it on exit) for longer than this.
async fn publish(
    client: &HostClient,
    allowed: bool,
    wait: Duration,
) -> Result<()> {
    tokio::time::timeout(wait, client.publish_policy(allowed))
        .await
        .unwrap_or_else(|_| {
            Err(crate::account::api::ApiFailure::new(
                crate::account::api::ErrorCode::Network,
                "timed out",
            )
            .with_reason(farwing_protocol::error::reason::TIMED_OUT)
            .into())
        })
}
/// Withdrawing waits briefly: `sync_policy` publishes what is still due once
/// the server answers, and a host that left is offline there anyway.
const WITHDRAW_WAIT: Duration = Duration::from_secs(3);

pub(crate) struct Session {
    power: crate::features::host::power::Inbox,
    client: HostClient,
    desired: tokio::sync::watch::Receiver<Option<crate::features::host::AccessRequest>>,
    authorization: Option<crate::features::host::Lease>,
    participants: BTreeMap<String, Participant>,
    preparations: tokio::task::JoinSet<(String, Result<PreparedPeer>)>,
    candidate_tx: tokio::sync::mpsc::UnboundedSender<(String, RTCIceCandidateInit)>,
    candidates: tokio::sync::mpsc::UnboundedReceiver<(String, RTCIceCandidateInit)>,
    /// The display layout shared by all participants.
    displays: Option<Arc<crate::features::host::displays::Session>>,
    initialized: bool,
    /// Publication of a changed device policy (files, ports, power, assist).
    policy_sync: Option<tokio::task::JoinHandle<()>>,
    admissions: Admissions,
    /// Publish the device policy again even if it looks unchanged: it was
    /// enabled while the server was unreachable.
    republish: bool,
}
impl Session {
    pub(crate) fn new(client: HostClient) -> Self {
        let (candidate_tx, candidates) = tokio::sync::mpsc::unbounded_channel();
        Self {
            power: client.host.power.bind(),
            desired: client.host.subscribe(),
            client,
            authorization: None,
            participants: BTreeMap::new(),
            preparations: tokio::task::JoinSet::new(),
            candidate_tx,
            candidates,
            displays: None,
            initialized: false,
            policy_sync: None,
            admissions: Admissions::default(),
            republish: false,
        }
    }

    /// The host session outlives the connection: direct participants stay
    /// while the server connection is replaced.
    pub(crate) async fn run<F: std::future::Future>(
        &mut self,
        signal: &mut SignalSession,
        until: F,
    ) -> Result<F::Output> {
        tokio::pin!(until);
        let mut finished = None;
        // `until` keeps being polled while an event is handled: a handler can
        // wait for what `until` holds (the account or guest API while it asks
        // for a presence ticket), which would otherwise never be released.
        macro_rules! polling_until {
            ($work:expr) => {{
                let work = $work;
                tokio::pin!(work);
                loop {
                    tokio::select! {
                        biased;
                        result = &mut work => break result,
                        output = &mut until, if finished.is_none() => finished = Some(output),
                    }
                }
            }};
        }
        loop {
            if let Some(output) = finished.take() {
                return Ok(output);
            }
            tokio::select! {
                biased;
                output = &mut until => return Ok(output),
                event = self.next() => polling_until!(self.apply(event, signal))?,
                incoming = signal.next_presence() => match incoming? {
                    None => polling_until!(self.signaling_restored(signal))?,
                    Some(envelope) => {
                        if let Err(error) = polling_until!(self.event(&envelope, signal)) {
                            tracing::warn!(%error, kind = %envelope.kind, "host realtime event rejected");
                        }
                    }
                },
            }
        }
    }

    /// A server connection is (back) up: publish that this host accepts
    /// connections, as each new presence connection did before direct
    /// sessions kept the host session alive across reconnects.
    pub(crate) fn server_connected(&mut self) {
        let republish = std::mem::take(&mut self.republish);
        if (republish || self.authorization.is_some()) && !self.client.offline() {
            self.policy_sync = None;
            let client = self.client.clone();
            let lease = self.authorization.clone();
            self.policy_sync = Some(tokio::spawn(async move {
                match client.publish_policy(true).await {
                    // The server is back: drop the direct-only notice.
                    Ok(()) => {
                        if let Some(lease) = lease
                            && lease.requested()
                            && is_direct_only(&client.host.status().message)
                        {
                            lease.update(true, false, t().features.host_waiting);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "device policy publication failed");
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
            }));
        }
    }

    /// The server connection was lost for good: its participants cannot be
    /// reached any more; direct participants stay.
    pub(crate) async fn retain_direct(&mut self, signal: &mut SignalSession) {
        let lost: Vec<_> = self
            .participants
            .keys()
            .filter(|sid| !signal.is_direct(sid))
            .cloned()
            .collect();
        for sid in lost {
            self.remove(&sid, signal, None).await;
        }
    }

    /// Publish local permission changes the server enforces before sessions.
    fn sync_policy(&mut self) {
        if self.policy_sync.as_ref().is_some_and(|task| !task.is_finished())
            || !self.client.is_active()
            || self.client.offline()
        {
            return;
        }
        let desired = self.client.desired_policy();
        if desired == self.client.published_policy() {
            return;
        }
        let client = self.client.clone();
        self.policy_sync = Some(tokio::spawn(async move {
            if let Err(error) = client.publish(desired).await {
                tracing::warn!(error = %format!("{error:#}"), "device policy publication failed");
                // Retry with the next change or poll, not in a tight loop.
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }));
    }
    async fn next(&mut self) -> Event {
        if !self.initialized {
            self.initialized = true;
            return Event::Change;
        }
        tokio::select! {
            event=self.power.next()=>Event::Power(event),
            _=self.desired.changed()=>Event::Change,
            Some(joined)=self.preparations.join_next(), if !self.preparations.is_empty()=>match joined {
                Ok((sid, result)) => Event::Prepared(sid, result),
                Err(error) => {
                    tracing::warn!(%error, "host preparation task ended abnormally");
                    Event::Poll
                }
            },
            Some((sid, candidate))=self.candidates.recv()=>Event::Candidate(sid, candidate),
            _=tokio::time::sleep(Duration::from_millis(250))=>Event::Poll,
        }
    }

    async fn apply(&mut self, event: Event, signal: &mut SignalSession) -> Result<()> {
        match event {
            Event::Power(crate::features::host::power::Event::Prepare(request)) => {
                self.power.prepare(request, self.client.clone());
            }
            Event::Power(crate::features::host::power::Event::Ready(result)) => {
                let operation = async {
                    let request = result?;
                    anyhow::ensure!(
                        request.valid() && self.client.is_active(),
                        "{}",
                        t().features.power_request_cancelled
                    );
                    self.client.host.begin_power()?;
                    // Tell every participant first, so its viewer waits for the
                    // host to come back instead of reporting a closed session.
                    use crate::protocol::host_event::kind;
                    let event = match request.action() {
                        crate::features::host::power::Action::Reboot => kind::RESTARTING,
                        crate::features::host::power::Action::Shutdown => kind::SHUTTING_DOWN,
                    };
                    crate::features::host::participants::broadcast_host_event(event);
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    self.end_all(signal, reason::HOST_CLOSED).await;
                    // Keep the presence access lease: Windows may cancel shutdown for
                    // unsaved applications, and the owner must still be reconnectable.
                    let client = self.client.clone();
                    let action = request.action();
                    let (completed, result) = tokio::sync::oneshot::channel();
                    // Thread-scoped privileges cannot leak into a reused runtime worker.
                    std::thread::Builder::new()
                        .name("host-power".into())
                        .spawn(move || {
                            let _ = completed.send(request.execute(&client));
                        })
                        .context(t().session.power_start_failed)?;
                    result.await.context(t().session.power_interrupted)??;
                    tracing::info!(?action, "Windows accepted remote power request");
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(error) = &operation {
                    tracing::warn!(%error,"host power request was not completed");
                }
                self.client
                    .host
                    .power_result(operation.map_err(|e| e.to_string()));
            }
            Event::Prepared(sid, result) => self.prepared(sid, result, signal).await?,
            Event::Change => {
                let started = std::time::Instant::now();
                let request = self.desired.borrow_and_update().clone();
                self.authorization = None;
                self.end_all(signal, self.client.host.end_reason()).await;
                if let Some(request) = request {
                    let lease = self.client.host.lease(&request);
                    if !lease.requested() {
                        return Ok(());
                    }
                    lease.update(false, false, t().features.host_enabling);
                    // Without a server, only direct connections reach this host.
                    let offline = self.client.offline();
                    let published = if offline {
                        Ok(())
                    } else {
                        publish(&self.client, true, Duration::from_secs(10)).await
                    };
                    match published {
                        Ok(()) if lease.requested() && self.client.is_active() => {
                            lease.update(
                                true,
                                false,
                                if offline {
                                    t().session.host_waiting_direct
                                } else {
                                    t().features.host_waiting
                                },
                            );
                            self.authorization = Some(lease);
                            tracing::info!(
                                elapsed_ms = started.elapsed().as_millis(),
                                offline,
                                "host access enabled"
                            );
                        }
                        Ok(()) => {
                            if !offline {
                                let _ = publish(&self.client, false, WITHDRAW_WAIT).await;
                            }
                        }
                        Err(error)
                            if crate::transport::direct::host::accepting()
                                && crate::account::api::failure_code(&error)
                                    .is_some_and(|code| code.retryable()) =>
                        {
                            tracing::warn!(error = %format!("{error:#}"), "server unreachable; host access enabled for direct connections");
                            lease.update(true, false, t().session.host_direct_only);
                            self.authorization = Some(lease);
                            self.republish = true;
                        }
                        Err(error) => {
                            let _ = publish(&self.client, false, WITHDRAW_WAIT).await;
                            lease.update(false, false, t().session.host_service_unavailable);
                            lease.fail((t().session.host_enable_failed)(&format!("{error:#}")));
                        }
                    }
                } else {
                    self.client.host.update(false, false, t().features.host_disabled);
                    if self.client.offline() {
                        return Ok(());
                    }
                    if let Err(error) = publish(&self.client, false, WITHDRAW_WAIT).await {
                        if !self.client.host.requested() {
                            self.client.host.update(
                                false,
                                false,
                                (t().session.host_disabled_unpublished)(&format!("{error:#}")),
                            );
                        }
                    }
                    tracing::info!(
                        elapsed_ms = started.elapsed().as_millis(),
                        "host access disabled"
                    );
                }
            }
            Event::Candidate(sid, candidate) => {
                let Some(participant) = self.participants.get(&sid) else {
                    return Ok(());
                };
                let Some(peer) = participant.peer.as_ref() else {
                    return Ok(());
                };
                let Some(candidate) = peer.local_candidate(candidate).await else {
                    return Ok(());
                };
                signal.send(participant.attempt.candidate(from_candidate_init(&candidate)))?;
            }
            Event::Poll => self.poll(signal).await?,
        }
        Ok(())
    }

    async fn prepared(
        &mut self,
        sid: String,
        result: Result<PreparedPeer>,
        signal: &mut SignalSession,
    ) -> Result<()> {
        let Some(participant) = self.participants.get_mut(&sid) else {
            // The participant left while its media was being prepared.
            if let Ok(prepared) = result {
                prepared.peer.close().await;
            }
            return Ok(());
        };
        participant.preparing = None;
        match result {
            Ok(mut prepared)
                if self.client.is_active()
                    && self.client.host.requested()
                    && !prepared.peer.access_revoked() =>
            {
                // Candidates of every participant arrive on one channel.
                let mut candidates = std::mem::replace(
                    &mut prepared.peer.candidates,
                    tokio::sync::mpsc::unbounded_channel().1,
                );
                let forward = self.candidate_tx.clone();
                let key = sid.clone();
                tokio::spawn(async move {
                    while let Some(candidate) = candidates.recv().await {
                        if forward.send((key.clone(), candidate)).is_err() {
                            break;
                        }
                    }
                });
                participant.peer = Some(prepared.peer);
                for envelope in participant.attempt.take_early() {
                    self.rtc(&sid, &envelope, signal).await?;
                }
            }
            Ok(prepared) => {
                prepared.peer.close().await;
                self.remove(&sid, signal, Some(reason::REVOKED)).await;
            }
            Err(error) => {
                tracing::warn!(error=%format!("{error:#}"),"host connection preparation failed");
                participant
                    .granted
                    .fail((t().session.host_session_failed)(&format!("{error:#}")));
                // A local display/codec failure belongs to this incoming
                // connection; it must not tear down the presence connection.
                self.remove(&sid, signal, Some(reason::MEDIA_FAILED)).await;
            }
        }
        Ok(())
    }

    async fn poll(&mut self, signal: &mut SignalSession) -> Result<()> {
        self.sync_policy();
        if !self.client.host.requested() {
            self.end_all(signal, self.client.host.end_reason()).await;
            return Ok(());
        }
        let status = self.client.host.status();
        let sids: Vec<_> = self.participants.keys().cloned().collect();
        for sid in sids {
            let Some(participant) = self.participants.get_mut(&sid) else {
                continue;
            };
            // A trusted device removed by another process on this profile
            // (`Farwing trusted remove`) leaves as if removed here.
            if participant
                .attempt
                .trusted_key()
                .is_some_and(crate::transport::direct::store::no_longer_trusted)
            {
                self.remove(&sid, signal, Some(reason::KICKED)).await;
                continue;
            }
            let Some(peer) = participant.peer.as_ref() else {
                continue;
            };
            if peer.access_revoked() {
                // Host access as a whole is still on (checked above): the
                // host user ended this participant.
                self.remove(&sid, signal, Some(reason::KICKED)).await;
                continue;
            }
            if peer.ended() {
                tracing::info!(error = ?status.error, "host cancelled media session retiring");
                // Source/encoding failure can invalidate verified values;
                // a normal remote close or network loss does not.
                if status.error.is_some() {
                    self.client.host.invalidate_media().await;
                }
                // A lost connection or a media failure is not a user kick:
                // the server frees the participant at once (instead of
                // after its resume window) and a controller that is still
                // there connects again.
                self.remove(&sid, signal, Some(farwing_protocol::realtime::reason::CONNECTION_LOST)).await;
                continue;
            }
        }
        if self.participants.is_empty() {
            // Each participant releases the layout when its peer closes; the
            // last one restores it.
            self.displays = None;
        }
        Ok(())
    }

    async fn event(&mut self, envelope: &Envelope, signal: &mut SignalSession) -> Result<()> {
        if !self.client.is_active() {
            return Ok(());
        }
        if !self.client.host.requested() {
            super::presence::refuse_incoming(signal, envelope).await;
            return Ok(());
        }
        let sid = envelope.sid.clone().unwrap_or_default();
        match envelope.kind.as_str() {
            types::SESSION_INCOMING => {
                if let Err(error) = self.incoming(envelope, signal).await {
                    tracing::warn!(error = %format!("{error:#}"), "host incoming session refused");
                    if !sid.is_empty() {
                        let why = if error
                            .chain()
                            .any(|cause| cause.is::<crate::features::host::ParticipantLimit>())
                        {
                            reason::HOST_CLOSED
                        } else {
                            reason::MEDIA_FAILED
                        };
                        let _ = signal
                            .send_connected(
                                Envelope::new(
                                    types::SESSION_END,
                                    SessionEnd {
                                        reason: why.into(),
                                    },
                                )
                                .with_sid(&sid),
                            )
                            .await;
                    }
                    return Err(error);
                }
            }
            types::RTC_OFFER | types::RTC_CANDIDATE => {
                let Some(participant) = self.participants.get_mut(&sid) else {
                    return Ok(());
                };
                if participant.peer.is_none() {
                    participant.attempt.defer_rtc(envelope)?;
                } else {
                    self.rtc(&sid, envelope, signal).await?;
                }
            }
            types::SESSION_BUDGET => {
                let Some(peer) = self.participants.get(&sid).and_then(|p| p.peer.as_ref()) else {
                    return Ok(());
                };
                let budget: farwing_protocol::realtime::SessionBudget =
                    envelope.body().context("出口预算格式无效")?;
                peer.set_server_budget(budget.budget_kbps);
            }
            types::SESSION_RELAYS => {
                let Some(participant) = self.participants.get(&sid) else {
                    return Ok(());
                };
                let relays: farwing_protocol::realtime::SessionRelays =
                    envelope.body().context("中转更新格式无效")?;
                let Some(peer) = participant.peer.as_ref() else {
                    return Ok(());
                };
                if let (Some(forward), Some(key)) = (relays.forward, peer.participant()) {
                    crate::features::host::forwarding::set_allowed(key, forward);
                }
                peer.renew_ice_servers(
                    relays.ice_servers
                        .into_iter()
                        .map(|s| webrtc::ice_transport::ice_server::RTCIceServer {
                            urls: s.urls,
                            username: s.username,
                            credential: s.credential,
                            ..Default::default()
                        })
                        .collect(),
                );
                tracing::info!(relay = relays.relay.allowed, "the session's relays renewed");
            }
            types::SESSION_PERMISSIONS => {
                let Some(participant) = self.participants.get(&sid) else {
                    return Ok(());
                };
                if let Some(grants) = participant.attempt.changed_grants(envelope)? {
                    participant.granted.set_grants(grants);
                    tracing::info!(grants = ?participant.granted.grants(), "participant capabilities changed");
                    // Without what the session is for (`view` for the
                    // desktop), it ends.
                    let required = participant.attempt.purpose.required_cap();
                    if !participant.granted.granted(required) {
                        tracing::info!(required, "participant lost the session's capability");
                        self.remove(
                            &sid,
                            signal,
                            Some(farwing_protocol::realtime::reason::PERMISSION_REVOKED),
                        )
                        .await;
                    }
                }
            }
            types::SESSION_ENDED => {
                if self.participants.contains_key(&sid) {
                    let ended: SessionEnd = envelope.body().unwrap_or(SessionEnd {
                        reason: String::new(),
                    });
                    tracing::info!(reason = %ended.reason, "host matching session end received");
                    self.admissions.forget(&sid);
                    self.remove(&sid, signal, None).await;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn incoming(&mut self, envelope: &Envelope, signal: &SignalSession) -> Result<()> {
        let authorization = self.authorization.clone().context("本机被控尚未就绪")?;
        anyhow::ensure!(authorization.requested(), "本次被控许可已失效");
        tracing::info!("host received an authenticated incoming session");
        let encoding_settings = self.client.host.encoding_settings();
        let incoming = self.admissions.incoming(
            envelope,
            |sid| self.participants.contains_key(sid),
            signal.router().map(Arc::as_ref),
            |id| self.client.host.assistance.take_admission(id),
            || self.client.client_identity(),
            self.client.is_guest(),
        )?;
        let session_id = incoming.attempt.session_id().to_owned();
        let servers = incoming
            .ice_servers
            .iter()
            .map(|s| webrtc::ice_transport::ice_server::RTCIceServer {
                urls: s.urls.clone(),
                username: s.username.clone(),
                credential: s.credential.clone(),
                ..Default::default()
            })
            .collect();
        let authorization = if incoming.attempt.relation == Relation::Assist {
            authorization.for_assistance()
        } else {
            authorization
        };
        let grants = incoming.grants(
            || authorization.assist_grants(),
            |id, key| {
                use crate::transport::direct::store;
                let device = store::find_trusted(key).filter(|d| d.device_id == id)?;
                store::touch_trusted(&device.public_key);
                Some(store::with_view(&device.grants))
            },
            || authorization.host().camera_settings().allowed,
        )?;
        let authorization = authorization
            .with_grants(grants)
            .with_limit(incoming.attempt.limit());
        let direct_ports = signal
            .router()
            .and_then(|router| router.session_ports(&session_id));
        tracing::info!(
            relation = ?incoming.attempt.relation,
            grants = ?authorization.grants(),
            participants = self.participants.len() + 1,
            direct = signal.is_direct(&session_id),
            "host participant capabilities"
        );
        incoming.attempt.check_local(
            || authorization.file_access(),
            || authorization.port_policy().0,
        )?;
        let owner = authorization.peer_lease()?;
        owner.controller(
            &incoming.options.device_id,
            &incoming.attempt.participant_id,
            &incoming.controller.public_key,
        );
        owner.bind_session(&session_id);
        owner.set_record(
            &incoming.visit,
            &incoming.controller.device_id,
            signal.is_direct(&session_id).then(|| incoming.direct_record(chrono::Utc::now().timestamp())),
        );
        owner.set_profile(&incoming.profile());
        let options = incoming.options;
        let data_only = options.data_only();
        let camera_only = incoming.attempt.camera_only();
        let prepare_desktop = incoming.attempt.prepare_desktop();
        let cancel = tokio_util::sync::CancellationToken::new();
        let lease = owner.with_cancellation(cancel.clone());
        // The display layout is shared: the first participant creates it
        // (under the host-wide lease, so it outlives that participant).
        let displays = match self.displays.as_ref().and_then(|d| {
            d.is_open().then(|| d.attach()).flatten()
        }) {
            Some(displays) => displays,
            None => {
                let displays = crate::features::host::displays::Session::new(
                    authorization.clone(),
                    &options.device_id,
                )?;
                self.displays = Some(displays.clone());
                displays
            }
        };
        let task_cancel = cancel.clone();
        let relay = incoming.attempt.force_relay;
        let sid = session_id.clone();
        // Multi-viewer forwarding: controllers of server sessions; those
        // only listening join it once they watch the desktop
        // (`docs/protocol/deployment-design.md` §5.4).
        let forwarding_session = (direct_ports.is_none() && !data_only)
            .then(|| crate::features::host::forwarding::Subscription {
                client: self.client.clone(),
                session_id: session_id.clone(),
                allowed: incoming.forward,
                e2ee_only: options.e2ee_only,
            });
        // A direct session's ICE binds the endpoint's UDP ports (§12.3).
        self.preparations.spawn(crate::transport::direct::with_session_ports(direct_ports, async move {
            let preparation_started = std::time::Instant::now();
            let result = async {
                let mut display_ms = 0;
                let mut media_ms = 0;
                let (screen, config, negotiated, deferred) = if !prepare_desktop
                {
                    (
                        None,
                        crate::media::publish::VideoConfig {
                            capturing: false,
                            sending: false,
                            ..Default::default()
                        },
                        Arc::new(crate::media::publish::format::Negotiated::deferred()),
                        Some(crate::features::host::peer::screens::Deferred {
                            options: options.for_desktop(),
                            encoding: encoding_settings,
                        }),
                    )
                } else {
                    // Measurement aid: a slow preparation (an encoder check
                    // after a display change takes 10–15 s).
                    if let Some(ms) = std::env::var("FARWING_DEV_HOST_PREPARE_MS")
                        .ok()
                        .and_then(|v| v.parse::<u64>().ok())
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(ms.min(60_000))).await;
                    }
                    let screen = displays.prepare(options.clone()).await?;
                    display_ms = preparation_started.elapsed().as_millis();
                    // Load the GPU driver while the peer connection is prepared.
                    crate::platform::capture::warm_up(&[
                        screen.adapter,
                        screen.render_adapter.unwrap_or(screen.adapter),
                    ]);
                    let media_started = std::time::Instant::now();
                    let media = lease
                        .prepare_media(screen.clone(), encoding_settings.gpu_compatibility)
                        .await?;
                    media_ms = media_started.elapsed().as_millis();
                    anyhow::ensure!(lease.requested(), "本次被控许可已失效");
                    let capabilities = encoding_settings
                        .select(&media.codecs, crate::media::publish::backend_filter())?;
                    let prepared = desktop::Prepared::new(
                        &options,
                        screen,
                        &capabilities,
                        encoding_settings,
                    )?;
                    (
                        Some(prepared.screen),
                        prepared.config,
                        prepared.negotiated,
                        None,
                    )
                };
                let peer_started = std::time::Instant::now();
                let peer = Peer::new(
                    screen,
                    owner,
                    task_cancel,
                    displays.clone(),
                    servers,
                    relay,
                    config,
                    options.stream,
                    negotiated,
                    deferred,
                    data_only,
                    forwarding_session,
                    camera_only,
                )
                .await?;
                tracing::info!(display_ms, media_ms,
                    peer_ms=peer_started.elapsed().as_millis(),
                    total_ms=preparation_started.elapsed().as_millis(),
                    "host connection preparation completed");
                Ok(PreparedPeer { peer })
            }
            .await;
            if result.is_err()
                && let Err(error) = displays.close().await
            {
                tracing::error!(%error, "initial display preparation rollback failed");
            }
            (sid, result)
        }));
        self.participants.insert(
            session_id,
            Participant {
                attempt: incoming.attempt,
                granted: authorization.clone(),
                peer: None,
                preparing: Some(cancel),
            },
        );
        authorization.update(true, false, t().session.host_preparing_screen);
        Ok(())
    }

    async fn rtc(&mut self, sid: &str, envelope: &Envelope, signal: &mut SignalSession) -> Result<()> {
        let Some(participant) = self.participants.get_mut(sid) else {
            return Ok(());
        };
        let peer = participant.peer.as_ref().context("没有活动被控会话")?;
        match participant.attempt.rtc(envelope)? {
            Some(RemoteRtc::IdentityMismatch(error)) => {
                tracing::warn!(error = %format!("{error:#}"), "controller SDP identity rejected");
                self.remove(sid, signal, Some(reason::IDENTITY_MISMATCH)).await;
            }
            Some(RemoteRtc::Offer { offer, generation }) => {
                let answer = peer.answer(offer.sdp, offer.restart, offer.network).await?;
                signal.send(participant.attempt.answer(answer, offer.restart, offer.network, generation)?)?;
            }
            Some(RemoteRtc::Candidate(candidate)) => {
                peer.add_candidate(to_candidate_init(candidate)).await?;
            }
            None => {}
        }
        Ok(())
    }

    async fn signaling_restored(&mut self, _signal: &mut SignalSession) -> Result<()> {
        // Every in-session state travels on the peer connection; the server
        // carries nothing to send again.
        Ok(())
    }

    /// End one participant: tell the server (unless it ended the session
    /// itself) and close its peer.
    async fn remove(&mut self, sid: &str, signal: &mut SignalSession, why: Option<&str>) {
        let Some(mut participant) = self.participants.remove(sid) else {
            return;
        };
        if let Some(why) = why {
            // This host ends the session.
            self.admissions.forget(sid);
            Self::notify_termination(signal, sid, why).await;
        }
        if let Some(cancel) = participant.preparing.take() {
            // Its task closes the display reference when it fails.
            cancel.cancel();
        }
        if let Some(peer) = participant.peer.take() {
            peer.close().await;
        }
        participant.granted.update(true, false, t().features.host_waiting);
        tracing::info!(
            participant = %participant.attempt.participant_id,
            remaining = self.participants.len(),
            "host participant left"
        );
    }

    async fn end_all(&mut self, signal: &mut SignalSession, why: &str) {
        let sids: Vec<_> = self.participants.keys().cloned().collect();
        for sid in sids {
            self.remove(&sid, signal, Some(why)).await;
        }
        self.displays = None;
    }

    async fn notify_termination(signal: &mut SignalSession, sid: &str, why: &str) {
        // The end notice precedes local peer destruction and only ends this
        // participant's session; it is admitted by the current socket or dropped.
        let notice = Envelope::new(
            types::SESSION_END,
            SessionEnd {
                reason: why.to_owned(),
            },
        )
        .with_sid(sid);
        match signal.send_connected(notice).await {
            Ok(()) => tracing::info!(reason = why, "host session termination submitted"),
            Err(error) => {
                tracing::warn!(%error, "host termination notice unavailable; stopping locally without replay")
            }
        }
    }

    pub(crate) async fn close(mut self) {
        let sids: Vec<_> = self.participants.keys().cloned().collect();
        for sid in sids {
            if let Some(mut participant) = self.participants.remove(&sid) {
                if let Some(cancel) = participant.preparing.take() {
                    cancel.cancel();
                }
                if let Some(peer) = participant.peer.take() {
                    tracing::info!("host presence owner closing active media session");
                    peer.close().await;
                }
            }
        }
        self.preparations.abort_all();
        while self.preparations.join_next().await.is_some() {}
        self.displays = None;
        self.client.host.room_closed();
    }
}
