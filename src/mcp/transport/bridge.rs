//! Same-user-SID named pipe bridge between `OpenUUYC mcp` CLI processes and the
//! running OpenUUYC Control Center GUI process.
//!
//! Security boundary:
//! - Uses `Pipe::user_listener` (`D:P(A;;GA;;;{current_user_sid})`) so only processes
//!   running under the exact same Windows user SID can connect.
//! - Rejects remote clients (`PIPE_REJECT_REMOTE_CLIENTS` is enforced by `Pipe`).
//! - GUI Control Center can enable/disable this bridge at runtime; disabling immediately
//!   terminates active bridge connections and cancels their in-flight operations.
//!
//! Resilience:
//! - `BridgeClientDispatcher` automatically detects pipe loss (e.g., when OpenUUYC
//!   Control Center restarts or updates) and transparently reconnects in the background
//!   and on-demand for subsequent requests, without requiring the AI client to restart
//!   the MCP server process.

#[cfg(windows)]
mod imp {

    use crate::mcp::engine::{McpEngine, RequestDispatcher};
    use crate::mcp::policy::PolicyConfig;
    use crate::mcp::protocol::{
        ERR_CANCELLED, ERR_INTERNAL, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    };
    use crate::platform::windows::host_service::pipe::Pipe;
    use anyhow::{Context, Result, bail};
    use serde::Serialize;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::{broadcast, mpsc, oneshot};
    use tokio_util::sync::CancellationToken;

