//! Controller-side channel bindings, shared by every lease on the same connection.
use crate::diagnostics::performance::PerformanceMonitor;
use crate::features::stream_control::{
    ControlEndpoints, OutgoingControlMessage, StreamControlHandle,
};
use crate::media::{ConnectionMediaOptions, ConnectionMediaProfile, LocalDisplayInfo, TransportChoice};
use crate::protocol::dispatch::{self, Controller};
use crate::protocol::peer::{self, channel as label, feature};
use crate::transport::rtc::{DataChannels, IceServer, NativePeer, SessionWorkers};
use anyhow::Result;
use bytes::Bytes;
use farwing_client_core::features::stream_control::controller::handshake::{HelloAttempt, HelloRetry};
use farwing_net::channel::Channel;
use farwing_net::fct::FctControl;
use farwing_net::rtc::ConnectionCore;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

impl farwing_net::rtc::recovery::RecoveryFeedback for StreamControlHandle {
    fn enabled(&self) -> bool {
        crate::features::stream_control::controller_recovery()
            && self.peer_supports(peer::feature::VIDEO_RECOVERY)
    }

    fn send(
        &self,
        ssrc: u32,
        snapshot: &farwing_net::rtc::recovery::RecoverySnapshot,
        request: Option<u32>,
    ) -> bool {
        self.video_feedback(crate::features::stream_control::wire::VideoFeedback {
            ssrc,
            epoch: u32::from(snapshot.epoch),
            decoded: u32::from(snapshot.decoded),
            ltr: snapshot.held.iter().take(4).map(|id| u32::from(*id)).collect(),
            recover: request.is_some(),
            request: request.unwrap_or_default(),
            rtp_timestamp: None,
        })
    }
}

impl NativePeer {
    pub async fn new(ice_servers: Vec<IceServer>, transport: TransportChoice) -> Result<Self> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        connect(ice_servers, transport, profile).await
    }
}

pub(super) async fn connect(
    ice_servers: Vec<IceServer>,
    transport: TransportChoice,
    profile: ConnectionMediaProfile,
) -> Result<NativePeer> {
    NativePeer::with_channels(ice_servers, transport, async move |core: &ConnectionCore, performance| {
        let channels = core.open_channels().await?;
        // The controller opens every channel before negotiation.
        core.on_channel(Box::new(move |channel| {
            tracing::warn!(label = channel.label(), "ignored a data channel opened by the host");
            Box::pin(async {})
        }));
        Ok(DataChannels::bind(core, channels, performance, profile))
    })
    .await
}

impl ControlEndpoints {
    pub(crate) fn native() -> Self {
        Self {
            microphone: crate::media::microphone::Microphone::new(),
            clipboard: crate::features::clipboard::Clipboard::new(),
            drag_drop: Default::default(),
            files: Arc::new(crate::features::file_transfer::Transport::default()),
            diagnostics: Default::default(),
            mouse: Default::default(),
            audio: crate::media::audio::AudioPlayback::new(),
        }
    }
}

fn controller_hello() -> peer::Hello {
    let mut hello = peer::hello(&[
        feature::TOUCH,
        feature::PEN,
        feature::DISPLAY_CONFIG,
        feature::DISPLAY_VIRTUAL,
        feature::CLIPBOARD,
        feature::CLIPBOARD_FILES,
        feature::FILES,
        feature::CURSOR_PARTICIPANTS,
    ]);
    if crate::features::stream_control::controller_recovery() {
        hello.features.insert(feature::VIDEO_RECOVERY.into(), 1);
    }
    hello
}

