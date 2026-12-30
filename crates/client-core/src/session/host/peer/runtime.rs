//! Build and close one host peer. The platform supplies the devices and native workers.
use super::{
    ReportRoutes,
    channels::{self, bind_channel, publish_state},
    cursor, ingress, participants, rtc,
    upgrade::UpdateNotice,
};
use crate::features::{
    file_transfer::host as files,
    host::{
        annotation, audio, clipboard,
        forwarding::{self, forward},
        input::{self, Access as _},
        lock, microphone, screens,
    },
    port_mapping::host as ports,
};
use crate::i18n::t;
use crate::media::{desktop_tracks, publish::bandwidth};
use crate::session::host::{MediaPeer, preparation};
use anyhow::Result;
use farwing_net::rtc::{
    controller::rtc_ice_servers,
    negotiation::{from_candidate_init, to_candidate_init},
};
use farwing_protocol::realtime::{Candidate, SessionRelays};
use std::{
    ops::Deref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use webrtc::{
    ice_transport::{ice_candidate::RTCIceCandidateInit, ice_server::RTCIceServer},
    peer_connection::{RTCPeerConnection, peer_connection_state::RTCPeerConnectionState},
    rtp_transceiver::{rtp_codec::RTPCodecType, rtp_sender::RTCRtpSender},
    track::track_local::{TrackLocal, track_local_static_rtp::TrackLocalStaticRTP},
};

pub trait Lease:
    screens::Access + audio::AudioOwner + clipboard::Access + files::Access + ports::Access
{
    fn with_cancellation(&self, cancel: CancellationToken) -> Self;
    fn set_update_notice(&self, notice: Arc<UpdateNotice>);
    fn update(&self, ready: bool, connected: bool, message: &str);
    fn file_scope(&self) -> String;
    fn controller_device(&self) -> String;
    fn finish(&self);
}

/// One implementation per device runtime. Native registration and device I/O
/// are paired with the same screen backend and lease as the negotiated tracks.
pub trait Platform: screens::Backend<Lease: Lease> {
    type Owner: Deref<Target = Self::Lease> + Send + Sync + 'static;
    type Audio: audio::Backend;
    type Forwarder: forwarding::Backend;
    type Activity: Send + Sync + 'static;
    fn activity() -> Self::Activity;
    fn nat() -> farwing_net::nat::Config;
    fn send_config() -> farwing_net::send::Config;
    fn interface_mtu(address: std::net::IpAddr) -> Option<u32>;
    fn inputs() -> &'static Arc<input::Registry>;
    fn history() -> &'static bandwidth::History;
    fn rooms() -> &'static Arc<forwarding::Rooms<Self::Forwarder>>;
    fn inventory_changes() -> watch::Receiver<Option<Arc<screens::Inventory<Self::Target>>>>;
    fn listen(
        track: Arc<TrackLocalStaticRTP>,
        sender: Arc<RTCRtpSender>,
        peer: std::sync::Weak<RTCPeerConnection>,
    ) -> Self::Listen;
    fn microphone(
        lease: Self::Lease,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
    ) -> Result<microphone::Session>;
    fn annotation(
        viewing: bool,
        context: impl Fn() -> annotation::Context + Send + 'static,
        cancel: CancellationToken,
    ) -> (annotation::Receiver, JoinHandle<()>);
    fn join(
        lease: &Self::Lease,
        key: u64,
        control: impl Fn() -> bool + Send + Sync + 'static,
        watching: bool,
    ) -> crate::features::host::participants::Membership;
    fn diagnostics(
        lease: Self::Lease,
        connected: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> crate::diagnostics::remote::host::Host;
    fn send_audio(
        audio: &audio::Audio<Self::Audio>,
        track: Arc<TrackLocalStaticRTP>,
        sender: Arc<RTCRtpSender>,
        connection: &Arc<RTCPeerConnection>,
        cancel: &CancellationToken,
        tasks: &mut Vec<JoinHandle<()>>,
    );
    fn observe_user(_handle: &Self::Lease, _cancel: &CancellationToken) -> Option<JoinHandle<()>> {
        None
    }
}
pub struct Peer<B: Platform> {
    activity: Option<B::Activity>,
    rtc: rtc::Connection,
    pub candidates: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    screens: Arc<tokio::sync::Mutex<screens::Screens<B>>>,
    reports: Arc<screens::Reports<B::Target>>,
    handle: B::Owner,
    control_receiver: farwing_net::fct::ControlReceiver,
    transport: farwing_net::send::Transport,
    input: input::Session,
    audio: audio::Audio<B::Audio>,
    microphone: microphone::Session,
    microphone_tracks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// This peer among the host's participants; leaves on drop.
    _membership: Option<Arc<crate::features::host::participants::Membership>>,
    /// This peer in multi-viewer forwarding; leaves on drop.
    _forwarding: Option<Arc<forwarding::Registration<B::Forwarder>>>,
    started: std::time::Instant,
}

impl<B: Platform> Peer<B> {
    /// The participant this peer serves.
    fn participant(&self) -> Option<u64> {
        self.handle.participant()
    }

    /// The server's egress budget for this participant while relayed
    /// (kbit/s; 0: none).
    fn set_server_budget(&self, kbps: u32) {
        let old = self
            .reports
            .forwarded
            .server_budget_kbps
            .swap(kbps, std::sync::atomic::Ordering::Relaxed);
        if old != kbps {
            tracing::info!(
                budget_kbps = kbps,
                "the server's egress budget for this participant"
            );
        }
    }

    pub async fn new(start: preparation::Start<B::Forwarder>) -> Result<Self>
    where
        B::Forwarder: preparation::Backend<Screens = B, Owner = B::Owner>,
    {
        let preparation::Start {
            screen,
            owner,
            cancel,
            displays,
            servers: ice_servers,
            relay,
            config: initial,
            stream,
            negotiated,
            deferred,
            data_only,
            forwarding,
            camera_only,
        } = start;
        let audio_only = deferred.is_some() && !data_only;
        let handle = owner.with_cancellation(cancel.clone());
        let initial_bounds = rtc::initial_bounds(initial, screen.as_ref());
        let lease = handle.clone();
        let transport = farwing_net::send::Transport::for_owner(
            Arc::new(move || input::Access::requested(&lease)),
            cancel.clone(),
            initial_bounds,
            B::send_config(),
        );
        let (rtc, candidates) = rtc::Connection::open(
            &transport,
            screen.as_ref(),
            &negotiated,
            B::nat(),
            ice_servers.clone(),
            relay,
        )
        .await?;
        let core = &rtc.core;
        let connection = core.connection.clone();
        // Failed construction cancels role workers; the core owns transport cleanup.
        let construction = cancel.clone().drop_guard();
        let connected = Arc::new(AtomicBool::new(false));
        let audio_track = farwing_net::rtc::uplink::opus_track(
            desktop_tracks::AUDIO,
            Some("minptime=10;stereo=1;useinbandfec=1"),
        );
        let audio_sender = connection
            .add_track(audio_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
            .await?;
        // The host's microphone for a listening participant.
        let listen_track = farwing_net::rtc::uplink::opus_track(desktop_tracks::MICROPHONE, None);
        let listen_sender = connection
            .add_track(listen_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
            .await?;
        let audio = audio::Audio::<B::Audio>::new(
            Arc::new(handle.clone()),
            cancel.clone(),
            connected.clone(),
            transport.clone(),
        );
        audio.enable_quality_control(audio_only);
        audio.set_media_allowed(!data_only);
        let screen_pool = screens::Screens::<B>::new(
            connection.clone(),
            handle.clone(),
            cancel.clone(),
            connected.clone(),
            initial,
            stream,
            negotiated.clone(),
            transport.clone(),
            screen.clone(),
            displays,
            deferred,
            camera_only,
        )
        .await?;
        let mut screen_pool = screen_pool;
        screen_pool.set_listen(B::listen(
            listen_track,
            listen_sender,
            Arc::downgrade(&connection),
        ));
        let sender = screen_pool.slots[0].sender.clone();
        let reports = screen_pool.reports.clone();
        let input_reports = reports.clone();
        let input = B::inputs().session(
            handle.clone(),
            cancel.clone(),
            connected.clone(),
            // The held-key timeout follows this peer's RTCP round trip.
            {
                let transport = transport.clone();
                move || transport.round_trip()
            },
            move || input::Geometry {
                current: input_reports.current.load(Ordering::Acquire),
                screens: lock(&input_reports.catalog)
                    .iter()
                    .map(|s| input::Screen {
                        id: s.screen.id,
                        left: s.screen.left,
                        top: s.screen.top,
                        width: s.screen.width,
                        height: s.screen.height,
                    })
                    .collect(),
            },
        )?;
        let microphone = B::microphone(handle.clone(), cancel.clone(), connected.clone())?;
        let microphone_tracks = bind_microphone(&connection, microphone.receiver(), cancel.clone());
        let stream_transports: Vec<_> = screen_pool
            .slots
            .iter()
            .map(|s| s.transport.clone())
            .collect();
        let screens = Arc::new(tokio::sync::Mutex::new(screen_pool));
        let ready = connected.clone();
        let state_handle = handle.clone();
        let state_transport = transport.clone();
        let state_dtls = Arc::downgrade(&connection.sctp().transport());
        let stopped = cancel.clone();
        let state_input = input.receiver();
        let state_audio = audio.clone();
        let state_microphone = microphone.receiver();
        let (ports, ports_input) =
            crate::features::port_mapping::host::Receiver::new(handle.clone(), connected.clone());
        let ports_worker = tokio::spawn(crate::features::port_mapping::host::run(
            ports.clone(),
            ports_input,
            cancel.clone(),
        ));
        let annotation_reports = reports.clone();
        let annotation_lease = handle.clone();
        let annotation_connected = connected.clone();
        let (annotation, annotation_worker) = B::annotation(
            !data_only && !audio_only,
            move || annotation::Context {
                allowed: input::Access::requested(&annotation_lease)
                    && annotation_lease.granted(farwing_protocol::caps::ANNOTATION)
                    && annotation_connected.load(Ordering::Acquire),
                images_allowed: channels::Access::annotation_images_allowed(&annotation_lease),
                current: annotation_reports.current.load(Ordering::Acquire),
                screens: lock(&annotation_reports.catalog)
                    .iter()
                    .map(|s| s.screen.clone())
                    .collect(),
            },
            cancel.clone(),
        );
        let state_annotation = annotation.clone();
        let state_ports = ports.clone();
        connection.on_peer_connection_state_change(Box::new(move |state| {
            tracing::info!(?state, "host peer connection state changed");
            state_transport.network(state == RTCPeerConnectionState::Connected);
            let was_ready =
                ready.swap(state == RTCPeerConnectionState::Connected, Ordering::AcqRel);
            if was_ready && state != RTCPeerConnectionState::Connected {
                state_ports.invalidate();
                state_annotation.invalidate();
                state_input.transport_lost();
                state_audio.transport_lost();
                state_microphone.transport_lost();
            }
            state_handle.update(
                true,
                state == RTCPeerConnectionState::Connected,
                match state {
                    RTCPeerConnectionState::Connected => t().features.peer_state_connected,
                    RTCPeerConnectionState::Disconnected => t().features.peer_state_interrupted,
                    RTCPeerConnectionState::Failed => t().features.peer_state_failed,
                    RTCPeerConnectionState::Closed => t().features.peer_state_waiting,
                    _ => t().features.peer_state_connecting,
                },
            );
            if matches!(
                state,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                stopped.cancel();
            }
            let dtls = state_dtls.clone();
            let annotation = state_annotation.clone();
            let transport = state_transport.clone();
            Box::pin(async move {
                if state == RTCPeerConnectionState::Connected {
                    annotation.notify_reset().await;
                    if let Some(dtls) = dtls.upgrade() {
                        transport.srtp_overhead(dtls.rtp_authentication_overhead().await);
                    }
                }
            })
        }));

        rtc::bind_route(&sender, &transport, B::interface_mtu);
        let kcp = core.control.clone();
        let (report_target, report_receiver) = tokio::sync::watch::channel(ReportRoutes::default());
        handle.set_update_notice(UpdateNotice::new(report_target.clone(), cancel.clone()));
        let cursor = tokio::spawn(cursor::run(
            reports.clone(),
            report_receiver.clone(),
            cancel.clone(),
            handle.clone(),
            kcp.clone(),
        ));
        // Data-only sessions (files, ports) are not shown as participants.
        let membership = handle.participant().filter(|_| !data_only).map(|key| {
            let lease = handle.clone();
            Arc::new(B::join(
                &handle,
                key,
                move || lease.granted(farwing_protocol::caps::CONTROL),
                !audio_only,
            ))
        });
        // Multi-viewer forwarding (`docs/protocol/deployment-design.md` §5.4).
        let forwarding = handle
            .participant()
            .zip(forwarding)
            .map(|(key, subscription)| {
                // The forwarder carries the sound too.
                audio.follow_forwarding(reports.forwarded.clone());
                let lease = handle.clone();
                Arc::new(B::rooms().register(
                    key,
                    subscription,
                    reports.forwarded.clone(),
                    !audio_only,
                    ice_servers,
                    Arc::new(move || lease.granted(farwing_protocol::caps::AUDIO)),
                    reports.recovery.clone(),
                ))
            });
        let forward_worker = {
            let registration = forwarding.clone();
            let routes = report_receiver.clone();
            let stop = cancel.clone();
            tokio::spawn(async move {
                if let Some(registration) = registration {
                    forward::run(registration, routes, stop).await;
                }
            })
        };
        let participants_worker = {
            let member = membership.clone();
            let routes = report_receiver.clone();
            let stop = cancel.clone();
            let control = kcp.clone();
            tokio::spawn(async move {
                if let Some(member) = member {
                    participants::run(member, routes, stop, control).await;
                }
            })
        };
        let clipboard_receiver = clipboard::Receiver::default();
        let clipboard_screens = reports.clone();
        let clipboard_worker = tokio::spawn(clipboard::run(
            clipboard_receiver.clone(),
            report_receiver.clone(),
            handle.clone(),
            connected.clone(),
            cancel.clone(),
            input.receiver(),
            move || {
                let viewing = clipboard_screens
                    .media()
                    .iter()
                    .any(|(_, media)| media.capturing);
                let screens = lock(&clipboard_screens.catalog)
                    .iter()
                    .map(|s| s.screen.clone())
                    .collect();
                (screens, viewing)
            },
        ));
        let files = files::Receiver::default();
        let file_worker = tokio::spawn(files::run(
            files.clone(),
            handle.clone(),
            connected.clone(),
            cancel.clone(),
            handle.file_scope(),
        ));
        let publisher = tokio::spawn(publish_state(
            screens.clone(),
            channels::Feed {
                changed: reports.changed.subscribe(),
                inventory: B::inventory_changes(),
                media_ready: reports.media_ready.clone(),
            },
            report_receiver,
            cancel.clone(),
            kcp.clone(),
            screen.is_some(),
            audio.clone(),
            microphone.receiver().status(),
            handle.clone(),
        ));
        let (control_receiver, control_responses) = ingress::ControlIngress {
            input: input.receiver(),
            recovery: reports.recovery.clone(),
            membership: membership.clone(),
            files: files.clone(),
            report_target: report_target.clone(),
            kcp: kcp.clone(),
            cancel: cancel.clone(),
        }
        .start(B::hello, {
            let forwarding = forwarding.clone();
            move |status| {
                if let Some(forwarding) = &forwarding {
                    forwarding.status(status);
                }
            }
        });
        let channel_screens = screens.clone();
        let channel_cancel = cancel.clone();
        let channel_kcp = kcp.clone();
        let channel_input = input.receiver();
        let channel_microphone = microphone.receiver();
        let channel_audio = audio.clone();
        let channel_files = files.clone();
        let channel_ports = ports.clone();
        let channel_annotation = annotation.clone();
        let channel_clipboard = clipboard_receiver.clone();
        let channel_control = control_receiver.clone();
        let channel_diagnostics = B::diagnostics(handle.clone(), connected.clone(), cancel.clone());
        core.on_channel(Box::new(move |channel| {
            let screens = channel_screens.clone();
            let stop = channel_cancel.clone();
            let kcp = channel_kcp.clone();
            let report_target = report_target.clone();
            let input = channel_input.clone();
            let microphone = channel_microphone.clone();
            let audio = channel_audio.clone();
            let clipboard = channel_clipboard.clone();
            let files = channel_files.clone();
            let ports = channel_ports.clone();
            let annotation = channel_annotation.clone();
            let control = channel_control.clone();
            let diagnostics = channel_diagnostics.clone();
            Box::pin(async move {
                bind_channel(
                    channel,
                    screens,
                    stop,
                    kcp,
                    report_target,
                    input,
                    microphone,
                    audio,
                    clipboard,
                    files,
                    ports,
                    annotation,
                    control,
                    diagnostics,
                )
                .await;
            })
        }));
        let mut stream_tasks = Vec::new();
        for transport in &stream_transports {
            let repairs = transport.clone();
            stream_tasks.push(tokio::spawn(async move {
                repairs.repairs().await;
            }));
            let fec = transport.clone();
            stream_tasks.push(tokio::spawn(async move {
                fec.fec_worker().await;
            }));
        }
        let control_transport = transport.clone();
        let control_worker = tokio::spawn(async move {
            control_transport.control().await;
        });
        let probe_transport = transport.clone();
        let probe_worker = tokio::spawn(async move {
            probe_transport.probes().await;
        });
        let zero_feedback = farwing_net::send::spawn_connection_feedback(
            &sender,
            transport.clone(),
            cancel.clone(),
            None,
        );
        let capture_audio = audio.clone();
        let activity = B::activity();
        stream_tasks.push(tokio::spawn(async move {
            if let Err(error) = tokio::task::spawn_blocking(move || {
                let _activity = activity;
                capture_audio.run()
            })
            .await
            {
                tracing::error!(%error,"desktop audio worker failed");
            }
        }));
        B::send_audio(
            &audio,
            audio_track,
            audio_sender,
            &connection,
            &cancel,
            &mut stream_tasks,
        );
        let peer_transport = transport.clone();
        stream_tasks.extend(B::observe_user(&handle, &cancel));
        construction.disarm();
        Ok(Self {
            activity: Some(B::activity()),
            rtc,
            candidates,
            cancel,
            tasks: {
                stream_tasks.extend([
                    zero_feedback,
                    control_worker,
                    probe_worker,
                    control_responses,
                    publisher,
                    cursor,
                    participants_worker,
                    forward_worker,
                    clipboard_worker,
                    file_worker,
                    ports_worker,
                    annotation_worker,
                ]);
                stream_tasks
            },
            screens,
            reports,
            handle: owner,
            control_receiver,
            transport: peer_transport,
            input,
            audio,
            microphone,
            microphone_tracks,
            _membership: membership,
            _forwarding: forwarding,
            started: std::time::Instant::now(),
        })
    }

    fn renew_ice_servers(&self, servers: Vec<RTCIceServer>) {
        self.rtc.renew_ice_servers(servers);
    }

    async fn local_candidate(&self, candidate: RTCIceCandidateInit) -> Option<RTCIceCandidateInit> {
        if self.ended() || !input::Access::requested(&*self.handle) {
            return None;
        }
        self.rtc.local_candidate(candidate).await
    }

    async fn answer(&self, sdp: String, restart: bool, network_type: u8) -> Result<String> {
        let (answer, audio) = self
            .rtc
            .answer(sdp, restart, network_type, &self.control_receiver, || {
                !self.ended() && input::Access::requested(&*self.handle)
            })
            .await?;
        self.audio.configure(audio);
        Ok(answer)
    }

    async fn add_candidate(&self, candidate: RTCIceCandidateInit) -> Result<()> {
        if self.ended() || !input::Access::requested(&*self.handle) {
            return Ok(());
        }
        self.rtc.add_candidate(candidate).await
    }

    fn access_revoked(&self) -> bool {
        !input::Access::requested(&*self.handle)
    }
    fn ended(&self) -> bool {
        self.cancel.is_cancelled()
    }
    async fn close(mut self) {
        if self.started.elapsed() >= bandwidth::MIN_SESSION
            && let Some(route) = self.transport.route_class()
        {
            let device = self.handle.controller_device();
            let estimate = self.transport.estimate();
            let tier = screens::Screens::<B>::settled_tier(&self.reports);
            tokio::task::spawn_blocking(move || {
                B::history().remember(&device, route, estimate);
                if let Some(tier) = tier {
                    B::history().remember_tier(&device, tier);
                }
            });
        }
        let started = std::time::Instant::now();
        self.cancel.cancel();
        self.input.close();
        self.microphone.close();
        let input_done = started.elapsed();
        let _ = self.rtc.core.close().await;
        let transport_done = started.elapsed();
        let tracks = std::mem::take(&mut *lock(&self.microphone_tracks));
        for track in tracks {
            let _ = track.await;
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        let workers_done = started.elapsed();
        self.screens.lock().await.close().await;
        self.handle.finish();
        tracing::info!(
            input_ms = input_done.as_millis(),
            transport_ms = (transport_done - input_done).as_millis(),
            workers_ms = (workers_done - transport_done).as_millis(),
            screens_ms = (started.elapsed() - workers_done).as_millis(),
            total_ms = started.elapsed().as_millis(),
            "host connection shutdown completed"
        );
    }
}
/// Replace both RTP and RTCP readers when the incoming microphone track changes.
fn bind_microphone(
    connection: &RTCPeerConnection,
    track_microphone: microphone::Receiver,
    track_cancel: CancellationToken,
) -> Arc<Mutex<Vec<JoinHandle<()>>>> {
    let microphone_tracks = Arc::new(Mutex::new(Vec::new()));
    let track_tasks = microphone_tracks.clone();
    connection.on_track(Box::new(move |track, receiver, _| {
        let microphone = track_microphone.clone();
        let stop = track_cancel.clone();
        let tasks = track_tasks.clone();
        Box::pin(async move {
            if track.kind() != RTPCodecType::Audio || stop.is_cancelled() {
                return;
            }
            let codec = track.codec().capability;
            if !codec.mime_type.eq_ignore_ascii_case("audio/opus")
                || codec.clock_rate != 48000
                || !(1..=2).contains(&codec.channels)
            {
                tracing::warn!(codec=%codec.mime_type,"unsupported remote microphone codec");
                return;
            }
            let generation = microphone.select_source();
            let receive_stop = stop.clone();
            let task = tokio::spawn(async move {
                loop {
                    let incoming =
                        tokio::select! { _=receive_stop.cancelled()=>break, p=track.read_rtp()=>p };
                    let Ok((packet, _)) = incoming else {
                        break;
                    };
                    microphone.receive(
                        generation,
                        packet.payload,
                        packet.header.sequence_number,
                        packet.header.timestamp,
                    );
                }
            });
            let reports = tokio::spawn(async move {
                loop {
                    let result =
                        tokio::select! { _=stop.cancelled()=>break, r=receiver.read_rtcp()=>r };
                    if result.is_err() {
                        break;
                    }
                }
            });
            let mut tasks = lock(&tasks);
            for old in tasks.drain(..) {
                let old: tokio::task::JoinHandle<()> = old;
                old.abort();
            }
            tasks.extend([task, reports]);
        })
    }));

    microphone_tracks
}

impl<B: Platform> Drop for Peer<B> {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.input.close();
        self.microphone.close();
        for track in lock(&self.microphone_tracks).drain(..) {
            track.abort();
        }
        for task in &self.tasks {
            task.abort();
        }
        // Normal close has already joined these owners. This also covers a
        // cancelled close future or an exceptional drop by the signal owner.
        let closing = self.rtc.core.close_detached();
        let screens = self.screens.clone();
        let activity = self.activity.take();
        tokio::spawn(async move {
            if let Some(closing) = closing {
                let _ = closing.await;
            }
            screens.lock().await.close().await;
            drop(activity);
        });
    }
}

impl<B: Platform> MediaPeer for Peer<B> {
    type LocalCandidate = RTCIceCandidateInit;
    fn take_candidates(&mut self) -> mpsc::UnboundedReceiver<RTCIceCandidateInit> {
        std::mem::replace(&mut self.candidates, mpsc::unbounded_channel().1)
    }

    async fn local_candidate(&self, raw: RTCIceCandidateInit) -> Option<Candidate> {
        let candidate = Peer::local_candidate(self, raw).await?;
        Some(from_candidate_init(&candidate))
    }
    async fn answer(&self, sdp: String, restart: bool, network: u8) -> Result<String> {
        Peer::answer(self, sdp, restart, network).await
    }
    async fn add_candidate(&self, candidate: Candidate) -> Result<()> {
        Peer::add_candidate(self, to_candidate_init(candidate)).await
    }
    fn set_server_budget(&self, kbps: u32) {
        Peer::set_server_budget(self, kbps)
    }
    fn renew_relays(&self, relays: SessionRelays) {
        if let (Some(forward), Some(key)) = (relays.forward, self.participant()) {
            B::rooms().set_allowed(key, forward);
        }
        self.renew_ice_servers(rtc_ice_servers(&relays.ice_servers));
    }
    fn access_revoked(&self) -> bool {
        Peer::access_revoked(self)
    }
    fn ended(&self) -> bool {
        Peer::ended(self)
    }
    async fn close(self) {
        Peer::close(self).await
    }
}
