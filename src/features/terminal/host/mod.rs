//! Host-side Remote Terminal protocol handler on `BINARY_DATA_CHANNEL`.

pub(crate) mod agent;
#[cfg(windows)]
pub(crate) mod auth;
#[cfg(not(windows))]
#[path = "auth_unix.rs"]
pub(crate) mod auth;
#[cfg(windows)]
mod conpty;
#[cfg(not(windows))]
#[path = "pty_unix.rs"]
mod conpty;
#[cfg(windows)]
pub(crate) mod daemon;
pub(crate) mod store;

use crate::features::host::Lease;
use crate::features::terminal::protocol::{
    CodeMessagePayload, ExitPayload, Frame, FrameType, KillSessionPayload, NativeMessage,
    OPTION_CLI_MUX, OpenPayload, Packet, ResizePayload, SignalPayload, TerminalPb, UnlockPayload,
};
use agent::{AgentCommand, Backend, CommandResult};
use anyhow::{Context, Result};
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use store::StoreEvent;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

// Keep each TERM frame safely under libwebrtc/official 4.51's 256 KiB SCTP max-message-size.
const STDOUT_CHUNK_MAX: usize = 240 * 1024;
const HOST_BUFFER_LIMIT: usize = 8 * 1024 * 1024;
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

fn zeroize_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub(crate) struct Receiver {
    channel: Arc<Mutex<Weak<RTCDataChannel>>>,
    incoming: mpsc::UnboundedSender<Vec<u8>>,
    reset_signal: mpsc::UnboundedSender<()>,
}

impl Receiver {
    pub(crate) fn new(
        lease: Lease,
        connected: Arc<AtomicBool>,
        native_extension: bool,
    ) -> (Self, WorkerInput) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let (reset_tx, reset_rx) = mpsc::unbounded_channel();
        let channel = Arc::new(Mutex::new(Weak::new()));
        (
            Self {
                channel: Arc::clone(&channel),
                incoming: incoming_tx,
                reset_signal: reset_tx,
            },
            WorkerInput {
                channel,
                incoming: incoming_rx,
                reset: reset_rx,
                lease,
                connected,
                native_extension,
            },
        )
    }

    pub(crate) fn bind(&self, channel: &Arc<RTCDataChannel>) {
        *lock(&self.channel) = Arc::downgrade(channel);
    }

    pub(crate) fn receive(&self, data: &[u8]) {
        if crate::diagnostics::remote::is_packet(data) || crate::mcp::peer_ext::is_packet(data) {
            return;
        }
        let _ = self.incoming.send(data.to_vec());
    }

    pub(crate) fn close(&self) {
        *lock(&self.channel) = Weak::new();
        let _ = self.reset_signal.send(());
    }

    pub(crate) fn invalidate(&self) {
        let _ = self.reset_signal.send(());
    }
}

pub(crate) struct WorkerInput {
    channel: Arc<Mutex<Weak<RTCDataChannel>>>,
    incoming: mpsc::UnboundedReceiver<Vec<u8>>,
    reset: mpsc::UnboundedReceiver<()>,
    lease: Lease,
    connected: Arc<AtomicBool>,
    native_extension: bool,
}