impl DataChannels {
    fn bind(
        core: &ConnectionCore,
        local_channels: Vec<Channel>,
        performance: PerformanceMonitor,
        profile: ConnectionMediaProfile,
    ) -> Self {
        let workers = SessionWorkers::new();
        let (stream_control, control_messages, echo_responses) =
            StreamControlHandle::new(profile, performance, ControlEndpoints::native(), controller_hello());
        let port_mapping = Arc::new(crate::features::port_mapping::Transport::default());
        for channel in &local_channels {
            if matches!(channel.label(), label::TUNNEL | label::DGRAM) {
                let channel = channel.clone();
                let mapping = Arc::clone(&port_mapping);
                workers.spawn(async move { mapping.bind(&channel).await });
            }
            stream_control.file_transfer().bind(channel);
            #[cfg(windows)]
            stream_control.drag_drop().bind(channel);
            stream_control.diagnostics().bind(channel);
            Self::install_handlers(
                channel,
                stream_control.clone(),
                core.control.clone(),
                Arc::clone(&port_mapping),
            );
        }
        let channel = |label: &str| {
            local_channels
                .iter()
                .find(|channel| channel.label() == label)
                .expect("the controller opens all Farwing data channels")
                .clone()
        };
        let control_channel = channel(label::CONTROL);
        let text_channel = channel(label::SESSION);
        let bulk_channel = channel(label::BULK);
        let clipboard = clipboard_of(&stream_control);
        let session_channel = text_channel.clone();
        workers.spawn(clipboard.clone().sender(move |epoch, data| {
            let bulk = crate::features::clipboard::is_bulk(&data);
            let channel = if bulk {
                bulk_channel.clone()
            } else {
                session_channel.clone()
            };
            let owner = clipboard.clone();
            let frame = Bytes::from(data);
            async move {
                if bulk {
                    crate::transport::outbox::send_while(&channel, frame, || owner.delivery_allowed(epoch)).await
                } else {
                    crate::transport::outbox::send(&channel, frame).await
                }
            }
        }));
        workers.spawn(send_remote_input(
            control_channel.clone(),
            core.control.clone(),
            stream_control.clone(),
        ));
        workers.spawn(send_session_messages(
            text_channel,
            control_messages,
            stream_control.clone(),
        ));
        workers.spawn(send_control_messages(
            control_channel,
            echo_responses,
            stream_control.clone(),
            core.control.clone(),
        ));
        let control = stream_control.clone();
        Self {
            _local_channels: local_channels,
            port_mapping,
            stream_control,
            control_receiver: Arc::new(move |_, bytes| control.handle_protocol_message(bytes)),
            workers,
        }
    }

    fn install_handlers(
        channel: &Channel,
        stream_control: StreamControlHandle,
        fct: FctControl,
        port_mapping: Arc<crate::features::port_mapping::Transport>,
    ) {
        let channel_label = channel.label().to_owned();
        let opened_channel = channel.downgrade();
        let open_stream_control = stream_control.clone();
        let open_kcp = fct.clone();
        let open_mapping = Arc::clone(&port_mapping);
        channel.on_open(Box::new(move || {
            open_mapping.wake();
            let label = channel_label.clone();
            let opened_channel = opened_channel.clone();
            let stream_control = open_stream_control.clone();
            let fct = open_kcp.clone();
            Box::pin(async move {
                let Some(opened_channel) = opened_channel.upgrade() else {
                    return;
                };
                tracing::info!(%label, stream_id = opened_channel.id(), "peer data channel opened");
                if matches!(label.as_str(), label::CONTROL | label::SESSION) {
                    stream_control.set_data_channel_open(&label, true);
                }
                if label == label::CONTROL {
                    fct.set_control_stream(opened_channel.id(), true);
                } else {
                    fct.bind_stream(opened_channel.id(), false);
                }
            })
        }));

        let label = channel.label().to_owned();
        let close_stream_control = stream_control.clone();
        let closed_channel = channel.downgrade();
        let close_mapping = Arc::clone(&port_mapping);
        channel.on_close(Box::new(move || {
            if matches!(label.as_str(), label::SESSION | label::BULK) {
                close_stream_control.file_transfer().close();
                #[cfg(windows)]
                if let Some(channel) = closed_channel.upgrade() {
                    close_stream_control.drag_drop().close(&channel);
                }
            }
            // Forwarded connections live on the tunnel and dgram channels.
            if matches!(label.as_str(), label::TUNNEL | label::DGRAM) {
                close_mapping.close();
            }
            let label = label.clone();
            let stream_control = close_stream_control.clone();
            let closed_channel = closed_channel.clone();
            let fct = fct.clone();
            Box::pin(async move {
                tracing::info!(%label, "peer data channel closed");
                if label == label::CONTROL
                    && let Some(channel) = closed_channel.upgrade()
                {
                    fct.set_control_stream(channel.id(), false);
                }
                if matches!(label.as_str(), label::CONTROL | label::SESSION) {
                    stream_control.set_data_channel_open(&label, false);
                }
            })
        }));

        let label = channel.label().to_owned();
        channel.on_error(Box::new(move |error| {
            let label = label.clone();
            Box::pin(async move {
                tracing::warn!(%label, %error, "peer data channel error");
            })
        }));

        let channel_label = channel.label().to_owned();
        let message_stream_control = stream_control;
        let drag_channel = channel.downgrade();
        channel.on_message(Box::new(move |message| {
            let drag_channel = drag_channel.clone();
            let mapping = Arc::clone(&port_mapping);
            let label = channel_label.clone();
            let stream_control = message_stream_control.clone();
            Box::pin(async move {
                route_message(
                    &label,
                    &message,
                    &stream_control,
                    &mapping,
                    drag_channel.upgrade(),
                )
                .await;
            })
        }));
    }
}

