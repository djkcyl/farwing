//! Unified host protobuf business ingress shared by `CONTROL_DATA_CHANNEL`
//! (SCTP + mixed KCP) and `TEXT_DATA_CHANNEL`.
//!
//! Transport callbacks validate their binding and dispatch synchronously without
//! blocking ACK/input delivery. Heavy display, privacy, screensaver, and draw
//! operations run on dedicated bounded/serialized workers.
use super::{ReportTarget, channels, screens};
use crate::features::stream_control::publisher::{self, Incoming};
use crate::transport::uu_kcp::{ControlReceiver, UuKcpControl};
use anyhow::{Context, Result};
use std::sync::{Arc, Weak};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;

#[derive(Clone)]
enum Carrier {
    Control {
        stream_id: u16,
        input_generation: u64,
    },
    Text {
        text_generation: u64,
        channel: Weak<RTCDataChannel>,
    },
}

impl Carrier {
    fn label(&self) -> &'static str {
        match self {
            Self::Control { .. } => "CONTROL",
            Self::Text { .. } => "TEXT",
        }
    }

    fn is_valid(
        &self,
        input: &crate::features::host::input::Receiver,
        report_target: &ReportTarget,
    ) -> bool {
        match self {
            Self::Control {
                stream_id,
                input_generation,
            } => input.generation(*stream_id) == Some(*input_generation),
            Self::Text {
                text_generation,
                channel,
            } => {
                let routes = report_target.borrow();
                routes.text_generation == *text_generation
                    && routes
                        .text
                        .as_ref()
                        .is_some_and(|current| current.ptr_eq(channel))
            }
        }
    }
}

enum Work {
    ControlResponse { bytes: Vec<u8>, handshake: bool },
    SessionRequest { bytes: Vec<u8>, quit_capture: bool },
    MicrophonePolicy(publisher::MicrophonePolicy),
    SystemControl(i32, Option<u32>),
}

struct DrawWork {
    carrier: Carrier,
    annotation_generation: u64,
    text: Weak<RTCDataChannel>,
    request: publisher::DrawRequest,
    at: std::time::Instant,
}

struct SharedIngress {
    input: crate::features::host::input::Receiver,
    clipboard: crate::features::host::clipboard::Receiver,
    files: crate::features::host::files::Receiver,
    annotation: crate::features::host::annotation::Receiver,
    privacy_screen: crate::features::host::privacy_screen::PrivacyScreen,
    report_target: ReportTarget,
    cancel: CancellationToken,
    work_tx: mpsc::UnboundedSender<(Carrier, Work)>,
    privacy_tx: mpsc::Sender<(Carrier, publisher::PrivateScreenRequest)>,
    screensaver_tx: mpsc::Sender<(Carrier, publisher::UpdateScreenSaverRequest)>,
    draw_tx: mpsc::Sender<DrawWork>,
}

