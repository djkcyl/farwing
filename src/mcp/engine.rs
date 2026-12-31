//! Unified MCP execution engine: manages account binding, per-device tiered sessions
//! (`data_only` -> `snapshot` -> `interactive`), GUI handoff, idle video downgrade,
//! resource subscriptions, and tool dispatch.

use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::features::file_transfer::service as file_service;
use crate::features::port_mapping::service as port_service;
use crate::features::terminal::controller::service as terminal_service;
use crate::mcp::input_guard::{
    HeldInputLedger, register_mcp_device_activity, touch_mcp_device_activity,
    unregister_mcp_device_activity,
};
use crate::mcp::policy::{AuditLogger, PolicyConfig};
use crate::mcp::protocol::{
    CallToolResult, ERR_CANCELLED, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    ERR_PERMISSION_DENIED, ERR_RESOURCE_NOT_FOUND, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, initialize_result,
};
use crate::mcp::video_tap::{
    CapturedFrame, HeadlessVideoTap, capture_from_gui_viewer, is_gui_viewer_registered,
};
use crate::media::{ConnectionMediaOptions, VideoCodec};
use crate::session::controller::ControllerConnection;
use anyhow::{Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTier {
    DataOnly,
    Snapshot,
    Interactive,
}

impl SessionTier {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "data_only" | "data" => Ok(Self::DataOnly),
            "snapshot" => Ok(Self::Snapshot),
            "interactive" => Ok(Self::Interactive),
            other => bail!("未知会话层级 `{other}`，可选 data_only / snapshot / interactive"),
        }
    }
}

pub struct ManagedVideoLease {
    pub connection: ControllerConnection,
    pub tap: HeadlessVideoTap,
    pub track_id: String,
    pub codec: VideoCodec,
    pub last_used: Instant,
}

pub struct McpDeviceSession {
    pub device_id: String,
    pub alias: String,
    pub platform: i32,
    pub version_name: String,
    pub is_assistance: bool,
    pub assist_connect_id: Option<String>,
    pub data_conn: AsyncMutex<Option<ControllerConnection>>,
    pub stream_control_handle: crate::features::stream_control::StreamControlHandle,
    pub perf_monitor: crate::diagnostics::performance::PerformanceMonitor,
    pub(crate) peer_ext: Arc<crate::mcp::peer_ext::Controller>,
    pub tier: Mutex<SessionTier>,
    pub video: AsyncMutex<Option<ManagedVideoLease>>,
    pub(crate) terminal: Mutex<Option<terminal_service::Handle>>,
    pub(crate) files: Mutex<Option<file_service::Handle>>,
    pub(crate) ports: Mutex<Option<port_service::Handle>>,
    pub input_ledger: HeldInputLedger,
    pub created_at: Instant,
    pub last_activity: Mutex<Instant>,
    pub cancel: CancellationToken,
    pub created_virtual_screens: Mutex<Vec<i32>>,
}