/// Route one received frame by its type. Channels only select delivery
/// quality; the frame header decides the owner.
async fn route_message(
    label: &str,
    data: &Bytes,
    stream_control: &StreamControlHandle,
    mapping: &Arc<crate::features::port_mapping::Transport>,
    channel: Option<Channel>,
) {
    let route = match dispatch::controller(label, data) {
        Ok(route) => route,
        Err(error) => {
            tracing::warn!(%label, %error, bytes = data.len(), "discarded data that is not a Farwing peer frame");
            return;
        }
    };
    let result = match route {
        Controller::Drag { bulk } => match channel {
            Some(channel) => stream_control
                .drag_drop()
                .receive(&channel, data, bulk)
                .map_err(|error| ("native drag", error)),
            None => Ok(()),
        },
        Controller::Port => mapping
            .receive(data)
            .map(drop)
            .map_err(|error| ("port mapping", error)),
        Controller::Datagram => mapping
            .receive_datagram(data)
            .map(drop)
            .map_err(|error| ("port mapping", error)),
        Controller::File => stream_control
            .file_transfer()
            .receive(data)
            .await
            .map(drop)
            .map_err(|error| ("file transfer", error)),
        Controller::Diagnostics => stream_control
            .diagnostics()
            .receive(data)
            .map(drop)
            .map_err(|error| ("diagnostics", error)),
        Controller::Clipboard => receive_clipboard(stream_control, data),
        Controller::Session => stream_control
            .handle_protocol_message(data)
            .map_err(|error| ("session", error)),
        Controller::UnknownStream(kind) => {
            tracing::debug!(kind, "ignored bulk stream without a controller owner");
            Ok(())
        }
        Controller::Unhandled(other) => {
            tracing::debug!(%label, kind = other.name(), "ignored peer frame without a controller consumer");
            Ok(())
        }
        Controller::UnknownFrame(kind) => {
            tracing::debug!(%label, kind, "ignored unknown peer frame type");
            Ok(())
        }
    };
    if let Err((owner, error)) = result {
        tracing::warn!(%label, owner, %error, bytes = data.len(), "invalid peer frame");
    }
    tracing::trace!(%label, bytes = data.len(), "peer frame received");
}

/// The clipboard exchange of this connection: the viewer's, or the one
/// `dev clipboard` installed.
fn clipboard_of(stream_control: &StreamControlHandle) -> crate::features::clipboard::Clipboard {
    #[cfg(windows)]
    if let Some(clipboard) = crate::features::clipboard::dev_exchange() {
        return clipboard;
    }
    stream_control.clipboard().clone()
}

fn receive_clipboard(
    stream_control: &StreamControlHandle,
    data: &Bytes,
) -> Result<(), (&'static str, anyhow::Error)> {
    let clipboard = clipboard_of(stream_control);
    match clipboard.receive(data) {
        Ok(_) => Ok(()),
        Err(error) => {
            clipboard.protocol_error(error.to_string());
            Err(("clipboard", error))
        }
    }
}