    const BRIDGE_IO_TIMEOUT: Duration = Duration::from_secs(30);
    const MAX_BRIDGE_CLIENTS: u32 = 16;
    const BACKGROUND_RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);
    const ON_DEMAND_RECONNECT_TIMEOUT: Duration = Duration::from_millis(2000);
    const AUTO_RECONNECT_WAIT_BEFORE_FALLBACK: Duration = Duration::from_millis(900);

    #[derive(Clone, Debug, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum ClientFrame {
        Hello {
            client_label: String,
            policy: PolicyConfig,
        },
        Request {
            seq: u64,
            request: JsonRpcRequest,
        },
        Cancel {
            seq: u64,
        },
        Goodbye,
    }

    impl ClientFrame {
        fn from_json_slice(bytes: &[u8]) -> Result<Self> {
            let mut obj = match serde_json::from_slice::<serde_json::Value>(bytes)? {
                serde_json::Value::Object(map) => map,
                _ => bail!("invalid bridge client frame"),
            };
            let kind = obj
                .remove("kind")
                .and_then(|v| match v {
                    serde_json::Value::String(s) => Some(s),
                    _ => None,
                })
                .context("missing client frame kind")?;
            match kind.as_str() {
                "hello" => Ok(Self::Hello {
                    client_label: obj
                        .remove("client_label")
                        .and_then(|v| match v {
                            serde_json::Value::String(s) => Some(s),
                            _ => None,
                        })
                        .context("missing client_label")?,
                    policy: serde_json::from_value(
                        obj.remove("policy").context("missing policy")?,
                    )?,
                }),
                "request" => Ok(Self::Request {
                    seq: obj
                        .remove("seq")
                        .and_then(|v| v.as_u64())
                        .context("missing seq")?,
                    request: serde_json::from_value(
                        obj.remove("request").context("missing request")?,
                    )?,
                }),
                "cancel" => Ok(Self::Cancel {
                    seq: obj
                        .remove("seq")
                        .and_then(|v| v.as_u64())
                        .context("missing seq")?,
                }),
                "goodbye" => Ok(Self::Goodbye),
                _ => bail!("unknown client frame kind"),
            }
        }
    }

    #[derive(Clone, Debug, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum ServerFrame {
        Welcome {
            server_pid: u32,
            account_ready: bool,
        },
        Response {
            seq: u64,
            response: Option<JsonRpcResponse>,
        },
        Progress {
            seq: u64,
            notification: JsonRpcNotification,
        },
        Notification {
            notification: JsonRpcNotification,
        },
        Rejected {
            reason: String,
        },
    }

    impl ServerFrame {
        fn from_json_slice(bytes: &[u8]) -> Result<Self> {
            let mut obj = match serde_json::from_slice::<serde_json::Value>(bytes)? {
                serde_json::Value::Object(map) => map,
                _ => bail!("invalid bridge server frame"),
            };
            let kind = obj
                .remove("kind")
                .and_then(|v| match v {
                    serde_json::Value::String(s) => Some(s),
                    _ => None,
                })
                .context("missing server frame kind")?;
            match kind.as_str() {
                "welcome" => Ok(Self::Welcome {
                    server_pid: u32::try_from(
                        obj.remove("server_pid")
                            .and_then(|v| v.as_u64())
                            .context("missing server_pid")?,
                    )?,
                    account_ready: obj
                        .remove("account_ready")
                        .and_then(|v| v.as_bool())
                        .context("missing account_ready")?,
                }),
                "response" => Ok(Self::Response {
                    seq: obj
                        .remove("seq")
                        .and_then(|v| v.as_u64())
                        .context("missing seq")?,
                    response: match obj.remove("response") {
                        None | Some(serde_json::Value::Null) => None,
                        Some(v) => Some(serde_json::from_value(v)?),
                    },
                }),
                "progress" => Ok(Self::Progress {
                    seq: obj
                        .remove("seq")
                        .and_then(|v| v.as_u64())
                        .context("missing seq")?,
                    notification: serde_json::from_value(
                        obj.remove("notification").context("missing notification")?,
                    )?,
                }),
                "notification" => Ok(Self::Notification {
                    notification: serde_json::from_value(
                        obj.remove("notification").context("missing notification")?,
                    )?,
                }),
                "rejected" => Ok(Self::Rejected {
                    reason: obj
                        .remove("reason")
                        .and_then(|v| match v {
                            serde_json::Value::String(s) => Some(s),
                            _ => None,
                        })
                        .context("missing reason")?,
                }),
                _ => bail!("unknown server frame kind"),
            }
        }
    }

    pub fn current_user_sid() -> Result<String> {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::TOKEN_QUERY;
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .context("打开当前进程令牌失败")?;
        }
        let result = crate::platform::windows::host_service::vault::token_sid(token);
        unsafe {
            let _ = CloseHandle(token);
        }
        result
    }

    pub fn bridge_pipe_name() -> Result<String> {
        let sid = current_user_sid()?;
        Ok(format!(r"\\.\pipe\OpenUUYC.McpBridge.v1.{sid}"))
    }

    /// Control Center side bridge server hosting the shared `McpEngine`.
    pub struct BridgeServer {
        enabled: Arc<AtomicBool>,
        stop: CancellationToken,
        active_clients: Arc<AtomicU64>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl BridgeServer {
        pub fn start(
            engine: Arc<McpEngine>,
            runtime: tokio::runtime::Handle,
            initial_enabled: bool,
        ) -> Result<Self> {
            let sid = current_user_sid()?;
            let pipe_name = format!(r"\\.\pipe\OpenUUYC.McpBridge.v1.{sid}");
            Self::start_on_pipe(pipe_name, sid, engine, runtime, initial_enabled)
        }

        fn start_on_pipe(
            pipe_name: String,
            sid: String,
            engine: Arc<McpEngine>,
            runtime: tokio::runtime::Handle,
            initial_enabled: bool,
        ) -> Result<Self> {
            let enabled = Arc::new(AtomicBool::new(initial_enabled));
            let stop = CancellationToken::new();
            let active_clients = Arc::new(AtomicU64::new(0));

            let srv_enabled = Arc::clone(&enabled);
            let srv_stop = stop.clone();
            let srv_active = Arc::clone(&active_clients);

            let thread = std::thread::Builder::new()
                .name("mcp-gui-bridge".into())
                .spawn(move || {
                    let mut first = true;
                    while !srv_stop.is_cancelled() {
                        if !srv_enabled.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                        let pipe = match Pipe::user_listener(
                            &pipe_name,
                            &sid,
                            MAX_BRIDGE_CLIENTS,
                            first,
                        ) {
                            Ok(pipe) => {
                                first = false;
                                pipe
                            }
                            Err(err) => {
                                // If another instance already created first instance, retry non-first.
                                if first {
                                    first = false;
                                    continue;
                                }
                                tracing::debug!(%err, "mcp bridge listener creation retry");
                                std::thread::sleep(Duration::from_millis(400));
                                continue;
                            }
                        };

                        let accept_ok = pipe.accept(|| {
                            !srv_stop.is_cancelled() && srv_enabled.load(Ordering::Acquire)
                        });
                        if accept_ok.is_err() {
                            continue;
                        }

                        let client_engine = Arc::clone(&engine);
                        let client_rt = runtime.clone();
                        let client_stop = srv_stop.child_token();
                        let client_enabled = Arc::clone(&srv_enabled);
                        let client_count = Arc::clone(&srv_active);

                        std::thread::Builder::new()
                            .name("mcp-bridge-conn".into())
                            .spawn(move || {
                                client_count.fetch_add(1, Ordering::AcqRel);
                                let _ = serve_bridge_connection(
                                    pipe,
                                    client_engine,
                                    client_rt,
                                    client_stop,
                                    client_enabled,
                                );
                                client_count.fetch_sub(1, Ordering::AcqRel);
                            })
                            .ok();
                    }
                })
                .context("启动 MCP GUI 协同桥接服务失败")?;

            Ok(Self {
                enabled,
                stop,
                active_clients,
                thread: Some(thread),
            })
        }

        pub fn set_enabled(&self, enabled: bool) {
            self.enabled.store(enabled, Ordering::Release);
        }

        pub fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Acquire)
        }

        pub fn active_clients(&self) -> u64 {
            self.active_clients.load(Ordering::Acquire)
        }
    }

    impl Drop for BridgeServer {
        fn drop(&mut self) {
            self.stop.cancel();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn serve_bridge_connection(
        pipe: Pipe,
        engine: Arc<McpEngine>,
        runtime: tokio::runtime::Handle,
        stop: CancellationToken,
        enabled: Arc<AtomicBool>,
    ) -> Result<()> {
        let alive = || !stop.is_cancelled() && enabled.load(Ordering::Acquire);
        let peer_pid = pipe.peer_pid(true).unwrap_or(0);

        // Expect Hello frame first.
        let hello_raw = pipe.receive_raw(Duration::from_secs(5), alive)?;
        let (client_label, client_policy) = match ClientFrame::from_json_slice(&hello_raw) {
            Ok(ClientFrame::Hello {
                client_label,
                policy,
            }) => (client_label, policy),
            _ => {
                let _ = pipe.send(
                    &ServerFrame::Rejected {
                        reason: "invalid MCP bridge handshake".into(),
                    },
                    alive,
                );
                bail!("invalid bridge handshake");
            }
        };

        if !enabled.load(Ordering::Acquire) {
            let _ = pipe.send(
                &ServerFrame::Rejected {
                    reason: "控制中心已关闭本地 MCP 协同接入".into(),
                },
                || true,
            );
            return Ok(());
        }

        let welcome = ServerFrame::Welcome {
            server_pid: std::process::id(),
            account_ready: engine.has_account(),
        };
        pipe.send(&welcome, alive)?;

        let client_id = format!("bridge-{peer_pid}-{}", uuid::Uuid::new_v4().simple());
        let effective_label = format!("{client_label} (pid {peer_pid})");
        tracing::info!(%client_id, peer_pid, profile = ?client_policy.profile, "MCP bridge client attached");

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<ServerFrame>();
        let inflight: Arc<Mutex<HashMap<u64, CancellationToken>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Forward broadcast notifications from engine to this bridge client.
        let mut notif_rx = engine.subscribe_notifications();
        let notif_tx = write_tx.clone();
        let notif_stop = stop.child_token();
        let notif_stop_worker = notif_stop.clone();
        let notif_task = runtime.spawn(crate::box_fut(async move {
            loop {
                tokio::select! {
                    _ = notif_stop_worker.cancelled() => break,
                    item = notif_rx.recv() => match item {
                        Ok(notification) => {
                            if notif_tx.send(ServerFrame::Notification { notification }).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }));

        // Full-duplex pipe pump: drain outbound queue, poll inbound with 5ms `available()`.
        let result = (|| -> Result<()> {
            while alive() {
                while let Ok(frame) = write_rx.try_recv() {
                    pipe.send(&frame, alive)?;
                }
                if pipe.available()? {
                    let raw = pipe.receive_raw(BRIDGE_IO_TIMEOUT, alive)?;
                    let frame = ClientFrame::from_json_slice(&raw)?;
                    match frame {
                        ClientFrame::Goodbye => break,
                        ClientFrame::Cancel { seq } => {
                            if let Some(tok) =
                                inflight.lock().unwrap_or_else(|e| e.into_inner()).get(&seq)
                            {
                                tok.cancel();
                            }
                        }
                        ClientFrame::Request { seq, request } => {
                            let req_cancel = stop.child_token();
                            inflight
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(seq, req_cancel.clone());
                            let eng = Arc::clone(&engine);
                            let pol = client_policy.clone();
                            let cid = client_id.clone();
                            let label = effective_label.clone();
                            let out = write_tx.clone();
                            let inflight_ref = Arc::clone(&inflight);
                            runtime.spawn(crate::box_fut(async move {
                                let prog_out = out.clone();
                                let prog_cb: Arc<dyn Fn(JsonRpcNotification) + Send + Sync> =
                                    Arc::new(move |notification| {
                                        let _ = prog_out
                                            .send(ServerFrame::Progress { seq, notification });
                                    });
                                let response = eng
                                    .handle_request(
                                        &cid, &label, &pol, request, req_cancel, prog_cb,
                                    )
                                    .await;
                                inflight_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&seq);
                                let _ = out.send(ServerFrame::Response { seq, response });
                            }));
                        }
                        ClientFrame::Hello { .. } => {}
                    }
                }
            }
            Ok(())
        })();

        notif_stop.cancel();
        notif_task.abort();
        for (_, tok) in inflight.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            tok.cancel();
        }
        runtime.block_on(engine.on_client_disconnected(&client_id));
        tracing::info!(%client_id, "MCP bridge client detached");
        result
    }

    /// Controls how `BridgeClientDispatcher` behaves when the GUI Control Center pipe disconnects.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BridgeReconnectMode {
        /// Strictly attach to Control Center GUI; auto-reconnect whenever it restarts.
        AttachOnly,
        /// Prefer Control Center GUI and auto-reconnect when it restarts/launches;
        /// if Control Center is closed, transparently fall back to a local headless engine.
        AutoFallbackStandalone,
        /// Attach to Control Center GUI; if missing on reconnect, relaunch background GUI.
        RelaunchGuiHost,
    }

    type PendingMap = HashMap<
        u64,
        (
            oneshot::Sender<Option<JsonRpcResponse>>,
            Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ),
    >;

    struct ActivePipeConn {
        conn_id: u64,
        server_pid: u32,
        write_tx: mpsc::UnboundedSender<ClientFrame>,
        pending: Arc<Mutex<PendingMap>>,
        conn_stop: CancellationToken,
    }

    impl ActivePipeConn {
        fn shutdown(&self) {
            let _ = self.write_tx.send(ClientFrame::Goodbye);
            self.conn_stop.cancel();
        }
    }

    enum DialOutcome {
        Connected(Arc<ActivePipeConn>),
        Unavailable,
        Rejected(String),
    }

    /// Client-side proxy implementing `RequestDispatcher` by forwarding over the GUI bridge pipe,
    /// with automatic background & on-demand reconnection across Control Center restarts/updates.
    pub struct BridgeClientDispatcher {
        pipe_name: String,
        client_label: String,
        policy: PolicyConfig,
        mode: BridgeReconnectMode,
        active: Arc<Mutex<Option<Arc<ActivePipeConn>>>>,
        reconnect_lock: tokio::sync::Mutex<()>,
        fallback_engine: tokio::sync::Mutex<Option<Arc<McpEngine>>>,
        notifications: broadcast::Sender<JsonRpcNotification>,
        next_seq: AtomicU64,
        next_conn_id: AtomicU64,
        last_server_pid: AtomicU32,
        stop: CancellationToken,
    }

    impl BridgeClientDispatcher {
        /// Connects to an already-running Control Center GUI bridge pipe and enables auto-reconnect.
        /// Returns `Ok(None)` if the pipe is not currently available.
        pub fn try_connect(
            client_label: &str,
            policy: &PolicyConfig,
            mode: BridgeReconnectMode,
            timeout: Duration,
        ) -> Result<Option<Arc<Self>>> {
            let pipe_name = bridge_pipe_name()?;
            Self::try_connect_on_pipe(pipe_name, client_label, policy, mode, timeout)
        }

        /// Creates an auto-reconnecting dispatcher for `McpRunMode::Auto` even if Control Center
        /// is not currently running (starts in standalone fallback and promotes to GUI once available).
        pub fn new_auto(client_label: &str, policy: &PolicyConfig) -> Result<Arc<Self>> {
            let pipe_name = bridge_pipe_name()?;
            let dispatcher = Self::construct(
                pipe_name,
                client_label.to_owned(),
                policy.clone(),
                BridgeReconnectMode::AutoFallbackStandalone,
            );
            // Fast initial probe so already-running Control Center attaches immediately.
            if let Ok(DialOutcome::Connected(conn)) =
                dispatcher.dial_once_blocking(Duration::from_millis(350))
            {
                dispatcher.install_connection(conn);
            }
            dispatcher.spawn_background_reconnector();
            Ok(dispatcher)
        }

        fn try_connect_on_pipe(
            pipe_name: String,
            client_label: &str,
            policy: &PolicyConfig,
            mode: BridgeReconnectMode,
            timeout: Duration,
        ) -> Result<Option<Arc<Self>>> {
            let dispatcher =
                Self::construct(pipe_name, client_label.to_owned(), policy.clone(), mode);
            match dispatcher.dial_once_blocking(timeout)? {
                DialOutcome::Connected(conn) => {
                    dispatcher.install_connection(conn);
                    dispatcher.spawn_background_reconnector();
                    Ok(Some(dispatcher))
                }
                DialOutcome::Unavailable => Ok(None),
                DialOutcome::Rejected(reason) => bail!("控制中心拒绝 MCP 协同连接：{reason}"),
            }
        }

        fn construct(
            pipe_name: String,
            client_label: String,
            policy: PolicyConfig,
            mode: BridgeReconnectMode,
        ) -> Arc<Self> {
            let (notifications, _) = broadcast::channel(128);
            Arc::new(Self {
                pipe_name,
                client_label,
                policy,
                mode,
                active: Arc::new(Mutex::new(None)),
                reconnect_lock: tokio::sync::Mutex::new(()),
                fallback_engine: tokio::sync::Mutex::new(None),
                notifications,
                next_seq: AtomicU64::new(1),
                next_conn_id: AtomicU64::new(1),
                last_server_pid: AtomicU32::new(0),
                stop: CancellationToken::new(),
            })
        }

        pub fn server_pid(&self) -> u32 {
            self.last_server_pid.load(Ordering::Acquire)
        }

        pub fn is_bridge_connected(&self) -> bool {
            self.active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|c| !c.conn_stop.is_cancelled())
        }

        fn install_connection(&self, conn: Arc<ActivePipeConn>) {
            self.last_server_pid
                .store(conn.server_pid, Ordering::Release);
            let prev = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace(conn);
            if let Some(old) = prev {
                old.shutdown();
            }
        }

        fn clear_connection_if_matches(&self, conn_id: u64) {
            let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|c| c.conn_id == conn_id) {
                *slot = None;
            }
        }

        fn dial_once_blocking(&self, timeout: Duration) -> Result<DialOutcome> {
            let Some(pipe) = Pipe::client_retry_busy(&self.pipe_name, timeout)? else {
                return Ok(DialOutcome::Unavailable);
            };

            let hello = ClientFrame::Hello {
                client_label: self.client_label.clone(),
                policy: self.policy.clone(),
            };
            pipe.send(&hello, || !self.stop.is_cancelled())?;
            let raw = pipe.receive_raw(Duration::from_secs(5), || !self.stop.is_cancelled())?;
            let server_pid = match ServerFrame::from_json_slice(&raw)? {
                ServerFrame::Welcome { server_pid, .. } => server_pid,
                ServerFrame::Rejected { reason } => return Ok(DialOutcome::Rejected(reason)),
                _ => bail!("控制中心 MCP 桥接握手响应无效"),
            };

            let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
            let (write_tx, mut write_rx) = mpsc::unbounded_channel::<ClientFrame>();
            let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
            let conn_stop = self.stop.child_token();

            let conn = Arc::new(ActivePipeConn {
                conn_id,
                server_pid,
                write_tx,
                pending: Arc::clone(&pending),
                conn_stop: conn_stop.clone(),
            });

            let pump_pending = Arc::clone(&pending);
            let pump_notifs = self.notifications.clone();
            let pump_stop = conn_stop.clone();
            let pump_active = Arc::clone(&self.active);

            std::thread::Builder::new()
                .name(format!("mcp-bridge-client-{conn_id}"))
                .spawn(move || {
                    let alive = || !pump_stop.is_cancelled();
                    while alive() {
                        while let Ok(frame) = write_rx.try_recv() {
                            if pipe.send(&frame, alive).is_err() {
                                pump_stop.cancel();
                                break;
                            }
                        }
                        if !alive() {
                            break;
                        }
                        match pipe.available() {
                            Ok(true) => match pipe.receive_raw(BRIDGE_IO_TIMEOUT, alive) {
                                Ok(raw) => match ServerFrame::from_json_slice(&raw) {
                                    Ok(ServerFrame::Response { seq, response }) => {
                                        if let Some((tx, _)) = pump_pending
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .remove(&seq)
                                        {
                                            let _ = tx.send(response);
                                        }
                                    }
                                    Ok(ServerFrame::Progress { seq, notification }) => {
                                        if let Some((_, cb)) = pump_pending
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .get(&seq)
                                        {
                                            cb(notification);
                                        }
                                    }
                                    Ok(ServerFrame::Notification { notification }) => {
                                        let _ = pump_notifs.send(notification);
                                    }
                                    _ => {}
                                },
                                Err(_) => {
                                    pump_stop.cancel();
                                    break;
                                }
                            },
                            Ok(false) => {}
                            Err(_) => {
                                pump_stop.cancel();
                                break;
                            }
                        }
                    }
                    // Clear this dead connection from the shared slot so subsequent calls auto-reconnect.
                    {
                        let mut slot = pump_active.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.as_ref().is_some_and(|c| c.conn_id == conn_id) {
                            *slot = None;
                        }
                    }
                    // Drop pending senders so in-flight callers get an explicit disconnect error.
                    pump_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                })
                .context("启动 MCP 桥接客户端线程失败")?;

            Ok(DialOutcome::Connected(conn))
        }

        fn spawn_background_reconnector(self: &Arc<Self>) {
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let weak = Arc::downgrade(self);
            handle.spawn(crate::box_fut(async move {
                loop {
                    let Some(this) = weak.upgrade() else {
                        break;
                    };
                    tokio::select! {
                        _ = this.stop.cancelled() => break,
                        _ = tokio::time::sleep(BACKGROUND_RECONNECT_INTERVAL) => {}
                    }
                    if this.stop.is_cancelled() || this.is_bridge_connected() {
                        continue;
                    }
                    // If standalone fallback currently owns active remote sessions, keep them alive
                    // until idle before switching back to the GUI bridge.
                    let fallback_busy = {
                        let guard = this.fallback_engine.lock().await;
                        if let Some(eng) = guard.as_ref() {
                            !eng.list_sessions().await.is_empty()
                        } else {
                            false
                        }
                    };
                    if fallback_busy {
                        continue;
                    }
                    let _ = this
                        .try_reconnect(Duration::from_millis(200), &this.stop, false)
                        .await;
                }
            }));
        }

        async fn try_reconnect(
            self: &Arc<Self>,
            budget: Duration,
            cancel: &CancellationToken,
            allow_relaunch: bool,
        ) -> Result<Option<Arc<ActivePipeConn>>> {
            let _guard = self.reconnect_lock.lock().await;
            if let Some(existing) = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|c| !c.conn_stop.is_cancelled())
            {
                return Ok(Some(existing));
            }

            let mut relaunched = false;
            let deadline = Instant::now() + budget;

            loop {
                if self.stop.is_cancelled() || cancel.is_cancelled() {
                    return Ok(None);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                let probe = remaining
                    .min(Duration::from_millis(200))
                    .max(Duration::from_millis(50));
                let this = Arc::clone(self);
                let outcome = crate::spawn_blocking_boxed(move || this.dial_once_blocking(probe))
                    .await
                    .context("MCP 桥接重连任务中断")?;

                match outcome {
                    Ok(DialOutcome::Connected(conn)) => {
                        let pid = conn.server_pid;
                        self.install_connection(Arc::clone(&conn));
                        // Shut down idle standalone fallback if one existed.
                        let mut fb = self.fallback_engine.lock().await;
                        if let Some(eng) = fb.as_ref()
                            && eng.list_sessions().await.is_empty()
                            && let Some(old_eng) = fb.take()
                        {
                            old_eng.shutdown().await;
                        }
                        tracing::info!(
                            server_pid = pid,
                            "reconnected to GUI Control Center MCP bridge"
                        );
                        return Ok(Some(conn));
                    }
                    Ok(DialOutcome::Rejected(reason)) => {
                        bail!("控制中心拒绝 MCP 协同连接：{reason}");
                    }
                    Ok(DialOutcome::Unavailable) => {
                        if allow_relaunch
                            && !relaunched
                            && self.mode == BridgeReconnectMode::RelaunchGuiHost
                        {
                            relaunched = true;
                            let _ = crate::mcp::launch_background_gui();
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "MCP bridge reconnect probe failed");
                    }
                }

                if Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::select! {
                    _ = self.stop.cancelled() => return Ok(None),
                    _ = cancel.cancelled() => return Ok(None),
                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                }
            }
        }

        async fn ensure_fallback_engine(&self) -> Result<Arc<McpEngine>> {
            let mut guard = self.fallback_engine.lock().await;
            if let Some(eng) = guard.as_ref() {
                return Ok(Arc::clone(eng));
            }
            let eng = McpEngine::new_standalone(self.policy.clone())?;
            *guard = Some(Arc::clone(&eng));
            tracing::info!(
                "Control Center unavailable; fell back to standalone headless MCP engine"
            );
            Ok(eng)
        }

        async fn acquire_conn_for_request(
            self: &Arc<Self>,
            cancel: &CancellationToken,
        ) -> Result<Option<Arc<ActivePipeConn>>> {
            if let Some(existing) = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|c| !c.conn_stop.is_cancelled())
            {
                return Ok(Some(existing));
            }

            let budget = match self.mode {
                BridgeReconnectMode::AttachOnly => ON_DEMAND_RECONNECT_TIMEOUT,
                BridgeReconnectMode::AutoFallbackStandalone => AUTO_RECONNECT_WAIT_BEFORE_FALLBACK,
                BridgeReconnectMode::RelaunchGuiHost => Duration::from_secs(12),
            };
            self.try_reconnect(budget, cancel, true).await
        }

        async fn send_over_conn(
            &self,
            conn: &Arc<ActivePipeConn>,
            request: JsonRpcRequest,
            cancel: &CancellationToken,
            progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ) -> std::result::Result<Option<JsonRpcResponse>, SendError> {
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            conn.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(seq, (tx, progress));

            if conn
                .write_tx
                .send(ClientFrame::Request { seq, request })
                .is_err()
            {
                conn.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&seq);
                self.clear_connection_if_matches(conn.conn_id);
                return Err(SendError::NotSent);
            }

            let write_tx = conn.write_tx.clone();
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = write_tx.send(ClientFrame::Cancel { seq });
                    conn.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&seq);
                    Err(SendError::Cancelled)
                }
                res = rx => match res {
                    Ok(resp) => Ok(resp),
                    Err(_) => {
                        self.clear_connection_if_matches(conn.conn_id);
                        Err(SendError::DisconnectedInFlight)
                    }
                }
            }
        }

        async fn handle_request_inner(
            self: &Arc<Self>,
            client_id: &str,
            client_label: &str,
            policy: &PolicyConfig,
            request: JsonRpcRequest,
            cancel: CancellationToken,
            progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ) -> Option<JsonRpcResponse> {
            let req_id = request.id.clone();

            // Try active bridge (or auto-reconnect). If sending fails before a single byte
            // leaves the channel (`SendError::NotSent`), transparently reconnect once and retry.
            for attempt in 0..2 {
                let conn = match self.acquire_conn_for_request(&cancel).await {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        if self.mode == BridgeReconnectMode::AutoFallbackStandalone {
                            match self.ensure_fallback_engine().await {
                                Ok(eng) => {
                                    return eng
                                        .handle_request(
                                            client_id,
                                            client_label,
                                            policy,
                                            request,
                                            cancel,
                                            progress,
                                        )
                                        .await;
                                }
                                Err(err) => {
                                    return req_id.map(|id| {
                                        JsonRpcResponse::err(
                                            id,
                                            ERR_INTERNAL,
                                            format!("控制中心未运行且无头回退初始化失败：{err:#}"),
                                            None,
                                        )
                                    });
                                }
                            }
                        }
                        return req_id.map(|id| {
                        JsonRpcResponse::err(
                            id,
                            ERR_INTERNAL,
                            "未检测到运行中的 OpenUUYC 控制中心，启动或重启控制中心后下次调用将自动恢复连接",
                            None,
                        )
                    });
                    }
                    Err(err) => {
                        if self.mode == BridgeReconnectMode::AutoFallbackStandalone {
                            if let Ok(eng) = self.ensure_fallback_engine().await {
                                return eng
                                    .handle_request(
                                        client_id,
                                        client_label,
                                        policy,
                                        request,
                                        cancel,
                                        progress,
                                    )
                                    .await;
                            }
                        }
                        return req_id.map(|id| {
                            JsonRpcResponse::err(id, ERR_INTERNAL, format!("{err:#}"), None)
                        });
                    }
                };

                match self
                    .send_over_conn(&conn, request.clone(), &cancel, Arc::clone(&progress))
                    .await
                {
                    Ok(resp) => return resp,
                    Err(SendError::NotSent) if attempt == 0 => {
                        // Pipe died while idle before anything was sent — reconnect and retry once.
                        continue;
                    }
                    Err(SendError::Cancelled) => {
                        return req_id
                            .map(|id| JsonRpcResponse::err(id, ERR_CANCELLED, "请求已取消", None));
                    }
                    Err(SendError::DisconnectedInFlight) | Err(SendError::NotSent) => {
                        return req_id.map(|id| {
                            JsonRpcResponse::err(
                                id,
                                ERR_INTERNAL,
                                "控制中心正在重启或桥接断开，下次调用将自动重连",
                                None,
                            )
                        });
                    }
                }
            }

            req_id.map(|id| {
                JsonRpcResponse::err(id, ERR_INTERNAL, "控制中心桥接重连失败，请稍后重试", None)
            })
        }

        pub async fn shutdown(&self) {
            self.stop.cancel();
            if let Some(conn) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
                conn.shutdown();
            }
            if let Some(eng) = self.fallback_engine.lock().await.take() {
                eng.shutdown().await;
            }
        }
    }

    enum SendError {
        NotSent,
        Cancelled,
        DisconnectedInFlight,
    }

    impl Drop for BridgeClientDispatcher {
        fn drop(&mut self) {
            self.stop.cancel();
            if let Some(conn) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
                conn.shutdown();
            }
        }
    }

    #[async_trait::async_trait]
    impl RequestDispatcher for Arc<BridgeClientDispatcher> {
        async fn handle_request(
            &self,
            client_id: &str,
            client_label: &str,
            policy: &PolicyConfig,
            request: JsonRpcRequest,
            cancel: CancellationToken,
            progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ) -> Option<JsonRpcResponse> {
            self.handle_request_inner(client_id, client_label, policy, request, cancel, progress)
                .await
        }

        fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
            self.notifications.subscribe()
        }

        async fn on_client_disconnected(&self, _client_id: &str) {
            self.shutdown().await;
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use crate::mcp::engine::{McpEngine, RequestDispatcher};
    use crate::mcp::policy::PolicyConfig;
    use crate::mcp::protocol::{
        ERR_INTERNAL, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    };
    use anyhow::{Result, bail};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BridgeReconnectMode {
        AttachOnly,
        AutoFallbackStandalone,
        RelaunchGuiHost,
    }

    pub struct BridgeServer;

    impl BridgeServer {
        pub fn start(
            _engine: Arc<McpEngine>,
            _runtime: tokio::runtime::Handle,
            _initial_enabled: bool,
        ) -> Result<Self> {
            bail!(
                "Linux 暂不支持控制中心命名管道桥接（请使用本地 HTTP MCP 服务或 --mode standalone）"
            )
        }

        pub fn set_enabled(&self, _enabled: bool) {}

        pub fn is_enabled(&self) -> bool {
            false
        }

        pub fn active_clients(&self) -> u64 {
            0
        }
    }

    pub struct BridgeClientDispatcher {
        policy: PolicyConfig,
        fallback_engine: tokio::sync::Mutex<Option<Arc<McpEngine>>>,
        notifications: broadcast::Sender<JsonRpcNotification>,
    }

    impl BridgeClientDispatcher {
        pub fn try_connect(
            _client_label: &str,
            _policy: &PolicyConfig,
            _mode: BridgeReconnectMode,
            _timeout: Duration,
        ) -> Result<Option<Arc<Self>>> {
            Ok(None)
        }

        pub fn new_auto(_client_label: &str, policy: &PolicyConfig) -> Result<Arc<Self>> {
            let (notifications, _) = broadcast::channel(128);
            Ok(Arc::new(Self {
                policy: policy.clone(),
                fallback_engine: tokio::sync::Mutex::new(None),
                notifications,
            }))
        }

        pub fn server_pid(&self) -> u32 {
            0
        }

        pub fn is_bridge_connected(&self) -> bool {
            false
        }

        async fn ensure_fallback_engine(&self) -> Result<Arc<McpEngine>> {
            let mut slot = self.fallback_engine.lock().await;
            if let Some(eng) = slot.as_ref() {
                return Ok(Arc::clone(eng));
            }
            let eng = McpEngine::new_standalone(self.policy.clone())?;
            *slot = Some(Arc::clone(&eng));
            Ok(eng)
        }

        pub async fn shutdown(&self) {
            if let Some(eng) = self.fallback_engine.lock().await.take() {
                eng.shutdown().await;
            }
        }
    }

    #[async_trait::async_trait]
    impl RequestDispatcher for Arc<BridgeClientDispatcher> {
        async fn handle_request(
            &self,
            client_id: &str,
            client_label: &str,
            policy: &PolicyConfig,
            request: JsonRpcRequest,
            cancel: CancellationToken,
            progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
        ) -> Option<JsonRpcResponse> {
            let req_id = request.id.clone();
            match self.ensure_fallback_engine().await {
                Ok(eng) => {
                    eng.handle_request(client_id, client_label, policy, request, cancel, progress)
                        .await
                }
                Err(err) => req_id.map(|id| {
                    JsonRpcResponse::err(
                        id,
                        ERR_INTERNAL,
                        format!("无头 MCP 引擎初始化失败：{err:#}"),
                        None,
                    )
                }),
            }
        }

        fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
            self.notifications.subscribe()
        }

        async fn on_client_disconnected(&self, _client_id: &str) {
            self.shutdown().await;
        }
    }
}

pub use imp::{BridgeClientDispatcher, BridgeReconnectMode, BridgeServer};
