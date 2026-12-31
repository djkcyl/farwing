//! One CONTROL business ingress shared by SCTP and mixed KCP.
//! Transport callbacks validate their binding, then use this same receiver.
//! Input remains synchronous; file, display and annotation keep their owners.
use super::{ReportTarget, channels, screens};
use crate::transport::uu_kcp::{ControlReceiver, UuKcpControl};
use anyhow::Context;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct ControlIngress {
    pub input: crate::features::host::input::Receiver,
    pub microphone: crate::features::host::microphone::Receiver,
    pub files: crate::features::host::files::Receiver,
    pub annotation: crate::features::host::annotation::Receiver,
    pub screens: Arc<tokio::sync::Mutex<screens::Screens>>,
    pub system_controls: crate::features::host::system_controls::SystemControls,
    pub privacy_screen: crate::features::host::privacy_screen::PrivacyScreen,
    pub report_target: ReportTarget,
    pub kcp: UuKcpControl,
    pub cancel: CancellationToken,
}
impl ControlIngress {
    pub fn start(self) -> (ControlReceiver, tokio::task::JoinHandle<()>) {
        let Self {
            input,
            microphone,
            files,
            annotation,
            screens,
            system_controls,
            privacy_screen,
            report_target,
            kcp,
            cancel,
        } = self;
        enum ControlWork {
            Response { bytes: Vec<u8>, handshake: bool },
            SessionRequest(Vec<u8>),
            MicrophonePolicy(crate::features::stream_control::publisher::MicrophonePolicy),
            SystemControl(i32, Option<u32>),
        }
        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<(u16, u64, ControlWork)>();
        let (privacy_tx, mut privacy_rx) = mpsc::channel::<(
            u16,
            u64,
            crate::features::stream_control::publisher::PrivateScreenRequest,
        )>(4);
        let (screensaver_tx, mut screensaver_rx) = mpsc::channel::<(
            u16,
            u64,
            crate::features::stream_control::publisher::UpdateScreenSaverRequest,
        )>(8);
        struct DrawWork {
            stream: u16,
            input_generation: u64,
            annotation_generation: u64,
            text: std::sync::Weak<webrtc::data_channel::RTCDataChannel>,
            request: crate::features::stream_control::publisher::DrawRequest,
            at: std::time::Instant,
        }
        let (draw_tx, mut draw_rx) = mpsc::channel::<DrawWork>(64);
        let control_annotation = annotation.clone();
        let control_stop = cancel.clone();
        let control_target = report_target.clone();
        let control_input = input.clone();
        let control_files = files.clone();
        let control_privacy = privacy_screen.clone();
        let control_receiver: crate::transport::uu_kcp::ControlReceiver = Arc::new(
            move |stream_id, bytes| {
                if control_stop.is_cancelled() {
                    return Ok(());
                }
                let Some(generation) = control_input.generation(stream_id) else {
                    return Ok(());
                };
                if control_input.receive(stream_id, bytes)? {
                    return Ok(());
                }
                match control_files.receive_control(bytes) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "host CONTROL file request rejected");
                        return Ok(());
                    }
                }
                if bytes.len() <= 128 * 1024 {
                    if let Some(request) =
                        crate::features::stream_control::publisher::draw_request(bytes)?
                    {
                        let text = control_target
                            .borrow()
                            .text
                            .as_ref()
                            .and_then(std::sync::Weak::upgrade)
                            .context("批注回执通道尚未就绪")?;
                        if let Some(annotation_generation) = control_annotation.generation(&text) {
                            if let crate::features::stream_control::annotation::wire::PbDrawRequestKind::Toggle(toggle) = &request.command {
                                tracing::info!(enabled=toggle.enable, carrier="CONTROL", "host annotation request received");
                            }
                            draw_tx
                                .try_send(DrawWork {
                                    stream: stream_id,
                                    input_generation: generation,
                                    annotation_generation,
                                    text: Arc::downgrade(&text),
                                    request,
                                    at: std::time::Instant::now(),
                                })
                                .map_err(|_| anyhow::anyhow!("批注请求队列不可用"))?;
                        }
                        return Ok(());
                    }
                }
                if let Some((action, value)) =
                    crate::features::stream_control::publisher::system_control_action(bytes)?
                {
                    control_tx
                        .send((
                            stream_id,
                            generation,
                            ControlWork::SystemControl(action, value),
                        ))
                        .context("host CONTROL system control queue closed")?;
                    return Ok(());
                }
                if let Some(req) =
                    crate::features::stream_control::publisher::private_screen_request(bytes)?
                {
                    if let Err(error) = privacy_tx.try_send((stream_id, generation, req)) {
                        tracing::warn!(%error, "host CONTROL privacy screen queue full or closed");
                    }
                    return Ok(());
                }
                if let Some(req) =
                    crate::features::stream_control::publisher::update_screen_saver_request(bytes)?
                {
                    if let Err(error) = screensaver_tx.try_send((stream_id, generation, req)) {
                        tracing::warn!(%error, "host CONTROL screensaver queue full or closed");
                    }
                    return Ok(());
                }
                if let Some(policy) =
                    crate::features::stream_control::publisher::microphone_policy(bytes)?
                {
                    tracing::info!(
                        enabled = policy.enabled,
                        carrier = "CONTROL",
                        "host microphone policy RPC received"
                    );
                    control_tx
                        .send((stream_id, generation, ControlWork::MicrophonePolicy(policy)))
                        .context("host CONTROL microphone policy queue closed")?;
                    return Ok(());
                }
                if let Some(operation) =
                    crate::features::stream_control::publisher::session_request(bytes)?
                {
                    tracing::info!(operation, carrier = "CONTROL", "host session RPC received");
                    // KCP delivery is synchronous. Reuse the response worker to
                    // serialize display/settings work without blocking ACK/input
                    // delivery or spawning an unordered task for each request.
                    control_tx
                        .send((
                            stream_id,
                            generation,
                            ControlWork::SessionRequest(bytes.to_vec()),
                        ))
                        .context("host CONTROL session RPC queue closed")?;
                    return Ok(());
                }
                let responses = crate::features::stream_control::publisher::receive_control(bytes)?;
                if let Some(caps) = responses.files {
                    control_files.capabilities(caps);
                }
                if let Some(level) = responses.private_screen_level {
                    control_privacy.set_peer_level(level);
                }
                control_target.send_if_modified(|routes| routes.received(&responses));
                for response in responses.messages {
                    control_tx
                        .send((
                            stream_id,
                            generation,
                            ControlWork::Response {
                                bytes: response,
                                handshake: responses.handshake_request,
                            },
                        ))
                        .context("host CONTROL response queue closed")?;
                }
                Ok(())
            },
        );
        let control_kcp = kcp.clone();
        let control_stop = cancel.clone();
        let response_input = input.clone();
        let response_files = files;
        let control_screens = screens.clone();
        let control_target = report_target.clone();
        let draw_stop = cancel.clone();
        let draw_input = input.clone();
        let screensaver_stop = cancel.clone();
        let screensaver_input = input.clone();
        let screensaver_privacy = privacy_screen.clone();
        let screensaver_target = report_target.clone();
        let privacy_stop = cancel.clone();
        let privacy_input = input.clone();
        let privacy_target = report_target.clone();
        let privacy_rpc = privacy_screen.clone();
        // Separate bounded business work: multi-second enhanced privacy display
        // switches must never head-of-line block CONTROL ECHO handshakes/heartbeats.
        let privacy_responses = async move {
            loop {
                let item = tokio::select! {
                    _ = privacy_stop.cancelled() => break,
                    item = privacy_rx.recv() => item,
                };
                let Some((id, generation, req)) = item else {
                    break;
                };
                if privacy_input.generation(id) != Some(generation) {
                    continue;
                }
                // Never drop an in-flight display transition mid-CCD-switch;
                // handle_setting_request checks `closed` after each await and rolls back cleanly.
                let (code, req_type, cur_type) = privacy_rpc
                    .handle_setting_request(req.privacy_type, &req.setting_source)
                    .await;
                if privacy_input.generation(id) != Some(generation) || privacy_stop.is_cancelled() {
                    continue;
                }
                if let Err(error) = channels::send_setting_response(
                    &privacy_target,
                    req.response(code, req_type, cur_type),
                )
                .await
                {
                    tracing::warn!(%error, "host CONTROL privacy screen response failed");
                }
            }
        };
        // Separate bounded business work: slow HTTP screensaver downloads must
        // never head-of-line block CONTROL heartbeats, ECHO handshakes, or RPCs.
        let screensaver_responses = async move {
            loop {
                let item = tokio::select! {
                    _ = screensaver_stop.cancelled() => break,
                    item = screensaver_rx.recv() => item,
                };
                let Some((id, generation, req)) = item else {
                    break;
                };
                if screensaver_input.generation(id) != Some(generation) {
                    continue;
                }
                let code = tokio::select! {
                    _ = screensaver_stop.cancelled() => break,
                    code = screensaver_privacy.handle_update_screensaver() => code,
                };
                if screensaver_input.generation(id) != Some(generation)
                    || screensaver_stop.is_cancelled()
                {
                    continue;
                }
                if let Err(error) =
                    channels::send_setting_response(&screensaver_target, req.response(code)).await
                {
                    tracing::warn!(%error, "host CONTROL screensaver response failed");
                }
            }
        };
        // Separate bounded business work: starting the overlay must not delay
        // CONTROL heartbeats, display replies, or the synchronous input path.
        let draw_responses = async move {
            loop {
                let work =
                    tokio::select! { _=draw_stop.cancelled()=>break, work=draw_rx.recv()=>work };
                let Some(work) = work else {
                    break;
                };
                if work.at.elapsed() >= std::time::Duration::from_secs(2)
                    || draw_input.generation(work.stream) != Some(work.input_generation)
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
                    tracing::warn!(%error, "host CONTROL annotation request failed");
                }
            }
        };
        let response_work = async move {
            loop {
                let item = tokio::select! { _=control_stop.cancelled()=>break, item=control_rx.recv()=>item };
                let Some((id, generation, work)) = item else {
                    break;
                };
                if response_input.generation(id) != Some(generation) {
                    continue;
                }
                let (messages, setting_response, handshake, is_mic_policy) = match work {
                    ControlWork::Response { bytes, handshake } => {
                        (vec![bytes], false, handshake, false)
                    }
                    ControlWork::MicrophonePolicy(policy) => {
                        let result = microphone.policy(policy.enabled).await;
                        if let Err(error) = &result {
                            tracing::warn!(%error, "host CONTROL microphone request failed");
                        }
                        let reply = policy.response(
                            result
                                .as_ref()
                                .err()
                                .map_or(0, crate::features::host::microphone::error_code),
                        );
                        (vec![reply], true, false, true)
                    }
                    ControlWork::SystemControl(action, value) => {
                        system_controls.handle_action(action, value).await;
                        continue;
                    }
                    ControlWork::SessionRequest(bytes) => {
                        let mut state = tokio::select! {
                            _ = control_stop.cancelled() => break,
                            state = control_screens.lock() => state,
                        };
                        if response_input.generation(id) != Some(generation) {
                            continue;
                        }
                        let result = crate::features::stream_control::publisher::receive_session(
                            &mut state, &bytes, false,
                        )
                        .await;
                        privacy_screen.on_cursor_capture_changed(state.cursor_capture());
                        privacy_screen.update_entitlements(state.current_entitlements());
                        match result {
                            Ok(responses) => {
                                if let Some(caps) = responses.files {
                                    response_files.capabilities(caps);
                                }
                                control_target
                                    .send_if_modified(|routes| routes.received(&responses));
                                (responses.messages, true, false, false)
                            }
                            Err(error) => {
                                tracing::warn!(%error, "host CONTROL session RPC failed");
                                continue;
                            }
                        }
                    }
                };
                for bytes in messages {
                    if response_input.generation(id) != Some(generation)
                        || control_stop.is_cancelled()
                    {
                        break;
                    }
                    let result = if setting_response {
                        channels::send_setting_response(&control_target, bytes).await
                    } else {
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
                                .and_then(std::sync::Weak::upgrade)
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
                    };
                    if let Err(error) = result {
                        if is_mic_policy {
                            microphone.transport_lost();
                        }
                        tracing::warn!(%error,"host CONTROL response failed");
                    }
                }
            }
        };
        let control_responses = crate::spawn_boxed(async move {
            tokio::join!(
                response_work,
                draw_responses,
                screensaver_responses,
                privacy_responses
            );
        });
        (control_receiver, control_responses)
    }
}