/// The session channel's sender: requests, annotation strokes and receiver
/// statistics, through its outbox.
async fn send_session_messages(
    text_channel: Channel,
    mut messages: mpsc::UnboundedReceiver<OutgoingControlMessage>,
    stream_control: StreamControlHandle,
) {
    let mut annotation_tick = tokio::time::interval(Duration::from_millis(16));
    annotation_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !text_channel.is_closed() {
        tokio::select! {
            _ = annotation_tick.tick() => stream_control.annotation_tick(),
            _ = stats_tick.tick() => {
                if let Some(frame) = stream_control.receiver_stats_frame()
                    && let Err(error) = crate::transport::outbox::send(&text_channel, Bytes::from(frame)).await
                {
                    tracing::debug!(%error, "receiver statistics send failed");
                }
            }
            message = messages.recv() => {
                let Some(message) = message else { break; };
                if let Some(generation) = message.annotation_generation {
                    if !stream_control.annotation_message_current(message.sequence, generation) { continue; }
                }
                let is_annotation = message.annotation_generation.is_some();
                let bytes = message.payload.len();
                let is_screen_request = message.completion.is_some();
                match crate::transport::outbox::send(&text_channel, Bytes::from(message.payload)).await {
                    Ok(()) => {
                        if let Some(done) = message.completion { let _ = done.send(Ok(())); }
                        if is_annotation { tracing::debug!(sequence = message.sequence, bytes, "annotation request sent"); }
                        else { tracing::info!(sequence = message.sequence, bytes, is_screen_request, "viewing control request sent"); }
                    }
                    Err(error) => {
                        let description = error.to_string();
                        if let Some(done) = message.completion { let _ = done.send(Err(description.clone())); }
                        if is_annotation { stream_control.annotation_send_failed(message.sequence, &description); }
                        else if !is_screen_request { stream_control.mark_send_failed(message.sequence, &description); }
                        tracing::warn!(sequence = message.sequence, %error, "runtime viewer request send failed");
                    }
                }
            }
        }
    }
}

/// The control channel's sender (over FCT): HELLO until it is answered,
/// HELLO responses and the cursor colour.
async fn send_control_messages(
    control_channel: Channel,
    mut echo_responses: mpsc::UnboundedReceiver<Vec<u8>>,
    stream_control: StreamControlHandle,
    fct: FctControl,
) {
    let notifications = stream_control.protocol_notifications();
    let mut retry = HelloRetry::default();
    let mut profile_tick = tokio::time::interval(Duration::from_secs(1));
    profile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut profile = crate::features::stream_control::ProfileWatch::new();
    while !control_channel.is_closed() {
        let changed = notifications.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let status = stream_control.handshake_status();
        tokio::select! {
            _ = &mut changed => continue,
            _ = profile_tick.tick() => {
                // A cursor colour changed in settings applies at once.
                if status.connected
                    && let Some(color) = profile.changed()
                {
                    let hello = stream_control.profile_update(color);
                    match fct.send_control(&control_channel, hello).await {
                        Ok(_) => tracing::info!("cursor colour change sent"),
                        Err(error) => tracing::warn!(%error, "cursor colour change send failed"),
                    }
                }
            }
            _ = retry.tick(status) => {
                let attempt = match retry.attempt(stream_control.transport_connected()) {
                    HelloAttempt::Wait => continue,
                    HelloAttempt::TimedOut => {
                        stream_control.mark_hello_timeout();
                        tracing::warn!("peer HELLO timed out; no feature level was negotiated");
                        continue;
                    }
                    HelloAttempt::Send(attempt) => attempt,
                };
                let color = crate::media::preferences::load()
                    .map(|options| options.pointer_color & 0x00FF_FFFF)
                    .ok()
                    .filter(|color| *color != 0);
                let Some(hello) = stream_control.hello_request(color) else { continue };
                match fct.send_control(&control_channel, hello).await {
                    Ok(bytes) => tracing::debug!(attempt, bytes, "sent peer HELLO"),
                    Err(error) => tracing::warn!(attempt, %error, "peer HELLO send failed"),
                }
            }
            response = echo_responses.recv() => {
                let Some(response) = response else { break; };
                match fct.send_control(&control_channel, response).await {
                    Ok(bytes) => tracing::debug!(bytes, "sent peer HELLO response"),
                    Err(error) => tracing::warn!(%error, "peer HELLO response send failed"),
                }
            }
        }
    }
}