impl McpDeviceSession {
    pub fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        touch_mcp_device_activity(&self.device_id);
    }

    pub fn current_tier(&self) -> SessionTier {
        *self.tier.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_tier(&self, tier: SessionTier) {
        *self.tier.lock().unwrap_or_else(|e| e.into_inner()) = tier;
    }

    pub fn stream_control(&self) -> crate::features::stream_control::StreamControlHandle {
        self.stream_control_handle.clone()
    }

    pub fn performance(&self) -> crate::diagnostics::performance::PerformanceMonitor {
        self.perf_monitor.clone()
    }

    pub(crate) fn peer_ext(&self) -> Arc<crate::mcp::peer_ext::Controller> {
        Arc::clone(&self.peer_ext)
    }

    pub(crate) async fn probe_peer_ext(
        &self,
        refresh: bool,
        cancel: &CancellationToken,
    ) -> Option<crate::mcp::peer_ext::HostCapabilities> {
        self.peer_ext.probe(refresh, cancel).await
    }

    /// Releases the headless video lease (returning `RtpForwarder` to `shared::Session`)
    /// without closing the underlying shared WebRTC connection or data leases.
    pub async fn release_headless_video(&self) {
        let lease = self.video.lock().await.take();
        if let Some(lease) = lease {
            lease.tap.stop();
            let _ = lease.connection.close().await;
            if self.current_tier() != SessionTier::DataOnly {
                self.set_tier(SessionTier::DataOnly);
            }
        }
    }

    /// Cleanly tears down inputs, annotations, headless video, and data lease.
    pub async fn shutdown(self: Arc<Self>) {
        let force_disconnect = self.is_assistance;
        self.shutdown_with_options(force_disconnect).await;
    }

    /// Tears down the MCP session. When `close_gui_and_disconnect` is true (default for
    /// Remote Assistance sessions), also closes any open Control Center GUI viewer window
    /// for this device and force-closes the underlying shared WebRTC session so the remote
    /// peer is guaranteed to disconnect cleanly.
    pub async fn shutdown_with_options(self: Arc<Self>, close_gui_and_disconnect: bool) {
        self.cancel.cancel();
        let control = self.stream_control();
        self.input_ledger.release_all(&control);
        let _ = control.annotation_toggle(false);
        self.release_headless_video().await;
        if let Some(term) = self
            .terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            term.close();
        }
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(ports) = self
            .ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            ports.set_enabled(false);
        }
        unregister_mcp_device_activity(&self.device_id);

        if close_gui_and_disconnect {
            crate::mcp::input_guard::request_gui_close_viewer(&self.device_id);
            let deadline = Instant::now() + Duration::from_millis(2500);
            while is_gui_viewer_registered(&self.device_id) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        if let Some(conn) = self.data_conn.lock().await.take() {
            if close_gui_and_disconnect {
                let _ = conn.force_close_shared_session().await;
            } else {
                let _ = conn.close_shared_lease().await;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CloseSessionOutcome {
    pub closed: bool,
    pub is_assistance: bool,
    pub gui_viewer_closed: bool,
    pub gui_viewer_still_open: bool,
    pub remote_disconnected: bool,
}

/// Abstract dispatcher implemented by both `McpEngine` (in-process) and
/// `BridgeClientDispatcher` (named pipe proxy to GUI Control Center).
#[async_trait::async_trait]
pub trait RequestDispatcher: Send + Sync {
    async fn handle_request(
        &self,
        client_id: &str,
        client_label: &str,
        policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse>;

    fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification>;

    async fn on_client_disconnected(&self, client_id: &str);
}

pub struct ToolContext<'a> {
    pub engine: &'a McpEngine,
    pub client_id: &'a str,
    pub policy: &'a PolicyConfig,
    pub cancel: CancellationToken,
    pub progress_token: Option<Value>,
    pub progress_cb: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
}

impl<'a> ToolContext<'a> {
    pub fn report_progress(&self, progress: f64, total: Option<f64>, message: impl Into<String>) {
        if let Some(token) = &self.progress_token {
            (self.progress_cb)(JsonRpcNotification::progress(
                token.clone(),
                progress,
                total,
                Some(message.into()),
            ));
        }
    }
}

/// Global reference to the GUI-hosted `McpEngine` (if Control Center is running),
/// used by the viewer startup path to seamlessly hand off headless video leases.
fn gui_engine_slot() -> &'static Mutex<Option<Arc<McpEngine>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<McpEngine>>>> = OnceLock::new();
    SLOT.get_or_init(Mutex::default)
}

pub fn register_gui_engine(engine: Option<Arc<McpEngine>>) {
    *gui_engine_slot().lock().unwrap_or_else(|e| e.into_inner()) = engine;
}

/// Called by the GUI viewer startup path before claiming `viewing` on `shared::Session`:
/// if MCP holds a headless video tap on `device_id`, release it smoothly so the GUI
/// viewer can immediately claim the `RtpForwarder` without dropping the connection.
pub async fn yield_mcp_video_for_gui(device_id: &str) {
    let engine = gui_engine_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(engine) = engine {
        engine.yield_headless_video(device_id).await;
    }
}

pub struct McpEngine {
    self_weak: Mutex<std::sync::Weak<McpEngine>>,
    client: Mutex<Option<Arc<AuthenticatedClient>>>,
    host_handle: Mutex<Option<crate::features::host::Handle>>,
    media_options: Mutex<ConnectionMediaOptions>,
    sessions: AsyncMutex<HashMap<String, Arc<McpDeviceSession>>>,
    subscriptions: Mutex<HashMap<String, HashSet<String>>>,
    notifications: broadcast::Sender<JsonRpcNotification>,
    audit: AuditLogger,
    base_policy: Mutex<PolicyConfig>,
    gui_hosted: bool,
    stop: CancellationToken,
}

/// Live runtime status published by the Control Center worker for the MCP configuration page.
#[derive(Clone, Debug, Default)]
pub struct McpGuiRuntimeStatus {
    pub bridge_enabled: bool,
    pub bridge_clients: u64,
    pub http_running: bool,
    pub http_url: Option<String>,
    pub http_error: Option<String>,
}

fn gui_runtime_status_slot() -> &'static Mutex<McpGuiRuntimeStatus> {
    static SLOT: OnceLock<Mutex<McpGuiRuntimeStatus>> = OnceLock::new();
    SLOT.get_or_init(Mutex::default)
}

pub fn update_gui_runtime_status(update: impl FnOnce(&mut McpGuiRuntimeStatus)) {
    let mut s = gui_runtime_status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    update(&mut s);
}

pub fn gui_runtime_status() -> McpGuiRuntimeStatus {
    gui_runtime_status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

impl McpEngine {
    /// Creates an engine backed by the Control Center GUI process.
    /// `client` and `host` are updated dynamically as the user logs in / out.
    pub fn new_gui_hosted(media_options: ConnectionMediaOptions) -> Arc<Self> {
        let initial_policy = crate::mcp::policy::load_local_settings().to_policy_config();
        Self::new_gui_hosted_with_policy(media_options, initial_policy)
    }

    pub fn new_gui_hosted_with_policy(
        media_options: ConnectionMediaOptions,
        policy: PolicyConfig,
    ) -> Arc<Self> {
        let (notifications, _) = broadcast::channel(256);
        let engine = Arc::new(Self {
            self_weak: Mutex::new(std::sync::Weak::new()),
            client: Mutex::new(None),
            host_handle: Mutex::new(None),
            media_options: Mutex::new(media_options),
            sessions: AsyncMutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            notifications,
            audit: AuditLogger::open_default(),
            base_policy: Mutex::new(policy),
            gui_hosted: true,
            stop: CancellationToken::new(),
        });
        *engine.self_weak.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&engine);
        register_gui_engine(Some(Arc::clone(&engine)));
        engine.spawn_idle_watchdog();
        engine
    }

    pub fn update_base_policy(&self, policy: PolicyConfig) {
        *self.base_policy.lock().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    pub fn base_policy(&self) -> PolicyConfig {
        self.base_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Creates a standalone headless engine loading the saved account session.
    /// If no saved session exists yet, still starts cleanly so local tools
    /// (`account_status`, `diag_local_codecs`, `diag_export_local`, etc.) work
    /// and remote tools return a clear login prompt instead of crashing MCP startup.
    pub fn new_standalone(policy: PolicyConfig) -> Result<Arc<Self>> {
        let (client, host) = match AuthenticatedClient::from_saved_session() {
            Ok(c) => {
                let h = c.host.clone();
                (Some(Arc::new(c)), Some(h))
            }
            Err(err) => {
                tracing::warn!(%err, "MCP standalone started without active login session");
                (None, None)
            }
        };
        let media = crate::media::preferences::load().unwrap_or_default();
        let (notifications, _) = broadcast::channel(256);
        let engine = Arc::new(Self {
            self_weak: Mutex::new(std::sync::Weak::new()),
            client: Mutex::new(client),
            host_handle: Mutex::new(host),
            media_options: Mutex::new(media),
            sessions: AsyncMutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            notifications,
            audit: AuditLogger::open_default(),
            base_policy: Mutex::new(policy),
            gui_hosted: false,
            stop: CancellationToken::new(),
        });
        *engine.self_weak.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&engine);
        engine.spawn_idle_watchdog();
        Ok(engine)
    }

    fn spawn_idle_watchdog(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        crate::spawn_boxed(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = interval.tick() => {
                        let Some(engine) = weak.upgrade() else { break };
                        let idle_secs = engine.base_policy().video_idle_downgrade_secs;
                        if idle_secs == 0 {
                            continue;
                        }
                        let sessions: Vec<Arc<McpDeviceSession>> = engine
                            .sessions
                            .lock()
                            .await
                            .values()
                            .cloned()
                            .collect();
                        for sess in sessions {
                            let elapsed = sess
                                .last_activity
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .elapsed();
                            if elapsed >= Duration::from_secs(idle_secs)
                                && sess.video.lock().await.is_some()
                            {
                                tracing::info!(
                                    device_id = %sess.device_id,
                                    idle_secs = elapsed.as_secs(),
                                    "auto-downgrading idle MCP video lease to data_only"
                                );
                                sess.input_ledger.release_all(&sess.stream_control());
                                sess.release_headless_video().await;
                                engine.notify_resource_updated(format!(
                                    "uuyc://sessions/{}/metrics",
                                    sess.device_id
                                ));
                            }
                        }
                    }
                }
            }
        });
    }

    pub fn is_gui_hosted(&self) -> bool {
        self.gui_hosted
    }

    pub(crate) fn set_gui_account(
        &self,
        client: Option<Arc<AuthenticatedClient>>,
        host: Option<crate::features::host::Handle>,
    ) {
        *self.client.lock().unwrap_or_else(|e| e.into_inner()) = client;
        *self.host_handle.lock().unwrap_or_else(|e| e.into_inner()) = host;
        self.notify_resource_updated("uuyc://account/status");
        self.notify_resource_updated("uuyc://devices");
    }

    pub fn set_media_options(&self, options: ConnectionMediaOptions) {
        *self.media_options.lock().unwrap_or_else(|e| e.into_inner()) = options;
    }

    pub fn has_account(&self) -> bool {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|c| c.is_active())
    }

    pub fn authenticated_client(&self) -> Result<Arc<AuthenticatedClient>> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|c| c.is_active())
            .ok_or_else(|| anyhow!("当前未登录账号或登录态已失效，请先在控制中心登录或运行 `OpenUUYC login`"))
    }

    pub(crate) fn host_handle(&self) -> Option<crate::features::host::Handle> {
        self.host_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn media_options(&self) -> ConnectionMediaOptions {
        *self.media_options.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn notify_resource_updated(&self, uri: impl Into<String>) {
        let uri = uri.into();
        let has_subs = self
            .subscriptions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|set| set.contains(&uri));
        if has_subs {
            let _ = self
                .notifications
                .send(JsonRpcNotification::resource_updated(uri));
        }
    }

    pub async fn yield_headless_video(&self, device_id: &str) {
        let sess = self.sessions.lock().await.get(device_id).cloned();
        if let Some(sess) = sess {
            sess.release_headless_video().await;
        }
    }

    pub async fn resolve_device(&self, device_id: &str) -> Result<DeviceInfo> {
        let client = self.authenticated_client()?;
        let list = client.list_devices().await?;
        if list.current_device.device_id == device_id {
            bail!("不能将本机设备 `{device_id}` 作为远端被控目标");
        }
        list.my_binded_devices
            .into_iter()
            .find(|d| d.device_id == device_id)
            .ok_or_else(|| anyhow!("未找到设备 `{device_id}`（请先调用 device_list 核实设备 ID）"))
    }

    pub async fn get_session(&self, device_id: &str) -> Option<Arc<McpDeviceSession>> {
        self.sessions.lock().await.get(device_id).cloned()
    }

    pub async fn list_sessions(&self) -> Vec<Arc<McpDeviceSession>> {
        self.sessions.lock().await.values().cloned().collect()
    }

    pub async fn ensure_session_ref(
        &self,
        device_id: &str,
        tier: SessionTier,
        force_takeover: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<McpDeviceSession>> {
        let arc = self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .ok_or_else(|| anyhow!("MCP 引擎已关闭"))?;
        arc.ensure_session(device_id, tier, force_takeover, cancel)
            .await
    }

    pub async fn ensure_session(
        self: &Arc<Self>,
        device_id: &str,
        tier: SessionTier,
        force_takeover: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<McpDeviceSession>> {
        if let Some(existing) = self.sessions.lock().await.get(device_id).cloned() {
            if !existing.cancel.is_cancelled() {
                existing.touch();
                if matches!(tier, SessionTier::Snapshot | SessionTier::Interactive) {
                    self.ensure_video_ready(&existing, tier, cancel).await?;
                }
                return Ok(existing);
            }
            self.sessions.lock().await.remove(device_id);
        }

        let client = self.authenticated_client()?;
        let device = self.resolve_device(device_id).await?;
        ensure!(
            matches!(device.platform, 1 | 4 | 8)
                && device.controllable
                && device.controlled_support
                && device.is_connected(),
            "设备 `{}` ({}) 当前不可连接（在线={}，允许被控={}，支持被控={}）",
            device.alias,
            device.device_id,
            device.is_connected(),
            device.controllable,
            device.controlled_support
        );

        let takeover = if force_takeover {
            Some(crate::session::controller::takeover::Approval::confirmed(&device))
        } else {
            None
        };
        let policy = client
            .feature_catalog()
            .policy(device.platform, &device.version_name);
        let options = self.media_options();

        let data_conn = ControllerConnection::connect_files(
            &client,
            &device,
            policy,
            options,
            cancel,
            takeover,
        )
        .await
        .map_err(|err| {
            if err
                .downcast_ref::<crate::session::controller::takeover::Required>()
                .is_some()
            {
                anyhow!(
                    "设备 `{}` 当前已有活跃远控连接，如需强行接管请在 admin 权限档位下传入 `takeover: true`",
                    device.alias
                )
            } else {
                err
            }
        })?;

        let stream_control_handle = data_conn.stream_control_handle();
        // `connect_files` leaves keyboard_platform unset (0) until GUI viewing takes ownership.
        // Initialize it upfront so headless MCP `input_key_press` / `input_type_text` work without GUI.
        stream_control_handle
            .mouse()
            .set_keyboard_platform(device.platform);
        let perf_monitor = data_conn.performance_monitor();
        let peer_ext = data_conn.mcp_ext();
        let sess_cancel = client.ended().child_token();
        let sess = Arc::new(McpDeviceSession {
            device_id: device.device_id.clone(),
            alias: device.alias.clone(),
            platform: device.platform,
            version_name: device.version_name.clone(),
            is_assistance: false,
            assist_connect_id: None,
            data_conn: AsyncMutex::new(Some(data_conn)),
            stream_control_handle,
            perf_monitor,
            peer_ext,
            tier: Mutex::new(SessionTier::DataOnly),
            video: AsyncMutex::new(None),
            terminal: Mutex::new(None),
            files: Mutex::new(None),
            ports: Mutex::new(None),
            input_ledger: HeldInputLedger::default(),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
            cancel: sess_cancel,
            created_virtual_screens: Mutex::new(Vec::new()),
        });

        let weak_engine = Arc::downgrade(self);
        let did = device.device_id.clone();
        let rt_handle = tokio::runtime::Handle::current();
        register_mcp_device_activity(
            &device.device_id,
            &device.alias,
            false,
            None,
            Arc::new(move || {
                if let Some(eng) = weak_engine.upgrade() {
                    let id = did.clone();
                    rt_handle.spawn(crate::box_fut(async move {
                        let _ = eng.close_session(&id, None).await;
                    }));
                }
            }),
        );

        self.sessions
            .lock()
            .await
            .insert(device.device_id.clone(), Arc::clone(&sess));
        self.notify_resource_updated("uuyc://sessions");

        if matches!(tier, SessionTier::Snapshot | SessionTier::Interactive) {
            self.ensure_video_ready(&sess, tier, cancel).await?;
        }

        Ok(sess)
    }

    pub async fn open_assist_session(
        &self,
        mut request: crate::account::assist::AssistRequest,
        reporter: Option<&crate::session::controller::ConnectionProgressReporter>,
        cancel: &CancellationToken,
    ) -> Result<Arc<McpDeviceSession>> {
        let client = self.authenticated_client()?;
        let arc_self = self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .ok_or_else(|| anyhow!("MCP 引擎已关闭"))?;

        // If caller did not pass a verification code, check saved assistance codes.
        if !request.has_code()
            && let Ok((saved_code, _)) = client
                .resolve_assist_code(request.connect_id.clone(), String::new(), None)
                .await
            && !saved_code.is_empty()
        {
            request = crate::account::assist::AssistRequest::new(&request.connect_id, saved_code)?;
        }

        let connect_id = request.connect_id.clone();
        let options = self.media_options();
        let (data_conn, reply) = Box::pin(ControllerConnection::connect_mcp_assist(
            &client,
            request,
            options,
            reporter,
            cancel,
        ))
        .await?;

        let device_id = reply.publisher_device_id.clone();
        let alias = if reply.device_name.trim().is_empty() {
            format!("远程协助 {connect_id}")
        } else {
            reply.device_name.clone()
        };

        // Reuse existing active session if already open for the same peer.
        if let Some(existing) = self.sessions.lock().await.get(&device_id).cloned()
            && !existing.cancel.is_cancelled()
        {
            let _ = data_conn.close_shared_lease().await;
            existing.touch();
            return Ok(existing);
        }

        let stream_control_handle = data_conn.stream_control_handle();
        stream_control_handle
            .mouse()
            .set_keyboard_platform(reply.publisher_platform);
        let perf_monitor = data_conn.performance_monitor();
        let peer_ext = data_conn.mcp_ext();
        let sess_cancel = client.ended().child_token();
        let sess = Arc::new(McpDeviceSession {
            device_id: device_id.clone(),
            alias: alias.clone(),
            platform: reply.publisher_platform,
            version_name: reply.publisher_version_name.clone(),
            is_assistance: true,
            assist_connect_id: Some(connect_id.clone()),
            data_conn: AsyncMutex::new(Some(data_conn)),
            stream_control_handle,
            perf_monitor,
            peer_ext,
            tier: Mutex::new(SessionTier::DataOnly),
            video: AsyncMutex::new(None),
            terminal: Mutex::new(None),
            files: Mutex::new(None),
            ports: Mutex::new(None),
            input_ledger: HeldInputLedger::default(),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
            cancel: sess_cancel,
            created_virtual_screens: Mutex::new(Vec::new()),
        });

        let weak_engine = Arc::downgrade(&arc_self);
        let did = device_id.clone();
        let rt_handle = tokio::runtime::Handle::current();
        register_mcp_device_activity(
            &device_id,
            &alias,
            true,
            Some(connect_id),
            Arc::new(move || {
                if let Some(eng) = weak_engine.upgrade() {
                    let id = did.clone();
                    rt_handle.spawn(crate::box_fut(async move {
                        let _ = eng.close_session(&id, None).await;
                    }));
                }
            }),
        );

        self.sessions
            .lock()
            .await
            .insert(device_id, Arc::clone(&sess));
        self.notify_resource_updated("uuyc://sessions");

        Ok(sess)
    }

    /// Ensures the session can capture frames (either via an open GUI viewer or via
    /// an on-demand `HeadlessVideoTap` lease on the same `shared::Session`).
    pub async fn ensure_video_ready(
        &self,
        session: &Arc<McpDeviceSession>,
        target_tier: SessionTier,
        cancel: &CancellationToken,
    ) -> Result<()> {
        session.touch();
        session.set_tier(target_tier);
        session
            .stream_control()
            .mouse()
            .set_keyboard_platform(session.platform);

        // If a GUI viewer window is already rendering this device, reuse its frames
        // directly — zero extra decoding and zero viewing-lease conflict!
        if is_gui_viewer_registered(&session.device_id) {
            session.release_headless_video().await;
            session.set_tier(target_tier);
            return Ok(());
        }

        let mut guard = session.video.lock().await;
        if let Some(lease) = guard.as_mut() {
            lease.last_used = Instant::now();
            return Ok(());
        }

        let client = self.authenticated_client()?;
        let options = self.media_options();
        let (mut video_conn, track_id, codec, tap) =
            ControllerConnection::acquire_mcp_headless_video(
                &client,
                &session.device_id,
                &session.alias,
                session.is_assistance,
                options,
                cancel,
            )
            .await?;

        // Ensure screen capture is enabled on at least one monitor.
        let _ = video_conn.activate_mcp_video_capture().await;
        *guard = Some(ManagedVideoLease {
            connection: video_conn,
            tap,
            track_id,
            codec,
            last_used: Instant::now(),
        });
        Ok(())
    }

    pub async fn capture_session_frame(
        &self,
        session: &Arc<McpDeviceSession>,
        screen_id: Option<i32>,
        min_timestamp: Option<Instant>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<CapturedFrame> {
        session.touch();
        if let Some(sid) = screen_id {
            let _ = session.stream_control().set_screen_capture(sid, true).await;
        }

        // Fast path: capture from already-open GUI viewer if present.
        if is_gui_viewer_registered(&session.device_id) {
            if let Some(frame) =
                capture_from_gui_viewer(&session.device_id, min_timestamp, timeout, cancel).await?
            {
                return Ok(frame);
            }
        }

        self.ensure_video_ready(session, SessionTier::Snapshot, cancel)
            .await?;

        let guard = session.video.lock().await;
        let lease = guard
            .as_ref()
            .ok_or_else(|| anyhow!("未能建立无头视频抓帧管线"))?;
        lease.tap.capture_frame(min_timestamp, timeout, cancel).await
    }

    pub async fn close_session(
        &self,
        device_id: &str,
        close_gui: Option<bool>,
    ) -> Result<CloseSessionOutcome> {
        let had_gui_viewer = is_gui_viewer_registered(device_id);
        let removed = self.sessions.lock().await.remove(device_id);
        if let Some(sess) = removed {
            let is_assistance = sess.is_assistance;
            let should_close_gui = close_gui.unwrap_or(is_assistance);
            sess.shutdown_with_options(should_close_gui).await;
            self.notify_resource_updated("uuyc://sessions");
            let still_open = is_gui_viewer_registered(device_id);
            Ok(CloseSessionOutcome {
                closed: true,
                is_assistance,
                gui_viewer_closed: had_gui_viewer && !still_open,
                gui_viewer_still_open: still_open,
                remote_disconnected: should_close_gui || !still_open,
            })
        } else if close_gui == Some(true) && had_gui_viewer {
            crate::mcp::input_guard::request_gui_close_viewer(device_id);
            let deadline = Instant::now() + Duration::from_millis(2500);
            while is_gui_viewer_registered(device_id) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let still_open = is_gui_viewer_registered(device_id);
            Ok(CloseSessionOutcome {
                closed: !still_open,
                is_assistance: false,
                gui_viewer_closed: !still_open,
                gui_viewer_still_open: still_open,
                remote_disconnected: !still_open,
            })
        } else {
            Ok(CloseSessionOutcome {
                closed: false,
                is_assistance: false,
                gui_viewer_closed: false,
                gui_viewer_still_open: had_gui_viewer,
                remote_disconnected: !had_gui_viewer,
            })
        }
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        let all: Vec<Arc<McpDeviceSession>> = self
            .sessions
            .lock()
            .await
            .drain()
            .map(|(_, v)| v)
            .collect();
        for sess in all {
            sess.shutdown().await;
        }
        if self.gui_hosted {
            register_gui_engine(None);
        } else if let Some(client) = self.client.lock().unwrap_or_else(|e| e.into_inner()).take() {
            client.retire();
        }
    }

    async fn dispatch_inner(
        &self,
        client_id: &str,
        client_label: &str,
        client_policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        progress_cb: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse> {
        let effective_policy = self.base_policy().intersect(client_policy);
        let id = request.id.clone();
        let progress_token = request.progress_token();
        let params = request.params.unwrap_or(Value::Null);

        // Notifications do not produce a JSON-RPC response.
        if request.method.starts_with("notifications/") {
            return None;
        }

        let Some(req_id) = id else {
            return None;
        };

        let result: std::result::Result<Value, (i32, String)> = match request.method.as_str() {
            "initialize" => {
                let ver = params.get("protocolVersion").and_then(Value::as_str);
                Ok(initialize_result(ver))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let list = crate::mcp::tools::list_tools(&effective_policy);
                Ok(json!({ "tools": list }))
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    return Some(JsonRpcResponse::err(
                        req_id,
                        ERR_INVALID_PARAMS,
                        "missing required `name` parameter",
                        None,
                    ));
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                let started = Instant::now();
                let device_id_hint = args
                    .get("device_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                // Device scope check if tool targets a device_id.
                // Already-established Remote Assistance sessions were explicitly approved via
                // `assist_connect` and peer authorization, so only `deny_devices` blocks them
                // (allowlist UI only contains bound account devices).
                if let Some(did) = device_id_hint.as_deref() {
                    let is_active_assist = self
                        .sessions
                        .lock()
                        .await
                        .get(did)
                        .is_some_and(|s| s.is_assistance);
                    let scope_check = if is_active_assist {
                        if effective_policy.deny_devices.contains(did) {
                            Err(anyhow!("设备 `{did}` 已被本地 MCP 黑名单策略禁止访问"))
                        } else {
                            Ok(())
                        }
                    } else {
                        effective_policy.check_device(did)
                    };
                    if let Err(err) = scope_check {
                        let msg = err.to_string();
                        self.audit.record(
                            client_label,
                            tool_name,
                            Some(did),
                            &args,
                            false,
                            started.elapsed().as_millis() as u64,
                            &msg,
                        );
                        return Some(JsonRpcResponse::err(
                            req_id,
                            ERR_PERMISSION_DENIED,
                            msg,
                            None,
                        ));
                    }
                }

                let ctx = ToolContext {
                    engine: self,
                    client_id,
                    policy: &effective_policy,
                    cancel: cancel.clone(),
                    progress_token,
                    progress_cb,
                };

                let call_outcome =
                    Box::pin(crate::mcp::tools::call_tool(&ctx, tool_name, args.clone())).await;
                let elapsed_ms = started.elapsed().as_millis() as u64;

                match call_outcome {
                    Ok(tool_res) => {
                        let summary = if tool_res.is_error {
                            tool_res
                                .content
                                .first()
                                .map(|c| match c {
                                    crate::mcp::protocol::ContentBlock::Text { text } => {
                                        text.clone()
                                    }
                                    crate::mcp::protocol::ContentBlock::Image { .. } => {
                                        "image".into()
                                    }
                                })
                                .unwrap_or_else(|| "tool error".into())
                        } else {
                            "ok".into()
                        };
                        self.audit.record(
                            client_label,
                            tool_name,
                            device_id_hint.as_deref(),
                            &args,
                            !tool_res.is_error,
                            elapsed_ms,
                            &summary,
                        );
                        Ok(serde_json::to_value(tool_res).unwrap_or_else(|_| json!({})))
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        self.audit.record(
                            client_label,
                            tool_name,
                            device_id_hint.as_deref(),
                            &args,
                            false,
                            elapsed_ms,
                            &msg,
                        );
                        if cancel.is_cancelled() {
                            Err((ERR_CANCELLED, msg))
                        } else {
                            let res = CallToolResult::error(msg);
                            Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({})))
                        }
                    }
                }
            }
            "resources/list" => Ok(json!({
                "resources": crate::mcp::resources::list_resources(self).await
            })),
            "resources/templates/list" => Ok(json!({
                "resourceTemplates": crate::mcp::resources::list_resource_templates()
            })),
            "resources/read" => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return Some(JsonRpcResponse::err(
                        req_id,
                        ERR_INVALID_PARAMS,
                        "missing required `uri` parameter",
                        None,
                    ));
                };
                match crate::mcp::resources::read_resource(self, &effective_policy, uri).await {
                    Ok(content) => Ok(json!({ "contents": [content] })),
                    Err(err) => Err((ERR_RESOURCE_NOT_FOUND, format!("{err:#}"))),
                }
            }
            "resources/subscribe" => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return Some(JsonRpcResponse::err(
                        req_id,
                        ERR_INVALID_PARAMS,
                        "missing required `uri` parameter",
                        None,
                    ));
                };
                self.subscriptions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(client_id.to_owned())
                    .or_default()
                    .insert(uri.to_owned());
                Ok(json!({}))
            }
            "resources/unsubscribe" => {
                if let Some(uri) = params.get("uri").and_then(Value::as_str)
                    && let Some(set) = self
                        .subscriptions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(client_id)
                {
                    set.remove(uri);
                }
                Ok(json!({}))
            }
            "prompts/list" => Ok(json!({
                "prompts": crate::mcp::prompts::list_prompts()
            })),
            "prompts/get" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(JsonRpcResponse::err(
                        req_id,
                        ERR_INVALID_PARAMS,
                        "missing required `name` parameter",
                        None,
                    ));
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match crate::mcp::prompts::get_prompt(name, &args) {
                    Ok((description, messages)) => Ok(json!({
                        "description": description,
                        "messages": messages
                    })),
                    Err(err) => Err((ERR_INVALID_PARAMS, format!("{err:#}"))),
                }
            }
            other => Err((ERR_METHOD_NOT_FOUND, format!("unknown MCP method `{other}`"))),
        };

        Some(match result {
            Ok(val) => JsonRpcResponse::ok(req_id, val),
            Err((code, msg)) => JsonRpcResponse::err(req_id, code, msg, None),
        })
    }
}

#[async_trait::async_trait]
impl RequestDispatcher for McpEngine {
    async fn handle_request(
        &self,
        client_id: &str,
        client_label: &str,
        policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse> {
        self.dispatch_inner(client_id, client_label, policy, request, cancel, progress)
            .await
    }

    fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
        self.notifications.subscribe()
    }

    async fn on_client_disconnected(&self, client_id: &str) {
        self.subscriptions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        // Release any held remote keys when a client disconnects so keys can never get stuck.
        let sessions = self.list_sessions().await;
        for sess in sessions {
            sess.input_ledger.release_all(&sess.stream_control());
        }
    }
}

impl McpEngine {
    pub async fn handle_request(
        &self,
        client_id: &str,
        client_label: &str,
        policy: &PolicyConfig,
        request: JsonRpcRequest,
        cancel: CancellationToken,
        progress: Arc<dyn Fn(JsonRpcNotification) + Send + Sync>,
    ) -> Option<JsonRpcResponse> {
        self.dispatch_inner(client_id, client_label, policy, request, cancel, progress)
            .await
    }
}