impl SharedIngress {
    fn dispatch_pb(
        &self,
        carrier: Carrier,
        clipboard_generation: Option<u64>,
        text_channel: Option<&Arc<RTCDataChannel>>,
        bytes: &[u8],
    ) -> Result<()> {
        match publisher::classify(bytes)? {
            Incoming::Ignored => Ok(()),
            Incoming::Clipboard => {
                self.clipboard.receive_pb(clipboard_generation, bytes)?;
                Ok(())
            }
            Incoming::InputAction(event) => {
                let stream = match &carrier {
                    Carrier::Control { stream_id, .. } => Some(*stream_id),
                    Carrier::Text { .. } => None,
                };
                self.input.enqueue_action(stream, event);
                Ok(())
            }
            Incoming::SystemControl(action, value) => {
                self.work_tx
                    .send((carrier, Work::SystemControl(action, value)))
                    .context("host system control queue closed")?;
                Ok(())
            }
            Incoming::Draw(request) => {
                let text = match text_channel {
                    Some(channel) => Arc::clone(channel),
                    None => self
                        .report_target
                        .borrow()
                        .text
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .context("批注回执通道尚未就绪")?,
                };
                if let Some(annotation_generation) = self.annotation.generation(&text) {
                    if let crate::features::stream_control::annotation::wire::PbDrawRequestKind::Toggle(
                        toggle,
                    ) = &request.command
                    {
                        tracing::info!(
                            enabled = toggle.enable,
                            carrier = carrier.label(),
                            "host annotation request received"
                        );
                    }
                    self.draw_tx
                        .try_send(DrawWork {
                            carrier,
                            annotation_generation,
                            text: Arc::downgrade(&text),
                            request,
                            at: std::time::Instant::now(),
                        })
                        .map_err(|_| anyhow::anyhow!("批注请求队列不可用"))?;
                }
                Ok(())
            }
            Incoming::PrivateScreen(req) => {
                if let Err(error) = self.privacy_tx.try_send((carrier, req)) {
                    tracing::warn!(%error, "host privacy screen queue full or closed");
                }
                Ok(())
            }
            Incoming::UpdateScreenSaver(req) => {
                if let Err(error) = self.screensaver_tx.try_send((carrier, req)) {
                    tracing::warn!(%error, "host screensaver queue full or closed");
                }
                Ok(())
            }
            Incoming::MicrophonePolicy(policy) => {
                tracing::info!(
                    enabled = policy.enabled,
                    carrier = carrier.label(),
                    "host microphone policy RPC received"
                );
                self.work_tx
                    .send((carrier, Work::MicrophonePolicy(policy)))
                    .context("host microphone policy queue closed")?;
                Ok(())
            }
            Incoming::Session {
                operation,
                quit_capture,
            } => {
                tracing::debug!(
                    operation,
                    carrier = carrier.label(),
                    bytes = bytes.len(),
                    "host session message received"
                );
                self.work_tx
                    .send((
                        carrier,
                        Work::SessionRequest {
                            bytes: bytes.to_vec(),
                            quit_capture,
                        },
                    ))
                    .context("host session queue closed")?;
                Ok(())
            }
            Incoming::Control(responses) => {
                if let Some(caps) = responses.files {
                    self.files.capabilities(caps);
                }
                if let Some(level) = responses.private_screen_level {
                    self.privacy_screen.set_peer_level(level);
                }
                self.report_target
                    .send_if_modified(|routes| routes.received(&responses));
                for response in responses.messages {
                    self.work_tx
                        .send((
                            carrier.clone(),
                            Work::ControlResponse {
                                bytes: response,
                                handshake: responses.handshake_request,
                            },
                        ))
                        .context("host control response queue closed")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct TextPbReceiver(Arc<SharedIngress>);

impl TextPbReceiver {
    pub(super) fn receive(
        &self,
        text_generation: u64,
        clipboard_generation: u64,
        channel: &Arc<RTCDataChannel>,
        bytes: &[u8],
    ) -> Result<()> {
        if self.0.cancel.is_cancelled() {
            return Ok(());
        }
        let carrier = Carrier::Text {
            text_generation,
            channel: Arc::downgrade(channel),
        };
        if !carrier.is_valid(&self.0.input, &self.0.report_target) {
            return Ok(());
        }
        self.0
            .dispatch_pb(carrier, Some(clipboard_generation), Some(channel), bytes)
    }
}

pub(super) struct HostIngress {
    pub input: crate::features::host::input::Receiver,
    pub microphone: crate::features::host::microphone::Receiver,
    pub audio: crate::features::host::audio::Audio,
    pub clipboard: crate::features::host::clipboard::Receiver,
    pub files: crate::features::host::files::Receiver,
    pub annotation: crate::features::host::annotation::Receiver,
    pub screens: Arc<tokio::sync::Mutex<screens::Screens>>,
    pub system_controls: crate::features::host::system_controls::SystemControls,
    pub privacy_screen: crate::features::host::privacy_screen::PrivacyScreen,
    pub report_target: ReportTarget,
    pub kcp: UuKcpControl,
    pub cancel: CancellationToken,
}

impl HostIngress {
    pub fn start(self) -> (ControlReceiver, TextPbReceiver, tokio::task::JoinHandle<()>) {
        let Self {
            input,
            microphone,
            audio,
            clipboard,
            files,
            annotation,
            screens,
            system_controls,
            privacy_screen,
            report_target,
            kcp,
            cancel,
        } = self;
        let (work_tx, mut work_rx) = mpsc::unbounded_channel::<(Carrier, Work)>();
        let (privacy_tx, mut privacy_rx) =
            mpsc::channel::<(Carrier, publisher::PrivateScreenRequest)>(4);
        let (screensaver_tx, mut screensaver_rx) =
            mpsc::channel::<(Carrier, publisher::UpdateScreenSaverRequest)>(8);
        let (draw_tx, mut draw_rx) = mpsc::channel::<DrawWork>(64);

        let shared = Arc::new(SharedIngress {
            input: input.clone(),
            clipboard,
            files: files.clone(),
            annotation: annotation.clone(),
            privacy_screen: privacy_screen.clone(),
            report_target: report_target.clone(),
            cancel: cancel.clone(),
            work_tx,
            privacy_tx,
            screensaver_tx,
            draw_tx,
        });

        let text_receiver = TextPbReceiver(Arc::clone(&shared));
        let control_shared = Arc::clone(&shared);
        let control_receiver: ControlReceiver = Arc::new(move |stream_id, bytes| {
            if control_shared.cancel.is_cancelled() {
                return Ok(());
            }
            let Some(input_generation) = control_shared.input.generation(stream_id) else {
                return Ok(());
            };
            if control_shared.input.receive(stream_id, bytes)? {
                return Ok(());
            }
            match control_shared.files.receive_control(bytes) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "host CONTROL file request rejected");
                    return Ok(());
                }
            }
            control_shared.dispatch_pb(
                Carrier::Control {
                    stream_id,
                    input_generation,
                },
                None,
                None,
                bytes,
            )
        });

        let control_kcp = kcp;
        let control_stop = cancel.clone();
        let response_input = input.clone();
        let response_files = files;
        let response_annotation = annotation.clone();
        let control_screens = screens;
        let control_target = report_target.clone();

        let draw_stop = cancel.clone();
        let draw_input = input.clone();
        let draw_target = report_target.clone();

        let screensaver_stop = cancel.clone();
        let screensaver_input = input.clone();
        let screensaver_privacy = privacy_screen.clone();
        let screensaver_target = report_target.clone();

        let privacy_stop = cancel;
        let privacy_input = input;
        let privacy_target = report_target;
        let privacy_rpc = privacy_screen.clone();

        // Separate bounded business work: multi-second enhanced privacy display
        // switches must never head-of-line block ECHO handshakes/heartbeats or RPCs.
        let privacy_responses = async move {
            loop {
                let item = tokio::select! {
                    _ = privacy_stop.cancelled() => break,
                    item = privacy_rx.recv() => item,
                };
                let Some((carrier, req)) = item else {
                    break;
                };
                if !carrier.is_valid(&privacy_input, &privacy_target) {
                    continue;
                }
                // Never drop an in-flight display transition mid-CCD-switch;
                // handle_setting_request checks `closed` after each await and rolls back cleanly.
                let (code, req_type, cur_type) = privacy_rpc
                    .handle_setting_request(req.privacy_type, &req.setting_source)
                    .await;
                if !carrier.is_valid(&privacy_input, &privacy_target) || privacy_stop.is_cancelled()
                {
                    continue;
                }
                if let Err(error) = channels::send_setting_response(
                    &privacy_target,
                    req.response(code, req_type, cur_type),
                )
                .await
                {
                    tracing::warn!(%error, carrier = carrier.label(), "host privacy screen response failed");
                }
            }
        };

        // Separate bounded business work: slow HTTP screensaver downloads must
        // never head-of-line block heartbeats, ECHO handshakes, or RPCs.
        let screensaver_responses = async move {
            loop {
                let item = tokio::select! {
                    _ = screensaver_stop.cancelled() => break,
                    item = screensaver_rx.recv() => item,
                };
                let Some((carrier, req)) = item else {
                    break;
                };
                if !carrier.is_valid(&screensaver_input, &screensaver_target) {
                    continue;
                }
                let code = tokio::select! {
                    _ = screensaver_stop.cancelled() => break,
                    code = screensaver_privacy.handle_update_screensaver() => code,
                };
                if !carrier.is_valid(&screensaver_input, &screensaver_target)
                    || screensaver_stop.is_cancelled()
                {
                    continue;
                }
                if let Err(error) =
                    channels::send_setting_response(&screensaver_target, req.response(code)).await
                {
                    tracing::warn!(%error, carrier = carrier.label(), "host screensaver response failed");
                }
            }
        };

        // Separate bounded business work: starting the overlay must not delay
        // heartbeats, display replies, or the synchronous input path.
        let draw_responses = async move {
            loop {
                let work = tokio::select! {
                    _ = draw_stop.cancelled() => break,
                    work = draw_rx.recv() => work,
                };
                let Some(work) = work else {
                    break;
                };
                if work.at.elapsed() >= std::time::Duration::from_secs(2)
                    || !work.carrier.is_valid(&draw_input, &draw_target)
                {
                    continue;
                }
                let Some(text) = work.text.upgrade() else {
                    continue;
                };
                if let Err(error) = annotation
                    .receive_official(&text, work.request, work.annotation_generation)
                    .await
                {
                    tracing::warn!(%error, carrier = work.carrier.label(), "host annotation request failed");
                }
            }
        };

        let response_work = async move {
            loop {
                let item = tokio::select! {
                    _ = control_stop.cancelled() => break,
                    item = work_rx.recv() => item,
                };
                let Some((carrier, work)) = item else {
                    break;
                };
                if !carrier.is_valid(&response_input, &control_target) {
                    continue;
                }
                let (messages, setting_response, handshake, is_mic_policy) = match work {
                    Work::ControlResponse { bytes, handshake } => {
                        (vec![bytes], false, handshake, false)
                    }
                    Work::MicrophonePolicy(policy) => {
                        let result = microphone.policy(policy.enabled).await;
                        if let Err(error) = &result {
                            tracing::warn!(%error, carrier = carrier.label(), "host microphone request failed");
                        }
                        let reply = policy.response(
                            result
                                .as_ref()
                                .err()
                                .map_or(0, crate::features::host::microphone::error_code),
                        );
                        (vec![reply], true, false, true)
                    }
                    Work::SystemControl(action, value) => {
                        system_controls.handle_action(action, value).await;
                        continue;
                    }
                    Work::SessionRequest {
                        bytes,
                        quit_capture,
                    } => {
                        if quit_capture {
                            // Exit privacy screen BEFORE receive_session invokes
                            // screens.quit_capture() / displays.rollback_preparation()
                            // so overlays and physical monitors tear down in order.
                            privacy_screen.on_capture_quit().await;
                        }
                        let (result, cursor_capture, latest_entitlements) = {
                            let mut state = tokio::select! {
                                _ = control_stop.cancelled() => break,
                                state = control_screens.lock() => state,
                            };
                            if !carrier.is_valid(&response_input, &control_target) {
                                continue;
                            }
                            let result =
                                publisher::receive_session(&mut state, &bytes, false).await;
                            (result, state.cursor_capture(), state.current_entitlements())
                        };
                        privacy_screen.on_cursor_capture_changed(cursor_capture);
                        privacy_screen.update_entitlements(latest_entitlements);
                        match result {
                            Ok(responses) => {
                                if let Some(caps) = responses.files {
                                    response_files.capabilities(caps);
                                }
                                if let Some(level) = responses.private_screen_level {
                                    privacy_screen.set_peer_level(level);
                                }
                                if let Some(active) = responses.media_active {
                                    audio.set_media_allowed(active);
                                    response_annotation.viewing(active);
                                    microphone.set_viewing(active);
                                    privacy_screen.set_viewing_active(active);
                                    if active {
                                        system_controls.on_capture_started();
                                        let privacy = privacy_screen.clone();
                                        crate::spawn_boxed(async move {
                                            privacy.on_viewing_ready().await;
                                        });
                                    }
                                }
                                if responses.video_paused {
                                    // Video -> Audio-Only (STOP_CAPTURE -1): exit active privacy screen
                                    // without muting audio, and reset auto_restored so returning to Video re-syncs.
                                    response_annotation.viewing(false);
                                    privacy_screen.on_capture_quit().await;
                                }
                                if responses.quit_capture {
                                    microphone.set_viewing(false);
                                    microphone.transport_lost();
                                    response_input.transport_lost();
                                    privacy_screen.on_capture_quit().await;
                                    system_controls.on_capture_quit();
                                }
                                control_target
                                    .send_if_modified(|routes| routes.received(&responses));
                                (responses.messages, true, false, false)
                            }
                            Err(error) => {
                                tracing::warn!(%error, carrier = carrier.label(), "host session message rejected");
                                continue;
                            }
                        }
                    }
                };
                for bytes in messages {
                    if !carrier.is_valid(&response_input, &control_target)
                        || control_stop.is_cancelled()
                    {
                        break;
                    }
                    let result = if setting_response {
                        channels::send_setting_response(&control_target, bytes).await
                    } else {
                        match &carrier {
                            Carrier::Control {
                                stream_id,
                                input_generation,
                            } => {
                                let id = *stream_id;
                                let generation = *input_generation;
                                // Mixed KCP can deliver the initial request between bind
                                // and on_open. Keep its reply until that exact channel
                                // opens; do not drop it or wait for the HID executor.
                                let mut routes = control_target.subscribe();
                                let channel = loop {
                                    if response_input.generation(id) != Some(generation) {
                                        break None;
                                    }
                                    let channel = routes
                                        .borrow_and_update()
                                        .control
                                        .as_ref()
                                        .and_then(Weak::upgrade)
                                        .filter(|channel| channel.id() == id);
                                    if channel.is_some() {
                                        break channel;
                                    }
                                    tokio::select! {
                                        _ = control_stop.cancelled() => break None,
                                        result = routes.changed() => if result.is_err() { break None; },
                                    }
                                };
                                let Some(channel) = channel else {
                                    continue;
                                };
                                // Reply via the negotiated carrier, never replay across carriers.
                                let result = control_kcp.send_control(&channel, bytes).await;
                                if result.is_ok() && handshake {
                                    tracing::debug!(
                                        stream_id = id,
                                        "host CONTROL handshake response submitted"
                                    );
                                    control_target.send_if_modified(|routes| {
                                        if response_input.generation(id) != Some(generation)
                                            || routes.handshake_answered
                                            || !routes.control.as_ref().is_some_and(|current| {
                                                current.ptr_eq(&Arc::downgrade(&channel))
                                            })
                                        {
                                            return false;
                                        }
                                        routes.handshake_answered = true;
                                        routes.revision = routes.revision.wrapping_add(1);
                                        true
                                    });
                                }
                                result
                            }
                            Carrier::Text { .. } => {
                                channels::send_setting_response(&control_target, bytes).await
                            }
                        }
                    };
                    if let Err(error) = result {
                        if is_mic_policy {
                            microphone.transport_lost();
                        }
                        tracing::warn!(%error, carrier = carrier.label(), "host business response failed");
                    }
                }
            }
        };

        let worker = crate::spawn_boxed(async move {
            tokio::join!(
                response_work,
                draw_responses,
                screensaver_responses,
                privacy_responses
            );
        });
        (control_receiver, text_receiver, worker)
    }
}