async fn send_remote_input(
    channel: Channel,
    kcp: FctControl,
    stream_control: StreamControlHandle,
) {
    let mouse = stream_control.mouse().clone();
    let mut heartbeat = tokio::time::interval(Duration::from_millis(15));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keyboard_submission_seen = false;
    loop {
        let work = tokio::select! {
            event = mouse.next() => event,
            _ = heartbeat.tick() => { mouse.heartbeat(); continue; }
        };
        let mut event = match work {
            crate::features::remote_input::InputWork::Event(event) => event,
            crate::features::remote_input::InputWork::Recovery(recovery) => {
                stream_control.reconcile_mouse_failure();
                recover_remote_input(&channel, &kcp, &mouse, recovery).await;
                continue;
            }
        };
        if !mouse.is_current(&event) {
            mouse.discard(&event);
            continue;
        }
        let mut timed_out = false;
        let epoch = event.epoch;
        let result = tokio::select! {
            biased;
            _ = mouse.epoch_cancelled(epoch) => Err(anyhow::anyhow!("{}", crate::i18n::t().session.mouse_channel_replaced)),
            result = tokio::time::timeout(event.event.send_timeout(),
                async {
                    let release=event.event.releases();
                    anyhow::ensure!(kcp.is_negotiated(), "control transport not negotiated");
                    if !release {
                        kcp.wait_input_capacity().await?;
                    }
                    anyhow::ensure!(mouse.refresh_pending(&mut event), "input no longer current before submission");
                    let state = mouse.clone();
                    let guarded = event.clone();
                    kcp.send_input(channel.id(), event.event.encode(), Arc::new(move || state.is_current(&guarded)), release).await
                }) => result
                .map_err(|_| { timed_out = true; match kcp.send_failure_reason() {
                    Some(reason) => anyhow::anyhow!("{}", (crate::i18n::t().session.input_send_timeout_reason)(&reason.to_string())),
                    None => anyhow::anyhow!("{}", crate::i18n::t().session.input_send_timeout),
                } })
                .and_then(|result| result.map(|_| ())),
        };
        if let Err(error) = &result
            && let Some(recovery) = mouse.pause_transport(&event)
        {
            tracing::warn!(
                %error,
                timed_out,
                worker_stage = kcp.worker_stage(),
                "remote input send interrupted; suspending until reliable release acknowledgement"
            );
            stream_control.reconcile_mouse_failure();
            recover_remote_input(&channel, &kcp, &mouse, recovery).await;
            continue;
        }
        if let Err(error) = &result
            && mouse.is_current(&event)
        {
            use crate::features::remote_input::InputEvent;
            let kind = match event.event {
                InputEvent::Key { .. } => "keyboard",
                InputEvent::Button { .. } | InputEvent::AssistButton { .. } => "button",
                InputEvent::Relative { .. }
                | InputEvent::Absolute { .. }
                | InputEvent::Correction { .. } => "movement",
                InputEvent::Wheel { .. } => "wheel",
                InputEvent::Heartbeat => "keyboard_heartbeat",
                InputEvent::Pointer { .. } => "touch_pen",
            };
            tracing::warn!(target: "farwing::transport::rtc::input", %error, input_kind=kind,
                carrier=if kcp.is_negotiated(){"fct"}else{"sctp"},
                worker_stage=kcp.worker_stage(), "remote input transport failed");
        }
        if !keyboard_submission_seen
            && result.is_ok()
            && matches!(
                event.event,
                crate::features::remote_input::InputEvent::Key { .. }
            )
        {
            keyboard_submission_seen = true;
            tracing::debug!(target: "farwing::transport::rtc::input",
                down = matches!(event.event, crate::features::remote_input::InputEvent::Key { down: true, .. }),
                "keyboard event submitted to the control transport");
        }
        mouse.complete(&event, result);
    }
}