pub(crate) async fn run(mut input: WorkerInput, stop: CancellationToken) {
    let mut terminal_changes = input.lease.terminal_changes();
    let mut unlocked = false;
    let mut hello_sent = false;
    let mut backend: Option<Backend> = None;
    let mut events_rx: Option<mpsc::UnboundedReceiver<StoreEvent>> = None;

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = input.reset.recv() => {
                unlocked = false;
                hello_sent = false;
                backend = None;
                events_rx = None;
            }
            changed = terminal_changes.changed() => {
                if changed.is_err() || !input.lease.terminal_access() {
                    unlocked = false;
                    hello_sent = false;
                    backend = None;
                    events_rx = None;
                } else {
                    let admin_allowed = input.lease.terminal_admin_access();
                    if let Some(b) = backend.as_ref() {
                        let _ = b.call(AgentCommand::SetAdminAllowed(admin_allowed)).await;
                        if input.native_extension && hello_sent {
                            let _ = send_native_hello(&input.channel, b, admin_allowed).await;
                        }
                        if !admin_allowed {
                            let _ = send_packet(
                                &input.channel,
                                &Packet::Pb(TerminalPb::SessionChanged),
                            )
                            .await;
                        }
                    }
                }
            }
            event = async {
                match events_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(ev) = event else {
                    backend = None;
                    events_rx = None;
                    continue;
                };
                if !allowed(&input.lease, &input.connected) {
                    unlocked = false;
                    hello_sent = false;
                    backend = None;
                    events_rx = None;
                    continue;
                }
                // Do not stream terminal stdout while the desktop is locked and unverified.
                if matches!(ev, StoreEvent::Stdout { .. })
                    && check_gate(&input.lease, &input.connected, unlocked).is_err()
                {
                    continue;
                }
                let is_changed = matches!(ev, StoreEvent::SessionsChanged);
                if let Err(error) = forward_event(&input.channel, ev).await {
                    tracing::debug!(%error, "failed sending host terminal event");
                }
                if is_changed && input.native_extension {
                    if let Some(b) = backend.as_ref() {
                        let _ = send_native_meta(&input.channel, b).await;
                    }
                }
            }
            raw = input.incoming.recv() => {
                let Some(mut raw) = raw else { break };
                let packet = match Packet::decode(&raw) {
                    Ok(packet) => {
                        if matches!(&packet, Packet::Frame(f) if f.kind == FrameType::UnlockReq) {
                            zeroize_bytes(&mut raw);
                        }
                        packet
                    }
                    Err(error) => {
                        tracing::debug!(%error, bytes = raw.len(), "ignoring invalid terminal packet");
                        continue;
                    }
                };
                if let Err(error) = handle_packet(
                    &input.channel,
                    &input.lease,
                    &input.connected,
                    input.native_extension,
                    &mut unlocked,
                    &mut hello_sent,
                    &mut backend,
                    &mut events_rx,
                    packet,
                ).await {
                    tracing::debug!(%error, "host terminal packet handling failed");
                }
            }
        }
    }
    drop(backend);
}

fn allowed(lease: &Lease, connected: &AtomicBool) -> bool {
    lease.terminal_access() && connected.load(Ordering::Acquire)
}

