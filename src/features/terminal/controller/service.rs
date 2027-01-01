//! Device-scoped controller Remote Terminal service and multi-tab protocol client.

use super::emulator::Emulator;
use crate::account::client::AuthenticatedClient;
use crate::features::terminal::protocol::{
    CodeMessagePayload, DEFAULT_COLS, DEFAULT_ROWS, ExitPayload, Frame, FrameType,
    KillSessionPayload, NativeMessage, NativeSessionMeta, OPTION_CLI_MUX, OpenPayload, Packet,
    ResizePayload, SessionSummary, ShellOption, SignalPayload, TerminalPb, UnlockPayload,
};
use crate::session::controller::ControllerConnection;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const STDIN_CHUNK_MAX: usize = 240 * 1024;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn zeroize_string(s: &mut String) {
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

fn zeroize_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Connecting,
    CheckingEnv,
    Locked { error: Option<String> },
    Ready,
    Disconnected(String),
}

#[derive(Clone)]
pub(crate) struct TakeoverRequest {
    pub id: u64,
    pub device: crate::account::api::DeviceInfo,
}

pub(crate) struct TabRuntime {
    pub name: String,
    pub shell: String,
    pub shell_label: Option<String>,
    pub title: Option<String>,
    pub elevated: bool,
    pub exited: Option<i32>,
    pub unread: bool,
    pub emulator: Emulator,
}

#[derive(Clone)]
pub(crate) struct TabInfo {
    pub session_id: u32,
    pub name: String,
    pub shell: String,
    pub shell_label: Option<String>,
    pub title: Option<String>,
    pub elevated: bool,
    pub exited: Option<i32>,
    pub unread: bool,
    pub runtime: Arc<Mutex<TabRuntime>>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub phase: Phase,
    pub remote_platform: i32,
    pub native_enhanced: bool,
    pub elevation_allowed: bool,
    pub elevation_available: bool,
    pub elevation_reason: Option<String>,
    pub available_shells: Vec<ShellOption>,
    pub native_meta: BTreeMap<u32, NativeSessionMeta>,
    pub sessions: Vec<SessionSummary>,
    pub tabs: Vec<TabInfo>,
    pub active_tab: Option<u32>,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
    pub takeover: Option<TakeoverRequest>,
    pub unlock_pending: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            phase: Phase::Connecting,
            remote_platform: 1,
            native_enhanced: false,
            elevation_allowed: false,
            elevation_available: false,
            elevation_reason: None,
            available_shells: Vec::new(),
            native_meta: BTreeMap::new(),
            sessions: Vec::new(),
            tabs: Vec::new(),
            active_tab: None,
            notice: None,
            error: None,
            busy: true,
            takeover: None,
            unlock_pending: false,
        }
    }
}

pub(crate) enum Command {
    Unlock(String),
    OpenNew {
        shell: String,
        name: String,
        cols: u16,
        rows: u16,
        elevated: bool,
    },
    Attach {
        session_id: u32,
        cols: u16,
        rows: u16,
    },
    RestartTab {
        session_id: u32,
        cols: u16,
        rows: u16,
    },
    SelectTab(u32),
    DetachTab(u32),
    KillSession(u32),
    RenameSession {
        session_id: u32,
        name: String,
    },
    Stdin {
        session_id: u32,
        data: Vec<u8>,
    },
    Resize {
        session_id: u32,
        cols: u16,
        rows: u16,
    },
    Signal {
        session_id: u32,
        sig: String,
    },
    RefreshSessions,
    ClearNotice,
    Retry,
    Takeover(u64, crate::session::controller::takeover::Approval),
    Shutdown,
}

#[derive(Clone)]
pub(crate) struct Handle {
    state: Arc<Mutex<Snapshot>>,
    commands: mpsc::UnboundedSender<(u64, Command)>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    viewport_grid: Arc<Mutex<Option<(u16, u16)>>>,
    stop: CancellationToken,
}

impl Handle {
    pub(crate) fn set_repaint_ctx(&self, ctx: egui::Context) {
        *lock(&self.repaint) = Some(ctx);
    }

    pub(crate) fn set_viewport_grid(&self, cols: u16, rows: u16) {
        *lock(&self.viewport_grid) = Some((cols.clamp(20, 500), rows.clamp(5, 200)));
    }

    pub(crate) fn send(&self, command: Command) -> Result<()> {
        let power = crate::platform::suspend::state();
        ensure!(!power.suspended, "系统正在休眠，终端操作未发送");
        self.commands
            .send((power.epoch, command))
            .map_err(|_| anyhow::anyhow!("终端服务已关闭"))
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        lock(&self.state).clone()
    }

    pub(crate) fn close(&self) {
        // Send Shutdown WITHOUT cancelling `stop` first so `run()` can send
        // FrameType::Detach for every open tab before tearing down the lease.
        if self
            .commands
            .send((crate::platform::suspend::state().epoch, Command::Shutdown))
            .is_err()
        {
            self.stop.cancel();
        }
    }
}

fn services() -> &'static Mutex<HashMap<String, Handle>> {
    static SERVICES: std::sync::OnceLock<Mutex<HashMap<String, Handle>>> =
        std::sync::OnceLock::new();
    SERVICES.get_or_init(Mutex::default)
}

fn jobs() -> &'static Mutex<Vec<(CancellationToken, CancellationToken)>> {
    static JOBS: std::sync::OnceLock<Mutex<Vec<(CancellationToken, CancellationToken)>>> =
        std::sync::OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}