async fn recover_remote_input(
    channel: &Channel,
    kcp: &FctControl,
    mouse: &crate::features::remote_input::RemoteInput,
    recovery: crate::features::remote_input::InputRecovery,
) {
    use crate::features::remote_input::InputEvent;
    let epoch = recovery.epoch;
    let recover = async {
        // One release pass followed by a harmless, reliably acknowledged probe.
        // Never resubmit the failed press/motion or switch carriers on failure.
        anyhow::ensure!(kcp.is_negotiated(), "control transport not negotiated");
        for event in recovery.releases.into_iter().chain([InputEvent::Heartbeat]) {
            anyhow::ensure!(mouse.recovery_current(epoch), "input recovery cancelled");
            let state = mouse.clone();
            kcp.send_input(
                channel.id(),
                event.encode(),
                Arc::new(move || state.recovery_current(epoch)),
                true,
            )
            .await?;
        }
        kcp.drain().await?;
        Ok(())
    };
    tokio::select! {
        biased;
        _ = mouse.epoch_cancelled(epoch) => {},
        result = recover => mouse.finish_transport_recovery(epoch, result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{file_transfer, port_mapping};
    use crate::protocol::host_event::encode_permissions;
    use farwing_net::nat;
    use farwing_protocol::caps;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn controller_routes_session_and_fct_to_the_same_transfer() -> Result<()> {
        let core = ConnectionCore::new(
            Default::default(),
            webrtc::interceptor::registry::Registry::new(),
            ConnectionCore::settings(false),
            Default::default(),
            nat::Config {
                aggressive_punching: false,
                port_mapping: false,
                discovery: Arc::new(nat::Discovery::new(|| None)),
            },
        )
        .await?;
        let channels = DataChannels::bind(
            &core,
            core.open_channels().await?,
            PerformanceMonitor::new(""),
            ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?,
        );
        let control = &channels.stream_control;
        let mapping = &channels.port_mapping;
        control.set_transport_connected(true);
        control.set_data_channel_open(label::CONTROL, true);
        let local = peer::decode_hello(&control.hello_request(None).unwrap())?.unwrap();
        assert!(local.hello.has(feature::FILES));
        let route = async |label: &str, data: Vec<u8>| {
            route_message(label, &Bytes::from(data), control, mapping, None).await;
        };
        let hello = peer::hello(&[peer::feature::FILES]);
        (channels.control_receiver)(0, &peer::hello_response(&hello, 1))?;
        let grants = vec![caps::FILES.to_owned(), caps::PORTS.to_owned()];
        route(label::SESSION, encode_permissions(grants.clone())).await;
        assert_eq!(control.granted(), Some(grants));
        let files = control.file_transfer();
        let transfer = files.register(CancellationToken::new())?;
        let credit = files.credit(&transfer).await? + 100;
        route(label::BULK, file_transfer::wire::flow(transfer.id, credit)).await;
        assert_eq!(files.credit(&transfer).await?, credit);

        // A port stream can have the same number as a file transfer.
        let (_port, mut received) = mapping.register(transfer.id, CancellationToken::new())?;
        route(label::TUNNEL, port_mapping::wire::encode_flow(transfer.id, credit + 1)).await;
        assert_eq!(files.credit(&transfer).await?, credit);
        let packet = Bytes::from_static(b"test");
        route(label::DGRAM, port_mapping::wire::encode_datagram(transfer.id, packet.clone())).await;
        assert!(matches!(received.try_recv()?, port_mapping::Inbound::Datagram(data) if data == packet));

        (channels.control_receiver)(0, &encode_permissions(vec![caps::PORTS.into()]))?;
        assert!(transfer.stopped());
        assert!(mapping.contains(transfer.id));
        channels.workers.close().await;
        core.close().await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::features::file_transfer::{Inbound, wire};
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::host_event;
    use crate::transport::transfer::{Chunk, kind};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn linux_routes_file_frames_and_stops_the_stream_on_revocation() {
        let profile = ConnectionMediaOptions::default()
            .resolve(LocalDisplayInfo::FALLBACK)
            .unwrap();
        let (control, _outgoing, _echo) =
            StreamControlHandle::new(profile, PerformanceMonitor::new(""));
        let mapping = Arc::new(crate::features::port_mapping::Transport::default());
        use farwing_protocol::caps::{FILES, VIEW};
        control
            .handle_protocol_message(&peer::hello_response(peer::Role::Controller, 1))
            .unwrap();
        control
            .handle_protocol_message(&host_event::encode_permissions(vec![VIEW.into(), FILES.into()]))
            .unwrap();
        let mut transfer = control
            .file_transfer()
            .register(CancellationToken::new())
            .unwrap();

        let done = wire::ItemDone::new(transfer.id, 2, wire::code::OK);
        route_message(
            label::SESSION,
            &wire::item_done(done.clone()).into(),
            &control,
            &mapping,
            None,
        )
        .await;
        assert!(matches!(transfer.inbound.try_recv().unwrap(), Inbound::ItemDone(value) if value == done));

        let chunk = Chunk {
            stream: transfer.id,
            kind: kind::FILE,
            offset: 0,
            data: Bytes::from_static(b"file"),
            last: true,
            entry: 2,
        };
        route_message(
            label::BULK,
            &wire::chunk(&chunk).into(),
            &control,
            &mapping,
            None,
        )
        .await;
        assert!(matches!(transfer.inbound.try_recv().unwrap(), Inbound::Chunk(value) if value == chunk));

        control
            .handle_protocol_message(&host_event::encode_permissions(vec![VIEW.into()]))
            .unwrap();
        assert!(transfer.stopped());
    }
}