async fn send_packet(channel: &Arc<Mutex<Weak<RTCDataChannel>>>, packet: &Packet) -> Result<()> {
    let encoded = packet.encode()?;
    let ch = lock(channel).upgrade().context("远程终端数据通道未连接")?;
    tokio::time::timeout(SEND_TIMEOUT, async {
        loop {
            anyhow::ensure!(
                ch.ready_state() == RTCDataChannelState::Open,
                "远程终端数据通道未打开"
            );
            if ch.buffered_amount().await + encoded.len() <= HOST_BUFFER_LIMIT {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ch.send(&Bytes::from(encoded)).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("发送远程终端响应超时")??;
    Ok(())
}

async fn send_stdout_chunked(
    channel: &Arc<Mutex<Weak<RTCDataChannel>>>,
    session_id: u32,
    data: &[u8],
) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    for chunk in data.chunks(STDOUT_CHUNK_MAX) {
        let frame = Frame::new(FrameType::Stdout, session_id, chunk.to_vec());
        send_packet(channel, &Packet::Frame(frame)).await?;
    }
    Ok(())
}

async fn forward_event(
    channel: &Arc<Mutex<Weak<RTCDataChannel>>>,
    event: StoreEvent,
) -> Result<()> {
    match event {
        StoreEvent::Stdout { session_id, data } => {
            send_stdout_chunked(channel, session_id, &data).await
        }
        StoreEvent::Exit {
            session_id,
            exit_code,
        } => {
            let frame = Frame::json(FrameType::Exit, session_id, &ExitPayload { exit_code })?;
            send_packet(channel, &Packet::Frame(frame)).await
        }
        StoreEvent::SessionsChanged => {
            send_packet(channel, &Packet::Pb(TerminalPb::SessionChanged)).await
        }
    }
}

fn check_gate(lease: &Lease, connected: &AtomicBool, unlocked: bool) -> Result<(), (i32, String)> {
    if !allowed(lease, connected) {
        return Err((401, "terminal_disabled".to_owned()));
    }
    match auth::check_environment() {
        auth::EnvStatus::Ok => Ok(()),
        auth::EnvStatus::DeviceLocked => {
            if unlocked {
                Ok(())
            } else {
                Err((401, "device_locked".to_owned()))
            }
        }
        auth::EnvStatus::DeviceNotLoggedIn => Err((401, "device_not_logged_in".to_owned())),
        auth::EnvStatus::Failed(msg) => Err((500, msg)),
    }
}

fn ensure_backend<'a>(
    backend: &'a mut Option<Backend>,
    events_rx: &mut Option<mpsc::UnboundedReceiver<StoreEvent>>,
    admin_allowed: bool,
) -> Result<&'a Backend> {
    if backend.is_none() {
        let (b, rx) = Backend::start(admin_allowed)?;
        *backend = Some(b);
        *events_rx = Some(rx);
    }
    Ok(backend.as_ref().unwrap())
}

async fn send_native_hello(
    channel: &Arc<Mutex<Weak<RTCDataChannel>>>,
    backend: &Backend,
    admin_allowed: bool,
) -> Result<()> {
    let shells = match backend.call(AgentCommand::DiscoverShells).await {
        Ok(CommandResult::Shells(shells)) => shells,
        _ => Vec::new(),
    };
    let (elevation_allowed, elevation_available, elevation_reason) =
        agent::elevation_status(admin_allowed);
    send_packet(
        channel,
        &Packet::Native(NativeMessage::Hello {
            version: 1,
            shells,
            elevation_allowed,
            elevation_available,
            elevation_reason,
        }),
    )
    .await?;
    send_native_meta(channel, backend).await
}

async fn send_native_meta(
    channel: &Arc<Mutex<Weak<RTCDataChannel>>>,
    backend: &Backend,
) -> Result<()> {
    let items = match backend.call(AgentCommand::ListNativeMeta).await {
        Ok(CommandResult::NativeMeta(items)) => items,
        _ => return Ok(()),
    };
    send_packet(
        channel,
        &Packet::Native(NativeMessage::SessionsMeta { items }),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_packet(
    channel: &Arc<Mutex<Weak<RTCDataChannel>>>,
    lease: &Lease,
    connected: &AtomicBool,
    native_extension: bool,
    unlocked: &mut bool,
    hello_sent: &mut bool,
    backend: &mut Option<Backend>,
    events_rx: &mut Option<mpsc::UnboundedReceiver<StoreEvent>>,
    packet: Packet,
) -> Result<()> {
    match packet {
        Packet::Native(_) => Ok(()),
        Packet::Pb(TerminalPb::CheckEnvReq { request_id }) => {
            let (code, message) = if !allowed(lease, connected) {
                (
                    5,
                    "被控端未开启远程终端（请在被控端「设置 → 访问权限」中开启「远程终端」）"
                        .to_owned(),
                )
            } else {
                match auth::check_environment() {
                    auth::EnvStatus::Ok => (0, "ok".to_owned()),
                    auth::EnvStatus::DeviceLocked if *unlocked => (0, "ok".to_owned()),
                    other => other.to_check_env_code(),
                }
            };
            send_packet(
                channel,
                &Packet::Pb(TerminalPb::CheckEnvResp {
                    request_id,
                    code,
                    message,
                }),
            )
            .await?;
            if code == 0 && native_extension && !*hello_sent {
                let admin_allowed = lease.terminal_admin_access();
                if let Ok(b) = ensure_backend(backend, events_rx, admin_allowed) {
                    *hello_sent = true;
                    let _ = send_native_hello(channel, b, admin_allowed).await;
                }
            }
            Ok(())
        }
        Packet::Pb(TerminalPb::RenameSessionReq {
            request_id,
            session_id,
            name,
        }) => {
            if let Err((_, msg)) = check_gate(lease, connected, *unlocked) {
                return send_packet(
                    channel,
                    &Packet::Pb(TerminalPb::RenameSessionResp {
                        request_id,
                        session_id,
                        code: 5,
                        message: msg,
                    }),
                )
                .await;
            }
            let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
            match b
                .call(AgentCommand::RenameSession {
                    request_id,
                    session_id,
                    name,
                })
                .await
            {
                Ok(CommandResult::Renamed {
                    request_id,
                    session_id,
                    result,
                }) => {
                    send_packet(
                        channel,
                        &Packet::Pb(TerminalPb::RenameSessionResp {
                            request_id,
                            session_id,
                            code: result.code,
                            message: result.message,
                        }),
                    )
                    .await
                }
                Ok(_) => Ok(()),
                Err(error) => {
                    send_packet(
                        channel,
                        &Packet::Pb(TerminalPb::RenameSessionResp {
                            request_id,
                            session_id,
                            code: 5,
                            message: format!("{error:#}"),
                        }),
                    )
                    .await
                }
            }
        }
        Packet::Pb(_) => Ok(()),
        Packet::Frame(mut frame) => match frame.kind {
            FrameType::UnlockReq => {
                if !allowed(lease, connected) {
                    zeroize_bytes(&mut frame.payload);
                    let resp = Frame::json(
                        FrameType::UnlockResp,
                        0,
                        &CodeMessagePayload::new(2, "unlock_not_available"),
                    )?;
                    return send_packet(channel, &Packet::Frame(resp)).await;
                }
                let parsed = serde_json::from_slice::<UnlockPayload>(&frame.payload);
                zeroize_bytes(&mut frame.payload);
                let Ok(mut payload) = parsed else {
                    let resp = Frame::json(
                        FrameType::UnlockResp,
                        0,
                        &CodeMessagePayload::new(2, "invalid_payload"),
                    )?;
                    return send_packet(channel, &Packet::Frame(resp)).await;
                };
                let outcome = crate::spawn_blocking_boxed(move || {
                    auth::verify_console_password(&mut payload.password)
                })
                .await
                .unwrap_or_else(|_| {
                    auth::UnlockOutcome::Unavailable("unlock_not_available".to_owned())
                });
                if matches!(
                    outcome,
                    auth::UnlockOutcome::Verified | auth::UnlockOutcome::AlreadyUnlocked
                ) {
                    *unlocked = true;
                }
                let (code, message) = outcome.to_wire();
                let resp = Frame::json(
                    FrameType::UnlockResp,
                    0,
                    &CodeMessagePayload::new(code, message),
                )?;
                send_packet(channel, &Packet::Frame(resp)).await?;
                if code == 0 && native_extension && !*hello_sent {
                    let admin_allowed = lease.terminal_admin_access();
                    if let Ok(b) = ensure_backend(backend, events_rx, admin_allowed) {
                        *hello_sent = true;
                        let _ = send_native_hello(channel, b, admin_allowed).await;
                    }
                }
                Ok(())
            }
            FrameType::Open => {
                if let Err((code, message)) = check_gate(lease, connected, *unlocked) {
                    let resp = Frame::json(
                        FrameType::OpenResp,
                        frame.session_id,
                        &CodeMessagePayload::new(code, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(resp)).await;
                }
                let payload: OpenPayload = if frame.payload.is_empty() {
                    OpenPayload {
                        cols: 0,
                        rows: 0,
                        option: String::new(),
                        shell: None,
                        name: None,
                        elevated: false,
                    }
                } else {
                    match serde_json::from_slice(&frame.payload) {
                        Ok(p) => p,
                        Err(_) => {
                            let resp = Frame::json(
                                FrameType::OpenResp,
                                frame.session_id,
                                &CodeMessagePayload::new(400, "invalid_payload"),
                            )?;
                            return send_packet(channel, &Packet::Frame(resp)).await;
                        }
                    }
                };
                // Official 4.51 contract: Open requires non-empty "option":"cli_mux".
                if payload.option.trim() != OPTION_CLI_MUX {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1004, "client_version_too_low"),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                }
                let b = match ensure_backend(backend, events_rx, lease.terminal_admin_access()) {
                    Ok(b) => b,
                    Err(error) => {
                        let resp = Frame::json(
                            FrameType::OpenResp,
                            frame.session_id,
                            &CodeMessagePayload::new(503, format!("{error:#}")),
                        )?;
                        return send_packet(channel, &Packet::Frame(resp)).await;
                    }
                };
                let cols = payload.cols.min(u32::from(u16::MAX)) as u16;
                let rows = payload.rows.min(u32::from(u16::MAX)) as u16;
                match b
                    .call(AgentCommand::Open {
                        session_id: frame.session_id,
                        cols,
                        rows,
                        shell: payload.shell.unwrap_or_default(),
                        name: payload.name.unwrap_or_default(),
                        native_replay: native_extension,
                        elevated: payload.elevated,
                    })
                    .await
                {
                    Ok(CommandResult::Opened(opened)) => {
                        let resp = Frame::json(
                            FrameType::OpenResp,
                            opened.session_id,
                            &CodeMessagePayload::new(opened.code, opened.message),
                        )?;
                        send_packet(channel, &Packet::Frame(resp)).await?;
                        if opened.code == 0 && !opened.replay.is_empty() {
                            send_stdout_chunked(channel, opened.session_id, &opened.replay).await?;
                        }
                        Ok(())
                    }
                    Ok(_) => Ok(()),
                    Err(error) => {
                        let resp = Frame::json(
                            FrameType::OpenResp,
                            frame.session_id,
                            &CodeMessagePayload::new(500, format!("{error:#}")),
                        )?;
                        send_packet(channel, &Packet::Frame(resp)).await
                    }
                }
            }
            FrameType::Stdin => {
                if let Err((_, message)) = check_gate(lease, connected, *unlocked) {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1004, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                }
                let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
                if let Ok(CommandResult::FrameError {
                    session_id,
                    code,
                    message,
                }) = b
                    .call(AgentCommand::Stdin {
                        session_id: frame.session_id,
                        data: frame.payload,
                    })
                    .await
                {
                    let err = Frame::json(
                        FrameType::Error,
                        session_id,
                        &CodeMessagePayload::new(code, message),
                    )?;
                    send_packet(channel, &Packet::Frame(err)).await?;
                }
                Ok(())
            }
            FrameType::Resize => {
                if let Err((_, message)) = check_gate(lease, connected, *unlocked) {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1004, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                }
                let Ok(payload) = serde_json::from_slice::<ResizePayload>(&frame.payload) else {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1002, "invalid_resize_payload"),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                };
                let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
                let cols = payload.cols.min(u32::from(u16::MAX)) as u16;
                let rows = payload.rows.min(u32::from(u16::MAX)) as u16;
                if let Ok(CommandResult::FrameError {
                    session_id,
                    code,
                    message,
                }) = b
                    .call(AgentCommand::Resize {
                        session_id: frame.session_id,
                        cols,
                        rows,
                    })
                    .await
                {
                    let err = Frame::json(
                        FrameType::Error,
                        session_id,
                        &CodeMessagePayload::new(code, message),
                    )?;
                    send_packet(channel, &Packet::Frame(err)).await?;
                }
                Ok(())
            }
            FrameType::Signal => {
                if let Err((_, message)) = check_gate(lease, connected, *unlocked) {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1004, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                }
                let Ok(payload) = serde_json::from_slice::<SignalPayload>(&frame.payload) else {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1003, "invalid_signal_payload"),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                };
                let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
                if let Ok(CommandResult::FrameError {
                    session_id,
                    code,
                    message,
                }) = b
                    .call(AgentCommand::Signal {
                        session_id: frame.session_id,
                        sig: payload.sig,
                    })
                    .await
                {
                    let err = Frame::json(
                        FrameType::Error,
                        session_id,
                        &CodeMessagePayload::new(code, message),
                    )?;
                    send_packet(channel, &Packet::Frame(err)).await?;
                }
                Ok(())
            }
            FrameType::Detach => {
                if let Some(b) = backend.as_ref() {
                    let _ = b
                        .call(AgentCommand::Detach {
                            session_id: frame.session_id,
                        })
                        .await;
                }
                Ok(())
            }
            FrameType::Close => {
                if let Err((_, message)) = check_gate(lease, connected, *unlocked) {
                    let err = Frame::json(
                        FrameType::Error,
                        frame.session_id,
                        &CodeMessagePayload::new(1004, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(err)).await;
                }
                let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
                if let Ok(CommandResult::FrameError {
                    session_id,
                    code,
                    message,
                }) = b
                    .call(AgentCommand::CloseSession {
                        session_id: frame.session_id,
                    })
                    .await
                {
                    let err = Frame::json(
                        FrameType::Error,
                        session_id,
                        &CodeMessagePayload::new(code, message),
                    )?;
                    send_packet(channel, &Packet::Frame(err)).await?;
                }
                Ok(())
            }
            FrameType::ListSessionsReq => {
                if check_gate(lease, connected, *unlocked).is_err() {
                    let resp = Frame::new(FrameType::ListSessionsResp, 0, b"[]".to_vec());
                    return send_packet(channel, &Packet::Frame(resp)).await;
                }
                let b = match ensure_backend(backend, events_rx, lease.terminal_admin_access()) {
                    Ok(b) => b,
                    Err(_) => {
                        let resp = Frame::new(FrameType::ListSessionsResp, 0, b"[]".to_vec());
                        return send_packet(channel, &Packet::Frame(resp)).await;
                    }
                };
                let list = match b.call(AgentCommand::ListSessions).await {
                    Ok(CommandResult::Sessions(list)) => list,
                    _ => Vec::new(),
                };
                let resp = Frame::json(FrameType::ListSessionsResp, 0, &list)?;
                send_packet(channel, &Packet::Frame(resp)).await?;
                if native_extension {
                    let _ = send_native_meta(channel, b).await;
                }
                Ok(())
            }
            FrameType::KillSessionReq => {
                if let Err((_, message)) = check_gate(lease, connected, *unlocked) {
                    let resp = Frame::json(
                        FrameType::KillSessionResp,
                        frame.session_id,
                        &CodeMessagePayload::new(400, message),
                    )?;
                    return send_packet(channel, &Packet::Frame(resp)).await;
                }
                let target_id = if frame.payload.is_empty() {
                    frame.session_id
                } else {
                    match serde_json::from_slice::<KillSessionPayload>(&frame.payload) {
                        Ok(p) if p.session_id > 0 => p.session_id,
                        _ => {
                            let resp = Frame::json(
                                FrameType::KillSessionResp,
                                0,
                                &CodeMessagePayload::new(400, "invalid_kill_session_request"),
                            )?;
                            return send_packet(channel, &Packet::Frame(resp)).await;
                        }
                    }
                };
                if target_id == 0 {
                    let resp = Frame::json(
                        FrameType::KillSessionResp,
                        0,
                        &CodeMessagePayload::new(400, "invalid_kill_session_request"),
                    )?;
                    return send_packet(channel, &Packet::Frame(resp)).await;
                }
                let b = ensure_backend(backend, events_rx, lease.terminal_admin_access())?;
                match b
                    .call(AgentCommand::KillSession {
                        session_id: target_id,
                    })
                    .await
                {
                    Ok(CommandResult::Killed { session_id, result }) => {
                        let resp = Frame::json(
                            FrameType::KillSessionResp,
                            session_id,
                            &CodeMessagePayload::new(result.code, result.message),
                        )?;
                        send_packet(channel, &Packet::Frame(resp)).await
                    }
                    Ok(_) => Ok(()),
                    Err(error) => {
                        let resp = Frame::json(
                            FrameType::KillSessionResp,
                            target_id,
                            &CodeMessagePayload::new(400, format!("{error:#}")),
                        )?;
                        send_packet(channel, &Packet::Frame(resp)).await
                    }
                }
            }
            _ => Ok(()),
        },
    }
}