fn key(controller: &str, target: &str) -> String {
    format!("{controller}:{target}")
}

pub(crate) fn is_active(controller: &str, target: &str) -> bool {
    lock(services())
        .get(&key(controller, target))
        .is_some_and(|h| !h.stop.is_cancelled() && !h.commands.is_closed())
}

pub(crate) async fn shutdown_all() {
    let all = std::mem::take(&mut *lock(jobs()));
    for (stop, _) in &all {
        stop.cancel();
    }
    lock(services()).clear();
    for (_, done) in all {
        done.cancelled().await;
    }
}

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    let mut map = lock(services());
    map.retain(|_, h| !h.stop.is_cancelled() && !h.commands.is_closed());
    let k = key(&client.device_id(), &device.device_id);
    if let Some(existing) = map.get(&k) {
        return existing.clone();
    }

    let state = Arc::new(Mutex::new(Snapshot {
        remote_platform: device.platform,
        ..Snapshot::default()
    }));
    let repaint: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    let viewport_grid: Arc<Mutex<Option<(u16, u16)>>> = Arc::new(Mutex::new(None));
    let stop = client.ended().child_token();
    let (commands, rx) = mpsc::unbounded_channel();
    let done = CancellationToken::new();
    {
        let mut list = lock(jobs());
        list.retain(|(_, d)| !d.is_cancelled());
        list.push((stop.clone(), done.clone()));
    }

    let shared = Arc::clone(&state);
    let repaint_worker = Arc::clone(&repaint);
    let viewport_worker = Arc::clone(&viewport_grid);
    let cancel = stop.clone();
    let service_key = k.clone();
    crate::spawn_boxed(async move {
        let _done = done.drop_guard();
        run(
            client,
            device,
            options,
            rx,
            cancel,
            Arc::clone(&shared),
            Arc::clone(&repaint_worker),
            viewport_worker,
        )
        .await;
        lock(services()).remove(&service_key);
        request_repaint(&repaint_worker);
    });

    let handle = Handle {
        state,
        commands,
        repaint,
        viewport_grid,
        stop,
    };
    map.insert(k, handle.clone());
    handle
}

fn request_repaint(repaint: &Arc<Mutex<Option<egui::Context>>>) {
    if let Some(ctx) = lock(repaint).as_ref() {
        ctx.request_repaint();
    }
}

fn new_takeover_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn next_request_id() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

async fn connect(
    client: &AuthenticatedClient,
    device: &crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    stop: &CancellationToken,
    takeover: Option<crate::session::controller::takeover::Approval>,
) -> Result<ControllerConnection> {
    let _power = crate::platform::suspend::Cancellation::new(stop)?;
    let list = tokio::select! {
        biased;
        _ = stop.cancelled() => anyhow::bail!("已取消连接"),
        result = client.list_devices() => result?,
    };
    let current = list
        .my_binded_devices
        .iter()
        .find(|d| d.device_id == device.device_id)
        .context("设备已不在当前账号中")?;
    ensure!(
        matches!(current.platform, 1 | 4 | 8)
            && current.controllable
            && current.controlled_support
            && current.is_connected(),
        "设备当前不可连接"
    );
    ensure!(
        current.device_id != client.device_id(),
        "不能连接本机虚拟设备"
    );
    let policy = client
        .feature_catalog()
        .policy(current.platform, &current.version_name);
    ensure!(
        policy.supports(crate::account::feature_ability::Feature::RemoteTerminal)
            || policy.supports(crate::account::feature_ability::Feature::RemoteTerminalV2),
        "被控端版本不支持远程终端，请更新被控端"
    );
    ControllerConnection::connect_terminal(client, current, policy, options, stop, takeover).await
}

struct PendingOpen {
    shell: String,
    name: String,
    cols: u16,
    rows: u16,
    elevated: bool,
}

