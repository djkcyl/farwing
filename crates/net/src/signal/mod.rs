//! Realtime socket lifecycle, independent of session negotiation and media.
//!
//! The worker owns the WebSocket: ticket/resume authentication, heartbeat,
//! resume-token refresh, request bookkeeping and reconnection. A physical
//! reconnect resumes the same server-side presence or session and never
//! replays queued messages from the previous socket.

use crate::ws::{IO_STAGE_TIMEOUT, Socket, connect_socket, realtime_request};
use anyhow::{Context, Result, anyhow};
use farwing_protocol::realtime::{self, Envelope, Hello, ResumeRefreshAck, close, types};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

mod direct;
mod node_probe;
pub mod router;

pub use direct::DirectStream;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RETRY_DELAY_MS: f64 = 25_000.0;
const RESUME_CHECK_INTERVAL: Duration =
    Duration::from_secs(farwing_protocol::timing::RESUME_CHECK_INTERVAL_S);
const RESUME_MAX_AGE: Duration = Duration::from_secs(farwing_protocol::timing::RESUME_MAX_AGE_S);
type Reader = SplitStream<Socket>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketState {
    Connecting,
    Connected,
    Reconnecting,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalRole {
    Presence,
    Controller,
}

/// Runs on the socket reader. Hand off work without blocking it.
pub type SignalPushHandler = Arc<dyn Fn(&Envelope) + Send + Sync>;

/// Endpoints and trust settings approved by the client before opening the socket.
pub struct Connect {
    pub endpoints: Vec<String>,
    pub tls: Arc<rustls::ClientConfig>,
    pub ticket: String,
    pub retry_delay_ms: u32,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum Failure {
    #[error("realtime socket failed: {0}")]
    Socket(String),
    #[error("server closed connection: {0}")]
    Closed(String),
    #[error("server rejected connection: {0}")]
    Rejected(String),
    #[error("session ended: {0}")]
    Kicked(String),
    #[error("host disconnected")]
    PublisherDisconnected,
    #[error("presence lost: {0}")]
    PresenceLost(Box<Failure>),
    #[error("{0}")]
    Other(String),
    #[error("presence closed")]
    PresenceClosed,
    #[error("presence not ready")]
    PresenceNotReady,
    #[error("no server connection")]
    Offline,
    #[error("direct connection lost")]
    DirectLost,
    #[error("direct connection timed out")]
    DirectTimeout,
}

pub struct Retry(mpsc::UnboundedSender<Command>);

impl Retry {
    pub fn now(&self) {
        let _ = self.0.send(Command::Retry);
    }
}

/// What the worker delivers to the session owner.
#[derive(Clone)]
pub enum Incoming {
    /// A (re)connection completed with the server's `hello`.
    Opened(Box<Hello>),
    Message(Envelope),
}

enum Command {
    Send(Envelope),
    SendConnected(Envelope, oneshot::Sender<Result<()>>),
    Retry,
    Close,
}

pub struct SignalTransport {
    commands: mpsc::UnboundedSender<Command>,
    packets: mpsc::UnboundedReceiver<Result<Incoming>>,
    state: watch::Receiver<SocketState>,
    task: Option<JoinHandle<()>>,
    /// A presence connection: the controller sessions it carries.
    carried: Option<Arc<Carried>>,
}

/// Controller sessions carried by a presence connection
/// (`docs/protocol/v2-design.md` §11). The socket worker hands their
/// envelopes, and the replies to their requests, to them instead of to the
/// host session.
#[derive(Default)]
struct Carried {
    sessions: std::sync::Mutex<
        std::collections::HashMap<String, mpsc::UnboundedSender<Result<Incoming>>>,
    >,
    /// Request ID → carried session that sent it.
    requests: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl Carried {
    fn sessions(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        std::collections::HashMap<String, mpsc::UnboundedSender<Result<Incoming>>>,
    > {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn requests(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, String>> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hand `incoming` to the carried session it belongs to; give it back
    /// when it belongs to the host session.
    fn route(&self, incoming: Incoming) -> std::result::Result<(), Incoming> {
        let Incoming::Message(envelope) = &incoming else {
            return Err(incoming);
        };
        let sid = match envelope.sid.clone() {
            Some(sid) if self.sessions().contains_key(&sid) => sid,
            _ => match envelope
                .re
                .as_ref()
                .filter(|_| matches!(envelope.kind.as_str(), types::ACK | types::ERROR))
                .and_then(|re| self.requests().remove(re))
            {
                Some(sid) => sid,
                None => return Err(incoming),
            },
        };
        match self.sessions().get(&sid) {
            Some(route) => {
                let _ = route.send(Ok(incoming));
                Ok(())
            }
            // Ended meanwhile: late frames are dropped.
            None => Ok(()),
        }
    }

    /// A (re)connection of the presence socket.
    fn opened(&self, hello: &Hello) {
        for route in self.sessions().values() {
            let _ = route.send(Ok(Incoming::Opened(Box::new(hello.clone()))));
        }
    }

    /// The presence connection is gone for good.
    fn close_all(&self, why: Option<&anyhow::Error>) {
        for (_, route) in self.sessions().drain() {
            let failure = match why {
                Some(error) => {
                    let cause = error
                        .downcast_ref::<Failure>()
                        .cloned()
                        .unwrap_or_else(|| Failure::Other(format!("{error:#}")));
                    Failure::PresenceLost(Box::new(cause))
                }
                None => Failure::PresenceClosed,
            };
            let _ = route.send(Err(failure.into()));
        }
        self.requests().clear();
    }
}

/// What a controller session needs to ride on a presence connection.
#[derive(Clone)]
pub struct Carrier {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<SocketState>,
    carried: Arc<Carried>,
}

impl Carrier {
    pub fn is_connected(&self) -> bool {
        *self.state.borrow() == SocketState::Connected && !self.commands.is_closed()
    }
}

impl SignalTransport {
    /// The client can expose a retry deadline and wake the wait. Its registration
    /// is dropped as soon as the wait ends, including cancellation.
    pub fn spawn<G: Send + 'static>(
        connect: Connect,
        role: SignalRole,
        push: Option<SignalPushHandler>,
        register_wait: impl Fn(Duration, Retry) -> G + Send + 'static,
    ) -> Self {
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (packets_tx, packets) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(SocketState::Connecting);
        let carried = (role == SignalRole::Presence).then(|| Arc::new(Carried::default()));
        let worker_carried = carried.clone();
        let retry = commands.clone();
        let task = tokio::spawn(async move {
            let mut worker = Worker::new(connect, role, commands_rx, packets_tx, state_tx);
            worker.push = push;
            worker.carried = worker_carried;
            let result = worker.run(retry, register_wait).await;
            if let Some(carried) = &worker.carried {
                carried.close_all(result.as_ref().err());
            }
            if let Err(error) = result {
                let _ = worker.packets.send(Err(error));
            }
            worker.state.send_replace(SocketState::Closed);
        });
        Self {
            commands,
            packets,
            state,
            task: Some(task),
            carried,
        }
    }

    /// This presence connection, for controller sessions to ride on.
    pub fn carrier(&self) -> Option<Carrier> {
        Some(Carrier {
            commands: self.commands.clone(),
            state: self.state.clone(),
            carried: Arc::clone(self.carried.as_ref()?),
        })
    }

    /// A controller session `sid` carried by a presence connection: its
    /// frames go out on that socket (requests are routed back by ID) and the
    /// server's frames for `sid` come back here. Closing it leaves the
    /// session (`session.leave`); the presence connection stays.
    pub fn carried(carrier: &Carrier, sid: &str) -> Result<Self> {
        anyhow::ensure!(carrier.is_connected(), Failure::PresenceNotReady);
        let (route_tx, mut route) = mpsc::unbounded_channel();
        carrier.carried.sessions().insert(sid.to_owned(), route_tx);
        let (commands, mut commands_rx) = mpsc::unbounded_channel::<Command>();
        let (packets_tx, packets) = mpsc::unbounded_channel();
        let presence = carrier.commands.clone();
        let carried = Arc::clone(&carrier.carried);
        let sid = sid.to_owned();
        let task = tokio::spawn(async move {
            let register = |envelope: &Envelope| {
                if let Some(id) = &envelope.id {
                    carried.requests().insert(id.clone(), sid.clone());
                }
            };
            loop {
                tokio::select! {
                    command = commands_rx.recv() => match command {
                        Some(Command::Send(envelope)) => {
                            register(&envelope);
                            let _ = presence.send(Command::Send(envelope));
                        }
                        Some(Command::SendConnected(envelope, done)) => {
                            register(&envelope);
                            if let Err(mpsc::error::SendError(Command::SendConnected(_, done))) =
                                presence.send(Command::SendConnected(envelope, done))
                            {
                                let _ = done.send(Err(Failure::PresenceClosed.into()));
                            }
                        }
                        Some(Command::Retry) => {}
                        Some(Command::Close) | None => {
                            let leave = Envelope::new(types::SESSION_LEAVE, serde_json::json!({})).with_sid(&sid);
                            let _ = presence.send(Command::Send(leave));
                            break;
                        }
                    },
                    incoming = route.recv() => match incoming {
                        Some(Ok(Incoming::Message(envelope))) if envelope.kind == types::SESSION_ENDED => {
                            let reason = envelope
                                .data
                                .get("reason")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            tracing::info!(%reason, "server ended the controller session");
                            let failure = if reason == realtime::reason::HOST_OFFLINE {
                                Failure::PublisherDisconnected
                            } else {
                                Failure::Kicked(reason)
                            };
                            let _ = packets_tx.send(Err(failure.into()));
                            break;
                        }
                        Some(incoming) => {
                            let _ = packets_tx.send(incoming);
                        }
                        None => {
                            let _ = packets_tx.send(Err(Failure::PresenceClosed.into()));
                            break;
                        }
                    },
                }
            }
            carried.sessions().remove(&sid);
            carried.requests().retain(|_, owner| *owner != sid);
        });
        Ok(Self {
            commands,
            packets,
            state: carrier.state.clone(),
            task: Some(task),
            carried: None,
        })
    }

    pub fn is_connected(&self) -> bool {
        *self.state.borrow() == SocketState::Connected
    }

    pub fn state_receiver(&self) -> watch::Receiver<SocketState> {
        self.state.clone()
    }

    pub async fn next(&mut self) -> Result<Incoming> {
        self.packets
            .recv()
            .await
            .context("signaling transport task ended")?
    }

    /// Queue a message. Messages queued while disconnected are delivered
    /// after the next successful (re)connection of the same socket owner.
    pub fn send(&self, envelope: Envelope) -> Result<()> {
        self.commands
            .send(Command::Send(envelope))
            .map_err(|_| anyhow!("signaling transport stopped"))
    }

    /// Send only if the socket is connected right now; never queue.
    pub async fn send_connected(&self, envelope: Envelope) -> Result<()> {
        anyhow::ensure!(self.is_connected(), "realtime socket is not connected");
        let (done, result) = oneshot::channel();
        self.commands
            .send(Command::SendConnected(envelope, done))
            .map_err(|_| anyhow!("signaling transport stopped"))?;
        result
            .await
            .context("signaling transport stopped before submission")?
    }

    pub async fn close(&mut self) -> Result<()> {
        let _ = self.commands.send(Command::Close);
        if let Some(task) = self.task.take() {
            task.await.context("join signaling transport")?;
        }
        Ok(())
    }

    /// No server connection: messages without a direct route are dropped and
    /// nothing is ever received (a host serving direct sessions only).
    pub fn offline() -> Self {
        let (commands, mut commands_rx) = mpsc::unbounded_channel();
        let (packets_tx, packets) = mpsc::unbounded_channel();
        let (_, state) = watch::channel(SocketState::Closed);
        let task = tokio::spawn(async move {
            let _packets = packets_tx;
            while let Some(command) = commands_rx.recv().await {
                match command {
                    Command::Send(_) => {}
                    Command::SendConnected(_, done) => {
                        let _ = done.send(Err(Failure::Offline.into()));
                    }
                    Command::Retry => {}
                    Command::Close => break,
                }
            }
        });
        Self {
            commands,
            packets,
            state,
            task: Some(task),
            carried: None,
        }
    }

    /// A controller's direct connection to a host
    /// (`docs/protocol/v2-design.md` §12): the same envelopes over the
    /// authenticated TLS stream, with a keep-alive.
    pub fn direct<R, W>(reader: R, writer: W) -> Self
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (commands, mut commands_rx) = mpsc::unbounded_channel::<Command>();
        let (packets_tx, packets) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(SocketState::Connected);
        let task = tokio::spawn(async move {
            let mut stream = DirectStream::new(reader, writer);
            let failure: Option<anyhow::Error> = loop {
                tokio::select! {
                    command = commands_rx.recv() => match command {
                        Some(Command::Send(envelope)) => { let _ = stream.send(envelope); }
                        Some(Command::SendConnected(envelope, done)) => {
                            let _ = done.send(stream.send(envelope));
                        }
                        Some(Command::Retry) => {}
                        Some(Command::Close) | None => break None,
                    },
                    frame = stream.next() => match frame {
                        Ok(Some(envelope)) if envelope.kind == types::SESSION_ENDED => {
                            let reason = envelope
                                .data
                                .get("reason")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            tracing::info!(%reason, "host ended the direct session");
                            let failure = if reason == realtime::reason::HOST_OFFLINE {
                                Failure::PublisherDisconnected
                            } else {
                                Failure::Kicked(reason)
                            };
                            break Some(failure.into());
                        }
                        Ok(Some(envelope)) => { let _ = packets_tx.send(Ok(Incoming::Message(envelope))); }
                        // The host went away (quit, restart, network): wait for it.
                        Ok(None) => break Some(Failure::PublisherDisconnected.into()),
                        Err(error) => break Some(error),
                    }
                }
            };
            state_tx.send_replace(SocketState::Closed);
            if let Some(failure) = failure {
                let _ = packets_tx.send(Err(failure));
            }
            stream.close(CLOSE_TIMEOUT).await;
        });
        Self {
            commands,
            packets,
            state,
            task: Some(task),
            carried: None,
        }
    }
}

impl Drop for SignalTransport {
    fn drop(&mut self) {
        // A dropped (cancelled) connect future must not abandon its socket.
        let _ = self.commands.send(Command::Close);
    }
}

struct Endpoint {
    url: String,
    uses: u32,
}

struct Worker {
    push: Option<SignalPushHandler>,
    /// Presence connection: controller sessions riding on it.
    carried: Option<Arc<Carried>>,
    tls: Arc<rustls::ClientConfig>,
    ticket: String,
    retry_delay_ms: u32,
    role: SignalRole,
    endpoints: Vec<Endpoint>,
    commands: mpsc::UnboundedReceiver<Command>,
    packets: mpsc::UnboundedSender<Result<Incoming>>,
    state: watch::Sender<SocketState>,
    resume: Option<String>,
    resume_refreshed: Option<Instant>,
    queued: VecDeque<Envelope>,
    pending: BTreeSet<String>,
    next_id: u64,
    stop: bool,
}

enum SocketEnd {
    Retry(String),
    Terminal(Failure),
    Stopped,
}

impl Worker {
    fn new(
        connect: Connect,
        role: SignalRole,
        commands: mpsc::UnboundedReceiver<Command>,
        packets: mpsc::UnboundedSender<Result<Incoming>>,
        state: watch::Sender<SocketState>,
    ) -> Self {
        let endpoints = connect
            .endpoints
            .into_iter()
            .map(|url| Endpoint { url, uses: 0 })
            .collect();
        Self {
            push: None,
            carried: None,
            tls: connect.tls,
            ticket: connect.ticket,
            retry_delay_ms: connect.retry_delay_ms,
            role,
            endpoints,
            commands,
            packets,
            state,
            resume: None,
            resume_refreshed: None,
            queued: VecDeque::new(),
            pending: BTreeSet::new(),
            next_id: 1,
            stop: false,
        }
    }

    fn command(&mut self, command: Option<Command>, socket_open: bool) {
        match command {
            Some(Command::SendConnected(envelope, done)) => {
                // A session-ending notice belongs to the current socket only;
                // it must never be saved and delivered to a later session.
                let result = if socket_open && *self.state.borrow() == SocketState::Connected {
                    self.command(Some(Command::Send(envelope)), true);
                    Ok(())
                } else {
                    Err(anyhow!("realtime socket disconnected before submission"))
                };
                let _ = done.send(result);
            }
            Some(Command::Send(envelope)) => {
                if let Some(id) = &envelope.id {
                    self.pending.insert(id.clone());
                }
                self.queued.push_back(envelope);
            }
            Some(Command::Retry) => {}
            Some(Command::Close) | None => self.stop = true,
        }
    }

    /// A lost socket drops its queued messages. Requests awaiting a reply are
    /// failed so their owners do not wait for an answer that cannot arrive.
    fn clear_disconnected(&mut self) {
        self.queued.clear();
        for id in std::mem::take(&mut self.pending) {
            let error = Envelope::error(
                Some(&id),
                farwing_protocol::ErrorBody::new(
                    farwing_protocol::ErrorCode::Network,
                    "realtime socket disconnected",
                ),
            );
            self.deliver(Incoming::Message(error));
        }
    }

    /// Hand `incoming` to the carried controller session it belongs to, or
    /// to this connection's owner.
    fn deliver(&self, incoming: Incoming) {
        let incoming = match &self.carried {
            Some(carried) => match carried.route(incoming) {
                Ok(()) => return,
                Err(incoming) => incoming,
            },
            None => incoming,
        };
        let _ = self.packets.send(Ok(incoming));
    }

    async fn run<G: Send>(
        &mut self,
        retry: mpsc::UnboundedSender<Command>,
        register_wait: impl Fn(Duration, Retry) -> G + Send,
    ) -> Result<()> {
        let max_retries = self.endpoints.len().saturating_mul(2).max(2) as u32;
        let initial_delay = f64::from(self.retry_delay_ms);
        let mut attempts = 0_u32;
        let mut retry_reason = None::<String>;
        self.endpoints
            .first_mut()
            .context("no realtime endpoints")?
            .uses += 1;

        loop {
            if let Some(reason) = retry_reason.take() {
                self.clear_disconnected();
                if self.resume.is_none() {
                    // The single-use ticket may already be consumed; only a
                    // resume token can re-enter the same presence/session.
                    return Err(Failure::Socket(format!("{reason}; no resume token")).into());
                }
                if attempts >= max_retries {
                    return Err(Failure::Socket(format!(
                        "{reason}; retry budget {max_retries} exhausted"
                    ))
                    .into());
                }
                self.state.send_replace(SocketState::Reconnecting);
                let delay = (initial_delay * 1.5_f64.powi(attempts.min(32) as i32))
                    .min(MAX_RETRY_DELAY_MS.max(initial_delay)) as u64;
                tracing::warn!(%reason, attempts, max_retries, delay_ms = delay, "realtime socket retry scheduled; media is preserved");
                let delay = Duration::from_millis(delay);
                let _registration = register_wait(delay, Retry(retry.clone()));
                let wait = tokio::time::sleep(delay);
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        _ = &mut wait => break,
                        command = self.commands.recv() => match command {
                            Some(Command::Retry) => break,
                            other => self.command(other, false),
                        },
                    }
                    if self.stop {
                        return Ok(());
                    }
                }
                attempts += 1;
                self.endpoints.sort_by_key(|endpoint| endpoint.uses);
                if let Some(endpoint) = self.endpoints.iter_mut().find(|endpoint| endpoint.uses < 2)
                {
                    endpoint.uses += 1;
                }
            }
            if self.stop {
                return Ok(());
            }
            let request =
                realtime_request(&self.endpoints[0].url, self.resume.as_deref(), &self.ticket)?;
            tracing::debug!(attempts, resume = self.resume.is_some(), role = ?self.role, "starting realtime socket connection");
            let connecting = connect_socket(request, Arc::clone(&self.tls));
            tokio::pin!(connecting);
            let result = loop {
                tokio::select! {
                    result = &mut connecting => break result,
                    command = self.commands.recv() => self.command(command, true),
                }
                if self.stop {
                    return Ok(());
                }
            };
            let socket = match result {
                Ok(socket) => socket,
                Err(error) => {
                    if let Some(failure) = rejected_handshake(&error) {
                        return Err(failure.into());
                    }
                    retry_reason = Some(format!("{error:#}"));
                    continue;
                }
            };
            attempts = 0;
            match self.connected(socket).await? {
                SocketEnd::Retry(reason) => retry_reason = Some(reason),
                SocketEnd::Terminal(error) => return Err(error.into()),
                SocketEnd::Stopped => return Ok(()),
            }
        }
    }

    async fn connected(&mut self, socket: Socket) -> Result<SocketEnd> {
        let (sink, mut reader) = socket.split();
        let (writer_tx, writer_rx) = mpsc::unbounded_channel();
        let (writer_result_tx, mut writer_result) = oneshot::channel();
        let mut writer = tokio::spawn(async move {
            let _ = writer_result_tx.send(write_messages(sink, writer_rx).await);
        });
        let result = self
            .read_connected(&mut reader, &writer_tx, &mut writer_result)
            .await;
        if matches!(result, Ok(SocketEnd::Terminal(_) | SocketEnd::Stopped)) {
            drop(writer_tx);
            if timeout(CLOSE_TIMEOUT, &mut writer).await.is_ok() {
                return result;
            }
        }
        writer.abort();
        let _ = writer.await;
        result
    }

    fn write(writer: &mpsc::UnboundedSender<Message>, envelope: &Envelope) -> bool {
        writer.send(Message::Text(envelope.encode().into())).is_ok()
    }

    async fn read_connected(
        &mut self,
        reader: &mut Reader,
        writer: &mpsc::UnboundedSender<Message>,
        writer_result: &mut oneshot::Receiver<Result<()>>,
    ) -> Result<SocketEnd> {
        let hello_deadline = Instant::now() + HELLO_TIMEOUT;
        let mut opened = false;
        let mut idle = Duration::from_millis(u64::from(
            farwing_protocol::timing::HEARTBEAT_MS + farwing_protocol::timing::IDLE_TIMEOUT_MS,
        ));
        let mut idle_deadline = Instant::now() + idle;
        let mut resume_check = Instant::now() + RESUME_CHECK_INTERVAL;
        let mut refresh_id = None::<String>;
        loop {
            if self.stop {
                self.close_socket(reader, writer, opened).await;
                return Ok(SocketEnd::Stopped);
            }
            if opened {
                while let Some(envelope) = self.queued.pop_front() {
                    if !Self::write(writer, &envelope) {
                        return Ok(SocketEnd::Retry("socket writer stopped".into()));
                    }
                }
            }
            tokio::select! {
                command = self.commands.recv() => self.command(command, true),
                result = &mut *writer_result => {
                    let reason = match result { Ok(Err(error)) => format!("{error:#}"), Err(error) => error.to_string(), Ok(Ok(())) => "socket writer ended".into() };
                    return Ok(SocketEnd::Retry(reason));
                }
                _ = tokio::time::sleep_until(hello_deadline), if !opened => {
                    return Ok(SocketEnd::Retry("server hello timed out".into()));
                }
                _ = tokio::time::sleep_until(idle_deadline) => {
                    self.protocol_close(reader, writer, "heartbeat timeout").await;
                    return Ok(SocketEnd::Retry("realtime heartbeat timed out".into()));
                }
                _ = tokio::time::sleep_until(resume_check), if opened && refresh_id.is_none() => {
                    resume_check = Instant::now() + RESUME_CHECK_INTERVAL;
                    if self.resume_refreshed.is_none_or(|at| at.elapsed() > RESUME_MAX_AGE) {
                        let id = format!("r-{}", self.next_id);
                        self.next_id += 1;
                        let request = Envelope::new(types::RESUME_REFRESH, serde_json::json!({})).with_id(id.clone());
                        if Self::write(writer, &request) {
                            refresh_id = Some(id);
                        }
                    }
                }
                message = reader.next() => {
                    let message = match message {
                        Some(Ok(message)) => message,
                        Some(Err(error)) => return Ok(SocketEnd::Retry(error.to_string())),
                        None => return Ok(SocketEnd::Retry("realtime WebSocket EOF".into())),
                    };
                    idle_deadline = Instant::now() + idle;
                    match message {
                        Message::Close(frame) => return Ok(Self::closed(self.role, frame)),
                        Message::Ping(payload) => { let _ = writer.send(Message::Pong(payload)); }
                        Message::Pong(_) | Message::Frame(_) | Message::Binary(_) => {}
                        Message::Text(text) => {
                            if text.len() > farwing_protocol::limits::MAX_WS_FRAME {
                                tracing::warn!(bytes = text.len(), "discarded oversized realtime frame");
                                continue;
                            }
                            let envelope = match Envelope::decode(&text) {
                                Ok(envelope) if envelope.v == farwing_protocol::PROTOCOL_VERSION => envelope,
                                Ok(envelope) => {
                                    tracing::warn!(version = envelope.v, "discarded realtime frame with another protocol version");
                                    continue;
                                }
                                Err(error) => { tracing::warn!(%error, "discarded invalid realtime frame"); continue; }
                            };
                            match envelope.kind.as_str() {
                                types::HELLO => {
                                    let hello: Hello = match envelope.body() {
                                        Ok(hello) => hello,
                                        Err(error) => return Ok(SocketEnd::Retry(format!("invalid server hello: {error}"))),
                                    };
                                    if !farwing_protocol::ids::is_token(&hello.resume_token, farwing_protocol::ids::RESUME_TOKEN_PREFIX) {
                                        return Ok(SocketEnd::Retry("server hello omitted its resume token".into()));
                                    }
                                    idle = Duration::from_millis(u64::from(hello.heartbeat_ms.saturating_add(hello.idle_timeout_ms)).max(5_000));
                                    idle_deadline = Instant::now() + idle;
                                    self.resume = Some(hello.resume_token.clone());
                                    self.resume_refreshed = Some(Instant::now());
                                    opened = true;
                                    for endpoint in &mut self.endpoints { endpoint.uses = 0; }
                                    self.state.send_replace(SocketState::Connected);
                                    tracing::info!(resumed = hello.resumed, epoch = hello.epoch, role = ?self.role, "realtime socket connected; existing media session retained");
                                    if let Some(carried) = &self.carried {
                                        carried.opened(&hello);
                                    }
                                    if !hello.probe_nodes.is_empty() {
                                        node_probe::spawn(hello.probe_nodes.clone(), writer.clone());
                                    }
                                    let _ = self.packets.send(Ok(Incoming::Opened(Box::new(hello))));
                                }
                                types::PING => {
                                    let pong = Envelope { kind: types::PONG.into(), ..envelope };
                                    let _ = Self::write(writer, &pong);
                                }
                                types::ACK | types::ERROR if envelope.re.is_some() && envelope.re == refresh_id => {
                                    refresh_id = None;
                                    resume_check = Instant::now() + RESUME_CHECK_INTERVAL;
                                    match envelope.body::<ResumeRefreshAck>() {
                                        Ok(ack) if envelope.kind == types::ACK && farwing_protocol::ids::is_token(&ack.resume_token, farwing_protocol::ids::RESUME_TOKEN_PREFIX) => {
                                            self.resume = Some(ack.resume_token);
                                            self.resume_refreshed = Some(Instant::now());
                                            tracing::debug!("realtime resume token refreshed");
                                        }
                                        _ => tracing::warn!("resume.refresh was rejected; keeping the current socket"),
                                    }
                                }
                                types::ACK | types::ERROR => {
                                    if let Some(re) = &envelope.re { self.pending.remove(re); }
                                    self.deliver(Incoming::Message(envelope));
                                }
                                _ => {
                                    if let Some(failure) = self.dispatch(envelope) {
                                        return Ok(SocketEnd::Terminal(failure));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn dispatch(&self, envelope: Envelope) -> Option<Failure> {
        // Payloads can contain credentials and SDP; record metadata only.
        tracing::trace!(kind = %envelope.kind, has_sid = envelope.sid.is_some(), "received realtime message");
        if self.role == SignalRole::Presence && is_push(&envelope.kind) {
            if let Some(observer) = &self.push {
                observer(&envelope);
            }
            return None;
        }
        if self.role == SignalRole::Controller && envelope.kind == types::SESSION_ENDED {
            let reason = envelope
                .data
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            tracing::info!(%reason, "server ended the controller session");
            return Some(if reason == realtime::reason::HOST_OFFLINE {
                Failure::PublisherDisconnected
            } else {
                Failure::Kicked(reason)
            });
        }
        self.deliver(Incoming::Message(envelope));
        None
    }

    fn closed(role: SignalRole, frame: Option<CloseFrame>) -> SocketEnd {
        let code = frame.as_ref().map_or(1005, |frame| u16::from(frame.code));
        let reason = frame
            .as_ref()
            .map(|frame| frame.reason.to_string())
            .unwrap_or_default();
        if close::reconnectable(code) {
            return SocketEnd::Retry(format!("WebSocket closed ({code} {reason})"));
        }
        SocketEnd::Terminal(match code {
            close::REVOKED if role == SignalRole::Presence => {
                Failure::Kicked(realtime::reason::REVOKED.to_owned())
            }
            close::REVOKED | close::SUPERSEDED | close::SESSION_ENDED => {
                Failure::Kicked(String::new())
            }
            close::INVALID_TICKET | close::VERSION_UNSUPPORTED => {
                Failure::Rejected(format!("{code} {reason}"))
            }
            _ => Failure::Closed(format!("{code} {reason}")),
        })
    }

    async fn protocol_close(
        &mut self,
        reader: &mut Reader,
        writer: &mpsc::UnboundedSender<Message>,
        reason: &'static str,
    ) {
        let _ = writer.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Policy,
            reason: reason.into(),
        })));
        let _ = timeout(IO_STAGE_TIMEOUT, async {
            loop {
                tokio::select! {
                    message = reader.next() => if matches!(message, Some(Ok(Message::Close(_))) | Some(Err(_)) | None) { break; },
                    command = self.commands.recv() => self.command(command, false),
                }
                if self.stop {
                    break;
                }
            }
        })
        .await;
    }

    async fn close_socket(
        &self,
        reader: &mut Reader,
        writer: &mpsc::UnboundedSender<Message>,
        opened: bool,
    ) {
        if opened {
            let _ = Self::write(writer, &Envelope::new(types::BYE, serde_json::json!({})));
        }
        let _ = writer.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        })));
        let _ = timeout(CLOSE_TIMEOUT, async {
            while let Some(message) = reader.next().await {
                if matches!(message, Ok(Message::Close(_)) | Err(_)) {
                    break;
                }
            }
        })
        .await;
    }
}

fn is_push(kind: &str) -> bool {
    matches!(
        kind,
        types::DEVICE_CHANGED
            | types::FRIEND_CHANGED
            | types::ASSIST_JOIN
            | types::ASSIST_ACCEPT
            | types::ASSIST_CANCELLED
            | types::POWER_REQUEST
            | types::WOL_WAKE
            | types::SERVER_CHANGED
            | types::NOTICE
    )
}

fn rejected_handshake(error: &anyhow::Error) -> Option<Failure> {
    use tokio_tungstenite::tungstenite::Error;
    error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<Error>() {
            Some(Error::Http(response))
                if matches!(response.status().as_u16(), 401 | 403 | 426) =>
            {
                Some(Failure::Rejected(format!(
                    "HTTP {}",
                    response.status().as_u16()
                )))
            }
            _ => None,
        })
}

async fn write_messages(
    mut sink: SplitSink<Socket, Message>,
    mut messages: mpsc::UnboundedReceiver<Message>,
) -> Result<()> {
    while let Some(message) = messages.recv().await {
        sink.feed(message).await.context("queue realtime frame")?;
        while let Ok(message) = messages.try_recv() {
            sink.feed(message).await.context("queue realtime frame")?;
        }
        sink.flush().await.context("flush realtime frames")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_revoked_presence_requests_an_account_check() {
        let closed = |role, code: u16| {
            Worker::closed(
                role,
                Some(CloseFrame {
                    code: code.into(),
                    reason: "".into(),
                }),
            )
        };
        assert!(matches!(
            closed(SignalRole::Presence, close::REVOKED),
            SocketEnd::Terminal(Failure::Kicked(reason)) if reason == realtime::reason::REVOKED
        ));
        for (role, code) in [
            (SignalRole::Presence, close::SUPERSEDED),
            (SignalRole::Presence, close::SESSION_ENDED),
            (SignalRole::Controller, close::REVOKED),
        ] {
            assert!(matches!(
                closed(role, code),
                SocketEnd::Terminal(Failure::Kicked(reason)) if reason.is_empty()
            ));
        }
    }

    #[test]
    fn handshake_rejection_survives_error_context() {
        use tokio_tungstenite::tungstenite::{Error, http::Response};

        for status in [401u16, 403, 426, 503] {
            let response = Response::builder().status(status).body(None).unwrap();
            let error =
                anyhow::Error::new(Error::Http(Box::new(response))).context("connect signaling");
            let result = rejected_handshake(&error);
            if status == 503 {
                assert!(result.is_none());
            } else {
                assert!(
                    matches!(result, Some(Failure::Rejected(reason)) if reason == format!("HTTP {status}"))
                );
            }
        }
    }

    fn message(kind: &str, sid: Option<&str>, re: Option<&str>) -> Incoming {
        let mut envelope = Envelope::new(kind, serde_json::json!({}));
        envelope.sid = sid.map(str::to_owned);
        envelope.re = re.map(str::to_owned);
        Incoming::Message(envelope)
    }

    fn kind(incoming: Result<Incoming>) -> String {
        match incoming.unwrap() {
            Incoming::Message(envelope) => envelope.kind,
            Incoming::Opened(_) => "opened".into(),
        }
    }

    #[tokio::test]
    async fn closing_one_carried_session_keeps_the_other_routable() {
        let (commands, mut outgoing) = mpsc::unbounded_channel();
        let (_state, state) = watch::channel(SocketState::Connected);
        let carrier = Carrier {
            commands,
            state,
            carried: Arc::default(),
        };
        let mut a = SignalTransport::carried(&carrier, "a").unwrap();
        let mut b = SignalTransport::carried(&carrier, "b").unwrap();
        a.close().await.unwrap();
        let Some(Command::Send(leave)) = outgoing.recv().await else {
            panic!()
        };
        assert_eq!(leave.kind, types::SESSION_LEAVE);
        assert_eq!(leave.sid.as_deref(), Some("a"));
        assert!(carrier.is_connected());
        assert!(
            carrier
                .carried
                .route(message(types::RTC_ANSWER, Some("a"), None))
                .is_err()
        );

        b.send(Envelope::new(types::SESSION_START, ()).with_id("b-1"))
            .unwrap();
        let Some(Command::Send(start)) = outgoing.recv().await else {
            panic!()
        };
        assert!(
            carrier
                .carried
                .route(message(types::ACK, None, start.id.as_deref()))
                .is_ok()
        );
        assert_eq!(kind(b.next().await), types::ACK);
        b.close().await.unwrap();
    }

    #[test]
    fn routes_carried_sessions_and_their_replies() {
        let carried = Carried::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        carried.sessions().insert("s1".into(), tx);
        carried.requests().insert("p1-1".into(), "s1".into());
        // The carried session's frames and the reply to its request.
        assert!(
            carried
                .route(message(types::RTC_ANSWER, Some("s1"), None))
                .is_ok()
        );
        assert_eq!(kind(rx.try_recv().unwrap()), types::RTC_ANSWER);
        assert!(
            carried
                .route(message(types::ACK, None, Some("p1-1")))
                .is_ok()
        );
        assert_eq!(kind(rx.try_recv().unwrap()), types::ACK);
        assert!(carried.requests().is_empty());
        // Everything else belongs to the host session.
        assert!(
            carried
                .route(message(types::SESSION_INCOMING, Some("s2"), None))
                .is_err()
        );
        assert!(
            carried
                .route(message(types::ACK, None, Some("c-1")))
                .is_err()
        );
        assert!(carried.route(message(types::PING, None, None)).is_err());
        // Losing the connection fails the carried sessions.
        carried.close_all(Some(&Failure::Closed("gone".into()).into()));
        assert!(rx.try_recv().unwrap().is_err());
        assert!(carried.sessions().is_empty());
    }
}