#[allow(clippy::too_many_arguments)]
async fn run(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    mut commands: mpsc::UnboundedReceiver<(u64, Command)>,
    stop: CancellationToken,
    state: Arc<Mutex<Snapshot>>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    viewport_grid: Arc<Mutex<Option<(u16, u16)>>>,
) {
    let mut tabs: BTreeMap<u32, TabInfo> = BTreeMap::new();
    let mut pending_opens: std::collections::VecDeque<PendingOpen> = Default::default();
    let mut pending_kills: std::collections::VecDeque<u32> = Default::default();
    let mut auto_opened_initial = false;
    let mut active_transport: Option<Arc<crate::features::terminal::Transport>> = None;
    let mut incoming: Option<mpsc::UnboundedReceiver<Vec<u8>>> = None;
    let mut alive: Option<tokio::task::JoinHandle<Result<()>>> = None;
    let mut request_stop: Option<tokio::sync::oneshot::Sender<()>> = None;
    let mut pending_connect: Option<tokio::task::JoinHandle<Result<ControllerConnection>>> = None;
    let mut attempt = stop.child_token();
    let mut takeover: Option<crate::session::controller::takeover::Approval> = None;
    let mut should_connect = true;
    let mut power = crate::platform::suspend::subscribe().ok();
    let mut power_state = crate::platform::suspend::state();

    loop {
        if stop.is_cancelled() {
            break;
        }
        let now = crate::platform::suspend::state();
        let interrupted = now.epoch != power_state.epoch;
        if now.suspended || interrupted {
            teardown_connection(
                &mut attempt,
                &mut pending_connect,
                &mut request_stop,
                &mut alive,
                &mut active_transport,
                &mut incoming,
            )
            .await;
            tabs.clear();
            pending_opens.clear();
            pending_kills.clear();
            auto_opened_initial = false;
            reset_native_state(&state);
            sync_tabs_snapshot(&tabs, &state);
            if now.suspended {
                let mut s = lock(&state);
                s.phase = Phase::Disconnected("系统休眠，远程终端已暂停".into());
                s.busy = false;
                request_repaint(&repaint);
            } else if interrupted {
                should_connect = true;
            }
        }
        power_state = now;

        if should_connect
            && !now.suspended
            && pending_connect.is_none()
            && active_transport.is_none()
        {
            should_connect = false;
            attempt = stop.child_token();
            let cancel = attempt.clone();
            let c = Arc::clone(&client);
            let d = device.clone();
            let approval = takeover.take();
            {
                let mut s = lock(&state);
                s.phase = Phase::Connecting;
                s.busy = true;
                s.error = None;
                s.takeover = None;
                s.unlock_pending = false;
            }
            request_repaint(&repaint);
            pending_connect = Some(crate::spawn_boxed(async move {
                let conn = connect(&c, &d, options, &cancel, approval).await?;
                let ready = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(anyhow::anyhow!("已取消连接")),
                    res = conn.wait_terminal_ready() => res,
                };
                if let Err(error) = ready {
                    let _ = conn.close().await;
                    return Err(error);
                }
                Ok(conn)
            }));
        }

        if pending_connect.as_ref().is_some_and(|t| t.is_finished()) {
            match pending_connect.take().unwrap().await {
                Ok(Ok(controller)) => {
                    let wire = controller.terminal_transport();
                    let rx = wire.subscribe();
                    let (tx, stop_rx) = tokio::sync::oneshot::channel();
                    request_stop = Some(tx);
                    alive = Some(crate::spawn_boxed(controller.keep_alive(stop_rx)));
                    active_transport = Some(Arc::clone(&wire));
                    incoming = Some(rx);
                    {
                        let mut s = lock(&state);
                        s.phase = Phase::CheckingEnv;
                        s.busy = true;
                        s.error = None;
                    }
                    request_repaint(&repaint);
                    let req = Packet::Pb(TerminalPb::CheckEnvReq {
                        request_id: next_request_id(),
                    });
                    if let Err(error) = wire.send_packet(&req).await {
                        teardown_connection(
                            &mut attempt,
                            &mut pending_connect,
                            &mut request_stop,
                            &mut alive,
                            &mut active_transport,
                            &mut incoming,
                        )
                        .await;
                        let mut s = lock(&state);
                        s.phase = Phase::Disconnected(format!("{error:#}"));
                        s.busy = false;
                        request_repaint(&repaint);
                    }
                }
                Ok(Err(error)) => {
                    let mut s = lock(&state);
                    s.busy = false;
                    if let Some(required) =
                        error.downcast_ref::<crate::session::controller::takeover::Required>()
                    {
                        s.takeover = Some(TakeoverRequest {
                            id: new_takeover_id(),
                            device: required.0.clone(),
                        });
                        s.phase =
                            Phase::Disconnected("目标设备正在被其他设备控制，需确认接管".into());
                    } else {
                        let raw = format!("{error:#}");
                        if raw.contains("remote soac events: 0") {
                            s.phase = Phase::Disconnected(format!(
                                "{raw}\n提示：若被控端运行的是 OpenUUYC，请确认被控端程序（以及已安装的系统服务）已更新到支持远程终端的版本，并在被控端「设置 → 访问权限」中开启「远程终端」。"
                            ));
                        } else {
                            s.phase = Phase::Disconnected(raw);
                        }
                    }
                    request_repaint(&repaint);
                }
                Err(error) => {
                    let mut s = lock(&state);
                    s.busy = false;
                    s.phase = Phase::Disconnected(error.to_string());
                    request_repaint(&repaint);
                }
            }
        }

        if alive.as_ref().is_some_and(|t| t.is_finished()) {
            let res = alive.take().unwrap().await;
            let msg = match res {
                Ok(Err(e)) => format!("{e:#}"),
                Err(e) => e.to_string(),
                _ => "远程终端连接已关闭".into(),
            };
            if let Some(wire) = active_transport.take() {
                wire.unsubscribe();
            }
            incoming = None;
            request_stop = None;
            tabs.clear();
            pending_opens.clear();
            pending_kills.clear();
            auto_opened_initial = false;
            reset_native_state(&state);
            sync_tabs_snapshot(&tabs, &state);
            {
                let mut s = lock(&state);
                s.phase = Phase::Disconnected(msg);
                s.busy = false;
                s.unlock_pending = false;
            }
            request_repaint(&repaint);
        }

        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = async {
                match power.as_mut() {
                    Some(p) => { let _ = p.changed().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            raw = async {
                match incoming.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match raw {
                    Some(bytes) => {
                        if let Ok(packet) = Packet::decode(&bytes) {
                            handle_incoming(
                                packet,
                                &active_transport,
                                &mut tabs,
                                &mut pending_opens,
                                &mut pending_kills,
                                &mut auto_opened_initial,
                                &state,
                                &repaint,
                                &viewport_grid,
                            ).await;
                        }
                    }
                    None => {
                        incoming = None;
                        if active_transport.is_some() || alive.is_some() {
                            teardown_connection(
                                &mut attempt,
                                &mut pending_connect,
                                &mut request_stop,
                                &mut alive,
                                &mut active_transport,
                                &mut incoming,
                            )
                            .await;
                            tabs.clear();
                            pending_opens.clear();
                            pending_kills.clear();
                            auto_opened_initial = false;
                            sync_tabs_snapshot(&tabs, &state);
                            let mut s = lock(&state);
                            s.phase = Phase::Disconnected("远程终端数据通道已断开".into());
                            s.busy = false;
                            s.unlock_pending = false;
                            request_repaint(&repaint);
                        }
                    }
                }
            }
            cmd = commands.recv() => {
                let Some((epoch, mut cmd)) = cmd else { break };
                if matches!(cmd, Command::Shutdown) {
                    if let Some(wire) = &active_transport {
                        for &sid in tabs.keys() {
                            let _ = wire.send_packet(&Packet::Frame(Frame::new(
                                FrameType::Detach,
                                sid,
                                Vec::new(),
                            ))).await;
                        }
                    }
                    break;
                }
                if !crate::platform::suspend::valid(epoch) {
                    if let Command::Unlock(ref mut pwd) = cmd {
                        zeroize_string(pwd);
                    }
                    continue;
                }
                handle_command(
                    cmd,
                    &active_transport,
                    &mut tabs,
                    &mut pending_opens,
                    &mut pending_kills,
                    &mut takeover,
                    &mut should_connect,
                    &state,
                    &repaint,
                ).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }

    teardown_connection(
        &mut attempt,
        &mut pending_connect,
        &mut request_stop,
        &mut alive,
        &mut active_transport,
        &mut incoming,
    )
    .await;
}

async fn teardown_connection(
    attempt: &mut CancellationToken,
    pending_connect: &mut Option<tokio::task::JoinHandle<Result<ControllerConnection>>>,
    request_stop: &mut Option<tokio::sync::oneshot::Sender<()>>,
    alive: &mut Option<tokio::task::JoinHandle<Result<()>>>,
    active_transport: &mut Option<Arc<crate::features::terminal::Transport>>,
    incoming: &mut Option<mpsc::UnboundedReceiver<Vec<u8>>>,
) {
    attempt.cancel();
    if let Some(wire) = active_transport.take() {
        wire.unsubscribe();
    }
    *incoming = None;
    if let Some(task) = pending_connect.take() {
        if let Ok(Ok(conn)) = task.await {
            let _ = conn.close().await;
        }
    }
    if let Some(tx) = request_stop.take() {
        let _ = tx.send(());
    }
    if let Some(task) = alive.take() {
        let _ = task.await;
    }
}

fn reset_native_state(state: &Arc<Mutex<Snapshot>>) {
    let mut s = lock(state);
    s.native_enhanced = false;
    s.elevation_allowed = false;
    s.elevation_available = false;
    s.elevation_reason = None;
    s.available_shells.clear();
    s.native_meta.clear();
}

fn sync_tabs_snapshot(tabs: &BTreeMap<u32, TabInfo>, state: &Arc<Mutex<Snapshot>>) {
    let mut s = lock(state);
    s.tabs = tabs.values().cloned().collect();
    if let Some(active) = s.active_tab {
        if !tabs.contains_key(&active) {
            s.active_tab = tabs.keys().next().copied();
        }
    } else {
        s.active_tab = tabs.keys().next().copied();
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming(
    packet: Packet,
    transport: &Option<Arc<crate::features::terminal::Transport>>,
    tabs: &mut BTreeMap<u32, TabInfo>,
    pending_opens: &mut std::collections::VecDeque<PendingOpen>,
    pending_kills: &mut std::collections::VecDeque<u32>,
    auto_opened_initial: &mut bool,
    state: &Arc<Mutex<Snapshot>>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    viewport_grid: &Arc<Mutex<Option<(u16, u16)>>>,
) {
    match packet {
        Packet::Native(NativeMessage::Hello {
            shells,
            elevation_allowed,
            elevation_available,
            elevation_reason,
            ..
        }) => {
            {
                let mut s = lock(state);
                s.native_enhanced = true;
                s.elevation_allowed = elevation_allowed;
                s.elevation_available = elevation_available;
                s.elevation_reason = elevation_reason;
                s.available_shells = shells;
            }
            request_repaint(repaint);
        }
        Packet::Native(NativeMessage::SessionsMeta { items }) => {
            {
                let mut s = lock(state);
                s.native_enhanced = true;
                s.native_meta.clear();
                for item in &items {
                    s.native_meta.insert(item.session_id, item.clone());
                }
            }
            for item in &items {
                if let Some(tab) = tabs.get_mut(&item.session_id) {
                    if let Some(label) = item.shell_label.as_ref().filter(|s| !s.is_empty()) {
                        tab.shell_label = Some(label.clone());
                    }
                    if item.title.is_some() {
                        tab.title = item.title.clone();
                    }
                    tab.elevated = item.elevated;
                    if let Some(code) = item.exit_code {
                        if tab.exited.is_none() {
                            tab.exited = Some(code);
                        }
                    }
                    let mut rt = lock(&tab.runtime);
                    if let Some(label) = item.shell_label.as_ref().filter(|s| !s.is_empty()) {
                        rt.shell_label = Some(label.clone());
                    }
                    if item.title.is_some() {
                        rt.title = item.title.clone();
                    }
                    rt.elevated = item.elevated;
                    if let Some(code) = item.exit_code {
                        if rt.exited.is_none() {
                            rt.exited = Some(code);
                        }
                    }
                }
            }
            sync_tabs_snapshot(tabs, state);
            request_repaint(repaint);
        }
        Packet::Pb(TerminalPb::CheckEnvResp { code, message, .. }) => {
            match code {
                0 => {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Ready;
                        s.busy = false;
                        s.error = None;
                    }
                    if let Some(wire) = transport {
                        let _ = wire
                            .send_packet(&Packet::Frame(Frame::new(
                                FrameType::ListSessionsReq,
                                0,
                                Vec::new(),
                            )))
                            .await;
                    }
                }
                2 => {
                    let mut s = lock(state);
                    s.phase = Phase::Locked { error: None };
                    s.busy = false;
                    s.unlock_pending = false;
                }
                3 => {
                    let mut s = lock(state);
                    s.phase =
                        Phase::Disconnected("被控端尚未登录系统桌面，无法启动远程终端".into());
                    s.busy = false;
                }
                5 => {
                    let msg = if message.trim().is_empty()
                        || message == "terminal_component_unavailable"
                    {
                        "被控端未开启远程终端或终端组件不可用".to_owned()
                    } else {
                        message
                    };
                    let mut s = lock(state);
                    s.phase = Phase::Disconnected(msg);
                    s.busy = false;
                }
                _ => {
                    let msg = if message.trim().is_empty() {
                        format!("远程终端环境检查失败（错误码 {code}）")
                    } else {
                        format!("远程终端环境检查失败：{message}")
                    };
                    let mut s = lock(state);
                    s.phase = Phase::Disconnected(msg);
                    s.busy = false;
                }
            }
            request_repaint(repaint);
        }
        Packet::Pb(TerminalPb::RenameSessionResp {
            session_id,
            code,
            message,
            ..
        }) => {
            if code == 0 {
                if let Some(wire) = transport {
                    let _ = wire
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                }
            } else {
                let mut s = lock(state);
                s.error = Some(friendly_rename_error(session_id, code, &message));
            }
            request_repaint(repaint);
        }
        Packet::Pb(TerminalPb::SessionChanged) => {
            if let Some(wire) = transport {
                let _ = wire
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::ListSessionsReq,
                        0,
                        Vec::new(),
                    )))
                    .await;
            }
        }
        Packet::Pb(_) => {}
        Packet::Frame(frame) => match frame.kind {
            FrameType::UnlockResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                if resp.code == 0 {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Ready;
                        s.unlock_pending = false;
                        s.error = None;
                    }
                    if let Some(wire) = transport {
                        let _ = wire
                            .send_packet(&Packet::Frame(Frame::new(
                                FrameType::ListSessionsReq,
                                0,
                                Vec::new(),
                            )))
                            .await;
                    }
                } else {
                    let msg = if resp.code == 1 {
                        "密码错误，请重新输入被控端登录密码".to_owned()
                    } else if resp.message.trim().is_empty() {
                        "锁屏验证失败".to_owned()
                    } else {
                        format!("锁屏验证不可用：{}", resp.message)
                    };
                    let mut s = lock(state);
                    s.phase = Phase::Locked { error: Some(msg) };
                    s.unlock_pending = false;
                }
                request_repaint(repaint);
            }
            FrameType::ListSessionsResp => {
                let list: Vec<SessionSummary> =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                // Prune any tabs whose remote session was removed/killed externally,
                // and synchronize names, shells, and exited status.
                tabs.retain(|sid, _| list.iter().any(|m| m.session_id == *sid));
                for summary in &list {
                    if let Some(tab) = tabs.get_mut(&summary.session_id) {
                        tab.name = summary.name.clone();
                        tab.shell = summary.shell.clone();
                        if !summary.is_running() && tab.exited.is_none() {
                            tab.exited = Some(0);
                            lock(&tab.runtime).exited = Some(0);
                        }
                        let mut rt = lock(&tab.runtime);
                        rt.name = summary.name.clone();
                        rt.shell = summary.shell.clone();
                    }
                }
                {
                    let mut s = lock(state);
                    s.sessions = list.clone();
                }
                sync_tabs_snapshot(tabs, state);
                // Auto-attach first running session or open a fresh shell on first connect.
                if !*auto_opened_initial && tabs.is_empty() && pending_opens.is_empty() {
                    *auto_opened_initial = true;
                    if let Some(wire) = transport {
                        let target_id = list
                            .iter()
                            .find(|s| s.is_running())
                            .map(|s| s.session_id)
                            .unwrap_or(0);
                        let (cols, rows) =
                            lock(viewport_grid).unwrap_or((DEFAULT_COLS, DEFAULT_ROWS));
                        let elevated = if target_id > 0 {
                            lock(state)
                                .native_meta
                                .get(&target_id)
                                .is_some_and(|m| m.elevated)
                        } else {
                            false
                        };
                        let req = PendingOpen {
                            shell: String::new(),
                            name: String::new(),
                            cols,
                            rows,
                            elevated,
                        };
                        let payload = OpenPayload {
                            cols: u32::from(req.cols),
                            rows: u32::from(req.rows),
                            option: OPTION_CLI_MUX.to_owned(),
                            shell: (!req.shell.is_empty()).then(|| req.shell.clone()),
                            name: (!req.name.is_empty()).then(|| req.name.clone()),
                            elevated: false,
                        };
                        pending_opens.push_back(req);
                        match Frame::json(FrameType::Open, target_id, &payload) {
                            Ok(frame) => {
                                if wire.send_packet(&Packet::Frame(frame)).await.is_err() {
                                    pending_opens.pop_back();
                                }
                            }
                            Err(_) => {
                                pending_opens.pop_back();
                            }
                        }
                    }
                }
                request_repaint(repaint);
            }
            FrameType::OpenResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                let req = pending_opens.pop_front();
                if resp.code == 0 {
                    let sid = frame.session_id;
                    let cols = req.as_ref().map_or(DEFAULT_COLS, |r| r.cols);
                    let rows = req.as_ref().map_or(DEFAULT_ROWS, |r| r.rows);
                    let (existing_meta, native_meta) = {
                        let s = lock(state);
                        (
                            s.sessions.iter().find(|m| m.session_id == sid).cloned(),
                            s.native_meta.get(&sid).cloned(),
                        )
                    };
                    let name = existing_meta
                        .as_ref()
                        .map(|m| m.name.clone())
                        .or_else(|| {
                            req.as_ref()
                                .filter(|r| !r.name.is_empty())
                                .map(|r| r.name.clone())
                        })
                        .unwrap_or_else(|| format!("终端 {sid}"));
                    let shell = existing_meta
                        .as_ref()
                        .map(|m| m.shell.clone())
                        .or_else(|| {
                            req.as_ref()
                                .filter(|r| !r.shell.is_empty())
                                .map(|r| r.shell.clone())
                        })
                        .unwrap_or_default();
                    let shell_label = native_meta
                        .as_ref()
                        .and_then(|m| m.shell_label.clone())
                        .filter(|s| !s.is_empty());
                    let elevated = native_meta
                        .as_ref()
                        .map(|m| m.elevated)
                        .unwrap_or_else(|| req.as_ref().is_some_and(|r| r.elevated));
                    let title = native_meta.and_then(|m| m.title);
                    let runtime = Arc::new(Mutex::new(TabRuntime {
                        name: name.clone(),
                        shell: shell.clone(),
                        shell_label: shell_label.clone(),
                        title: title.clone(),
                        elevated,
                        exited: None,
                        unread: false,
                        emulator: Emulator::new(cols, rows),
                    }));
                    tabs.insert(
                        sid,
                        TabInfo {
                            session_id: sid,
                            name,
                            shell,
                            shell_label,
                            title,
                            elevated,
                            exited: None,
                            unread: false,
                            runtime,
                        },
                    );
                    {
                        let mut s = lock(state);
                        s.active_tab = Some(sid);
                        s.error = None;
                    }
                    sync_tabs_snapshot(tabs, state);
                    if let Some(wire) = transport {
                        let _ = wire
                            .send_packet(&Packet::Frame(Frame::new(
                                FrameType::ListSessionsReq,
                                0,
                                Vec::new(),
                            )))
                            .await;
                    }
                } else if resp.code == 401 && resp.message == "device_locked" {
                    let mut s = lock(state);
                    s.phase = Phase::Locked { error: None };
                } else {
                    let mut s = lock(state);
                    s.error = Some(friendly_open_error(resp.code, &resp.message));
                }
                request_repaint(repaint);
            }
            FrameType::Stdout => {
                let sid = frame.session_id;
                let active = lock(state).active_tab;
                let tab_rt = tabs.get(&sid).map(|t| Arc::clone(&t.runtime));
                if let Some(rt) = tab_rt {
                    let (pty_writes, emu_title) = {
                        let mut guard = lock(&rt);
                        guard.emulator.feed(&frame.payload);
                        if active != Some(sid) {
                            guard.unread = true;
                        }
                        let emu_title = guard.emulator.title();
                        if emu_title.is_some() && guard.title != emu_title {
                            guard.title = emu_title.clone();
                        }
                        (guard.emulator.take_pty_writes(), emu_title)
                    };
                    let mut tab_dirty = false;
                    if let Some(tab) = tabs.get_mut(&sid) {
                        if active != Some(sid) && !tab.unread {
                            tab.unread = true;
                            tab_dirty = true;
                        }
                        if emu_title.is_some() && tab.title != emu_title {
                            tab.title = emu_title;
                            tab_dirty = true;
                        }
                    }
                    if tab_dirty {
                        sync_tabs_snapshot(tabs, state);
                    }
                    if let Some(wire) = transport {
                        for reply in pty_writes {
                            let _ = wire
                                .send_packet(&Packet::Frame(Frame::new(
                                    FrameType::Stdin,
                                    sid,
                                    reply,
                                )))
                                .await;
                        }
                    }
                    request_repaint(repaint);
                }
            }
            FrameType::Exit => {
                let sid = frame.session_id;
                let exit: ExitPayload =
                    serde_json::from_slice(&frame.payload).unwrap_or(ExitPayload { exit_code: 0 });
                if let Some(tab) = tabs.get_mut(&sid) {
                    tab.exited = Some(exit.exit_code);
                    let mut rt = lock(&tab.runtime);
                    rt.exited = Some(exit.exit_code);
                    let notice = format!(
                        "\r\n\x1b[90m[进程已退出，退出码 {}]\x1b[0m\r\n",
                        exit.exit_code
                    );
                    rt.emulator.feed(notice.as_bytes());
                }
                sync_tabs_snapshot(tabs, state);
                if let Some(wire) = transport {
                    let _ = wire
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                }
                request_repaint(repaint);
            }
            FrameType::KillSessionResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                let killed_id = if frame.session_id > 0 {
                    if let Some(pos) = pending_kills.iter().position(|&id| id == frame.session_id) {
                        pending_kills.remove(pos);
                    }
                    frame.session_id
                } else {
                    pending_kills.pop_front().unwrap_or(0)
                };
                if resp.code == 0 {
                    if killed_id > 0 {
                        tabs.remove(&killed_id);
                    }
                    sync_tabs_snapshot(tabs, state);
                    if let Some(wire) = transport {
                        let _ = wire
                            .send_packet(&Packet::Frame(Frame::new(
                                FrameType::ListSessionsReq,
                                0,
                                Vec::new(),
                            )))
                            .await;
                    }
                } else {
                    lock(state).error = Some(format!("结束终端会话失败：{}", resp.message));
                }
                request_repaint(repaint);
            }
            FrameType::Error => {
                let err: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                if err.message == "device_locked" {
                    let mut s = lock(state);
                    s.phase = Phase::Locked { error: None };
                    s.unlock_pending = false;
                } else {
                    lock(state).error = Some(if err.message.is_empty() {
                        format!("终端错误（错误码 {}）", err.code)
                    } else {
                        format!("终端错误：{}", err.message)
                    });
                }
                request_repaint(repaint);
            }
            _ => {}
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_command(
    cmd: Command,
    transport: &Option<Arc<crate::features::terminal::Transport>>,
    tabs: &mut BTreeMap<u32, TabInfo>,
    pending_opens: &mut std::collections::VecDeque<PendingOpen>,
    pending_kills: &mut std::collections::VecDeque<u32>,
    takeover: &mut Option<crate::session::controller::takeover::Approval>,
    should_connect: &mut bool,
    state: &Arc<Mutex<Snapshot>>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
) {
    match cmd {
        Command::ClearNotice => {
            let mut s = lock(state);
            s.notice = None;
            s.error = None;
            request_repaint(repaint);
        }
        Command::Retry => {
            if transport.is_none() {
                *should_connect = true;
            }
        }
        Command::Takeover(id, approval) => {
            let mut s = lock(state);
            if s.takeover.as_ref().is_some_and(|r| r.id == id) {
                s.takeover = None;
                *takeover = Some(approval);
                *should_connect = true;
            }
        }
        Command::SelectTab(sid) => {
            if let Some(tab) = tabs.get_mut(&sid) {
                tab.unread = false;
                lock(&tab.runtime).unread = false;
                lock(state).active_tab = Some(sid);
                sync_tabs_snapshot(tabs, state);
                request_repaint(repaint);
            }
        }
        Command::Unlock(mut password) => {
            if let Some(wire) = transport {
                lock(state).unlock_pending = true;
                request_repaint(repaint);
                let mut payload = UnlockPayload {
                    password: std::mem::take(&mut password),
                };
                let frame = Frame::json(FrameType::UnlockReq, 0, &payload);
                zeroize_string(&mut payload.password);
                if let Ok(mut frame) = frame {
                    let result = wire.send_packet(&Packet::Frame(frame.clone())).await;
                    zeroize_bytes(&mut frame.payload);
                    if let Err(error) = result {
                        let mut s = lock(state);
                        s.unlock_pending = false;
                        s.phase = Phase::Locked {
                            error: Some(format!("发送解锁请求失败：{error:#}")),
                        };
                    }
                }
                request_repaint(repaint);
            } else {
                zeroize_string(&mut password);
            }
        }
        Command::OpenNew {
            shell,
            name,
            cols,
            rows,
            elevated,
        } => {
            if let Some(wire) = transport {
                let payload = OpenPayload {
                    cols: u32::from(cols),
                    rows: u32::from(rows),
                    option: OPTION_CLI_MUX.to_owned(),
                    shell: (!shell.is_empty()).then(|| shell.clone()),
                    name: (!name.is_empty()).then(|| name.clone()),
                    elevated,
                };
                pending_opens.push_back(PendingOpen {
                    shell,
                    name,
                    cols,
                    rows,
                    elevated,
                });
                if let Ok(frame) = Frame::json(FrameType::Open, 0, &payload) {
                    if let Err(error) = wire.send_packet(&Packet::Frame(frame)).await {
                        pending_opens.pop_back();
                        lock(state).error = Some(format!("打开终端失败：{error:#}"));
                        request_repaint(repaint);
                    }
                } else {
                    pending_opens.pop_back();
                }
            }
        }
        Command::Attach {
            session_id,
            cols,
            rows,
        } => {
            if let Some(existing) = tabs.get_mut(&session_id) {
                if existing.exited.is_none() {
                    existing.unread = false;
                    lock(&existing.runtime).unread = false;
                    lock(state).active_tab = Some(session_id);
                    sync_tabs_snapshot(tabs, state);
                    request_repaint(repaint);
                    return;
                }
            }
            if let Some(wire) = transport {
                let payload = OpenPayload {
                    cols: u32::from(cols),
                    rows: u32::from(rows),
                    option: OPTION_CLI_MUX.to_owned(),
                    shell: None,
                    name: None,
                    elevated: false,
                };
                let elevated = lock(state)
                    .native_meta
                    .get(&session_id)
                    .is_some_and(|m| m.elevated);
                pending_opens.push_back(PendingOpen {
                    shell: String::new(),
                    name: String::new(),
                    cols,
                    rows,
                    elevated,
                });
                if let Ok(frame) = Frame::json(FrameType::Open, session_id, &payload) {
                    if let Err(error) = wire.send_packet(&Packet::Frame(frame)).await {
                        pending_opens.pop_back();
                        lock(state).error = Some(format!("附加终端失败：{error:#}"));
                        request_repaint(repaint);
                    }
                } else {
                    pending_opens.pop_back();
                }
            }
        }
        Command::RestartTab {
            session_id,
            cols,
            rows,
        } => {
            if let Some(wire) = transport {
                let (shell, elevated) = tabs
                    .get(&session_id)
                    .map(|t| (t.shell.clone(), t.elevated))
                    .unwrap_or_default();
                let payload = OpenPayload {
                    cols: u32::from(cols),
                    rows: u32::from(rows),
                    option: OPTION_CLI_MUX.to_owned(),
                    shell: (!shell.is_empty()).then(|| shell.clone()),
                    name: None,
                    elevated: false,
                };
                pending_opens.push_back(PendingOpen {
                    shell,
                    name: String::new(),
                    cols,
                    rows,
                    elevated,
                });
                if let Ok(frame) = Frame::json(FrameType::Open, session_id, &payload) {
                    if let Err(error) = wire.send_packet(&Packet::Frame(frame)).await {
                        pending_opens.pop_back();
                        lock(state).error = Some(format!("重新启动终端失败：{error:#}"));
                        request_repaint(repaint);
                    }
                } else {
                    pending_opens.pop_back();
                }
            }
        }
        Command::DetachTab(sid) => {
            tabs.remove(&sid);
            sync_tabs_snapshot(tabs, state);
            if let Some(wire) = transport {
                let _ = wire
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::Detach,
                        sid,
                        Vec::new(),
                    )))
                    .await;
            }
            request_repaint(repaint);
        }
        Command::KillSession(sid) => {
            if let Some(wire) = transport {
                if let Ok(frame) = Frame::json(
                    FrameType::KillSessionReq,
                    sid,
                    &KillSessionPayload { session_id: sid },
                ) {
                    pending_kills.push_back(sid);
                    if wire.send_packet(&Packet::Frame(frame)).await.is_err() {
                        pending_kills.pop_back();
                    }
                }
            }
        }
        Command::RenameSession { session_id, name } => {
            if let Some(wire) = transport {
                let packet = Packet::Pb(TerminalPb::RenameSessionReq {
                    request_id: next_request_id(),
                    session_id,
                    name,
                });
                if let Err(error) = wire.send_packet(&packet).await {
                    lock(state).error = Some(format!("重命名请求失败：{error:#}"));
                    request_repaint(repaint);
                }
            }
        }
        Command::Stdin { session_id, data } => {
            if let Some(wire) = transport {
                for chunk in data.chunks(STDIN_CHUNK_MAX) {
                    if let Err(error) = wire
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::Stdin,
                            session_id,
                            chunk.to_vec(),
                        )))
                        .await
                    {
                        lock(state).error = Some(format!("发送输入失败：{error:#}"));
                        request_repaint(repaint);
                        break;
                    }
                }
            }
        }
        Command::Resize {
            session_id,
            cols,
            rows,
        } => {
            if let Some(tab) = tabs.get(&session_id) {
                lock(&tab.runtime).emulator.resize(cols, rows);
            }
            if let Some(wire) = transport {
                if let Ok(frame) = Frame::json(
                    FrameType::Resize,
                    session_id,
                    &ResizePayload {
                        cols: u32::from(cols),
                        rows: u32::from(rows),
                    },
                ) {
                    let _ = wire.send_packet(&Packet::Frame(frame)).await;
                }
            }
        }
        Command::Signal { session_id, sig } => {
            if let Some(wire) = transport {
                if let Ok(frame) =
                    Frame::json(FrameType::Signal, session_id, &SignalPayload { sig })
                {
                    let _ = wire.send_packet(&Packet::Frame(frame)).await;
                }
            }
        }
        Command::RefreshSessions => {
            if let Some(wire) = transport {
                let _ = wire
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::ListSessionsReq,
                        0,
                        Vec::new(),
                    )))
                    .await;
            }
        }
        Command::Shutdown => {}
    }
}

fn friendly_open_error(code: i32, message: &str) -> String {
    match (code, message) {
        (409, _) => "会话名称已存在，请换一个名称".into(),
        (410, _) => "远端终端会话数已达上限".into(),
        (404, _) => "目标会话不存在或已结束".into(),
        (401, "device_not_logged_in") => "被控端未登录桌面，无法打开终端".into(),
        (401, "terminal_disabled") => "被控端未开启远程终端".into(),
        _ if !message.is_empty() => format!("打开终端失败（{code}）：{message}"),
        _ => format!("打开终端失败（错误码 {code}）"),
    }
}

fn friendly_rename_error(_session_id: u32, code: i32, message: &str) -> String {
    match (code, message) {
        (3, _) | (1, "session_name_conflict") => "会话名称冲突，请使用其他名称".into(),
        (1, _) => "会话名称格式无效".into(),
        (2, _) => "未找到要重命名的会话".into(),
        (4, _) => "已结束的会话不能重命名".into(),
        _ if !message.is_empty() => format!("重命名失败：{message}"),
        _ => format!("重命名失败（错误码 {code}）"),
    }
}
