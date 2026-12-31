//! User-session terminal backend bridge (`portable` direct + `SYSTEM` -> `user_backend` pipe).

use super::store::{CodeResult, OpenResult, Store, StoreEvent};
use crate::features::terminal::protocol::{NativeSessionMeta, SessionSummary, ShellOption};
#[cfg(windows)]
use crate::platform::windows::host_service::{pipe::Pipe, process, user_backend, vault};
#[cfg(windows)]
use anyhow::ensure;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
pub(crate) const PREFIX: &str = r"\\.\pipe\OpenUUYC.Terminal.";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum AgentCommand {
    Open {
        session_id: u32,
        cols: u16,
        rows: u16,
        shell: String,
        name: String,
        #[serde(default)]
        native_replay: bool,
        #[serde(default)]
        elevated: bool,
    },
    Stdin {
        session_id: u32,
        #[serde(with = "super::store::b64_bytes")]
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
    Detach {
        session_id: u32,
    },
    CloseSession {
        session_id: u32,
    },
    ListSessions,
    ListNativeMeta,
    DiscoverShells,
    KillSession {
        session_id: u32,
    },
    RenameSession {
        request_id: i64,
        session_id: u32,
        name: String,
    },
    Poll,
    SetAdminAllowed(bool),
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum CommandResult {
    None,
    Opened(OpenResult),
    Sessions(Vec<SessionSummary>),
    NativeMeta(Vec<NativeSessionMeta>),
    Shells(Vec<ShellOption>),
    Killed {
        session_id: u32,
        result: CodeResult,
    },
    Renamed {
        request_id: i64,
        session_id: u32,
        result: CodeResult,
    },
    FrameError {
        session_id: u32,
        code: i32,
        message: String,
    },
}

#[cfg(windows)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PipeReply {
    pub(super) result: CommandResult,
    pub(super) events: Vec<StoreEvent>,
}

/// Runs inside the ordinary user's `user_backend` process when invoked by `SYSTEM`.
/// Forwards all terminal operations to the detached per-user `terminal-daemon` so
/// updating or restarting OpenUUYC never interrupts active terminal tasks.
#[cfg(windows)]
pub(crate) fn run(name: &str, parent: u32) -> Result<()> {
    ensure!(
        name.starts_with(PREFIX) && name.len() < 150,
        "终端代理管道无效"
    );
    ensure!(
        vault::sid(std::process::id())? != "S-1-5-18",
        "终端执行不能使用SYSTEM身份"
    );
    let pipe = Pipe::client(name)?.context("终端代理连接已结束")?;
    let session = process::session(std::process::id())?;
    ensure!(
        pipe.peer_pid(false)? == parent && pipe.peer_session(false)? == session,
        "终端代理父进程不符"
    );
    let permitted = || {
        user_backend::permitted()
            && process::active_session() == session
            && pipe.queued_bytes().is_ok()
    };

    let cancel = CancellationToken::new();
    let mut daemon: Option<super::daemon::DaemonClient> = None;

    let result = (|| -> Result<()> {
        while permitted() {
            let cmd: AgentCommand = pipe.receive_timeout(Duration::from_secs(10), permitted)?;
            let shutdown = matches!(cmd, AgentCommand::Shutdown);
            if shutdown {
                if let Some(d) = daemon.take() {
                    d.shutdown();
                }
                let _ = pipe.send(
                    &PipeReply {
                        result: CommandResult::None,
                        events: Vec::new(),
                    },
                    || true,
                );
                break;
            }
            if daemon.is_none() {
                daemon = Some(super::daemon::DaemonClient::connect_or_spawn(&cancel)?);
            }
            let reply =
                match daemon
                    .as_ref()
                    .unwrap()
                    .exchange(&cmd, Duration::from_secs(10), permitted)
                {
                    Ok(reply) => reply,
                    Err(error) => {
                        daemon = None;
                        return Err(error);
                    }
                };
            pipe.send(&reply, permitted)?;
        }
        Ok(())
    })();

    if let Some(d) = daemon.take() {
        d.shutdown();
    }
    result
}

pub(super) fn execute_local(store: &Store, client_id: u64, cmd: AgentCommand) -> CommandResult {
    match cmd {
        AgentCommand::Open {
            session_id,
            cols,
            rows,
            shell,
            name,
            native_replay,
            elevated: _,
        } => CommandResult::Opened(store.open(
            client_id,
            session_id,
            cols,
            rows,
            &shell,
            &name,
            native_replay,
        )),
        AgentCommand::Stdin { session_id, data } => match store.stdin(session_id, &data) {
            Ok(()) => CommandResult::None,
            Err((code, message)) => CommandResult::FrameError {
                session_id,
                code,
                message,
            },
        },
        AgentCommand::Resize {
            session_id,
            cols,
            rows,
        } => match store.resize(session_id, cols, rows) {
            Ok(()) => CommandResult::None,
            Err((code, message)) => CommandResult::FrameError {
                session_id,
                code,
                message,
            },
        },
        AgentCommand::Signal { session_id, sig } => match store.signal(session_id, &sig) {
            Ok(()) => CommandResult::None,
            Err((code, message)) => CommandResult::FrameError {
                session_id,
                code,
                message,
            },
        },
        AgentCommand::Detach { session_id } => {
            store.detach(client_id, session_id);
            CommandResult::None
        }
        AgentCommand::CloseSession { session_id } => match store.close_session(session_id) {
            Ok(()) => CommandResult::None,
            Err((code, message)) => CommandResult::FrameError {
                session_id,
                code,
                message,
            },
        },
        AgentCommand::ListSessions => CommandResult::Sessions(store.list_sessions()),
        AgentCommand::ListNativeMeta => CommandResult::NativeMeta(store.list_native_meta()),
        AgentCommand::DiscoverShells => CommandResult::Shells(store.available_shells()),
        AgentCommand::KillSession { session_id } => CommandResult::Killed {
            session_id,
            result: store.kill_session(session_id),
        },
        AgentCommand::RenameSession {
            request_id,
            session_id,
            name,
        } => CommandResult::Renamed {
            request_id,
            session_id,
            result: store.rename_session(session_id, &name),
        },
        AgentCommand::Poll | AgentCommand::SetAdminAllowed(_) | AgentCommand::Shutdown => {
            CommandResult::None
        }
    }
}

struct PendingCall {
    cmd: AgentCommand,
    reply: oneshot::Sender<Result<CommandResult>>,
}

/// Async handle used by `host::Receiver` to execute terminal operations in the
/// interactive user context (via `terminal-daemon` directly in portable mode, or
/// via `user_backend` -> `terminal-daemon` in installed SYSTEM service mode).
pub(crate) struct Backend {
    tx: std::sync::mpsc::Sender<PendingCall>,
    stop: CancellationToken,
}

/// Evaluates whether this host currently allows and supports elevated admin terminals.
#[cfg(windows)]
pub(crate) fn elevation_status(admin_allowed: bool) -> (bool, bool, Option<String>) {
    let is_system = crate::platform::windows::host_service::resident::is_owner()
        || vault::sid(std::process::id()).ok().as_deref() == Some("S-1-5-18");
    let (available, env_reason) = if is_system {
        let session = process::active_session();
        match process::can_elevate_session_user(session) {
            Ok(true) => (true, None),
            Ok(false) => (
                false,
                Some("当前登录的 Windows 账户没有管理员权限".to_owned()),
            ),
            Err(_) => (
                false,
                Some("无法检测当前 Windows 账户管理员权限".to_owned()),
            ),
        }
    } else if process::is_current_elevated().unwrap_or(false) {
        (true, None)
    } else {
        (
            false,
            Some("需安装系统服务或以管理员身份运行 OpenUUYC".to_owned()),
        )
    };
    let reason = if !available {
        env_reason
    } else if !admin_allowed {
        Some("被控端未开启「允许管理员权限终端」".to_owned())
    } else {
        None
    };
    (admin_allowed, available, reason)
}

#[cfg(not(windows))]
pub(crate) fn elevation_status(_admin_allowed: bool) -> (bool, bool, Option<String>) {
    (
        false,
        false,
        Some("Linux 暂不支持管理员权限终端提权（请在终端内使用 sudo）".to_owned()),
    )
}

impl Backend {
    #[cfg(windows)]
    pub(crate) fn start(
        admin_allowed: bool,
    ) -> Result<(Self, mpsc::UnboundedReceiver<StoreEvent>)> {
        // Fail closed: if SID lookup fails or process is resident SYSTEM owner,
        // never spawn interactive shells in-process.
        let is_system = crate::platform::windows::host_service::resident::is_owner()
            || vault::sid(std::process::id()).context("无法确认当前进程安全身份")? == "S-1-5-18";

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (call_tx, call_rx) = std::sync::mpsc::channel::<PendingCall>();
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let thread_name = if is_system {
            "terminal-user-bridge"
        } else {
            "terminal-daemon-bridge"
        };
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                bridge_loop(is_system, admin_allowed, call_rx, events_tx, worker_stop);
            })
            .context("启动终端桥接线程失败")?;

        Ok((Self { tx: call_tx, stop }, events_rx))
    }

    #[cfg(not(windows))]
    pub(crate) fn start(
        _admin_allowed: bool,
    ) -> Result<(Self, mpsc::UnboundedReceiver<StoreEvent>)> {
        if let Some(reason) = crate::platform::posix::terminal::unavailable() {
            anyhow::bail!("{reason}");
        }
        if crate::platform::host_service::resident::is_owner() {
            anyhow::bail!("登录界面被控服务不提供终端");
        }
        let store = Store::global_for(false);
        let (client_id, events_rx) = store.register_client();
        let (call_tx, call_rx) = std::sync::mpsc::channel::<PendingCall>();
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        std::thread::Builder::new()
            .name("terminal-local-bridge".into())
            .spawn(move || {
                while !worker_stop.is_cancelled() {
                    let Ok(call) = call_rx.recv() else {
                        break;
                    };
                    let shutdown = matches!(call.cmd, AgentCommand::Shutdown);
                    let res = if shutdown {
                        CommandResult::None
                    } else if let AgentCommand::Open {
                        session_id,
                        elevated: true,
                        ..
                    } = call.cmd
                    {
                        CommandResult::Opened(OpenResult {
                            session_id,
                            code: 403,
                            message: "Linux 暂不支持管理员权限终端提权（请在终端内使用 sudo）"
                                .to_owned(),
                            replay: Vec::new(),
                        })
                    } else {
                        execute_local(store, client_id, call.cmd)
                    };
                    let _ = call.reply.send(Ok(res));
                    if shutdown {
                        break;
                    }
                }
                store.unregister_client(client_id);
            })
            .context("启动终端桥接线程失败")?;

        Ok((Self { tx: call_tx, stop }, events_rx))
    }

    pub(crate) async fn call(&self, cmd: AgentCommand) -> Result<CommandResult> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PendingCall {
                cmd,
                reply: reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("终端桥接已关闭"))?;
        reply_rx.await.context("终端桥接未返回响应")?
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // Non-blocking teardown so Drop never stalls Tokio async workers:
        // enqueue Shutdown first; bridge thread drains Shutdown and exits cleanly.
        let (reply_tx, _) = oneshot::channel();
        let _ = self.tx.send(PendingCall {
            cmd: AgentCommand::Shutdown,
            reply: reply_tx,
        });
        self.stop.cancel();
    }
}

#[cfg(windows)]
mod windows_bridge {
    use super::*;

    struct RemotePipe {
        pipe: Pipe,
        agent: user_backend::Lease,
        session: u32,
    }

    impl RemotePipe {
        fn connect(stop: &CancellationToken) -> Result<Self> {
            let session = process::active_session();
            let name = format!("{PREFIX}{}", uuid::Uuid::new_v4());
            let pipe = Pipe::server(&name, true)?;
            let agent =
                user_backend::Lease::connect(user_backend::Role::Terminal, &name, session, || {
                    !stop.is_cancelled()
                })?;
            let until = Instant::now() + Duration::from_secs(10);
            pipe.accept(|| !stop.is_cancelled() && agent.alive() && Instant::now() < until)?;
            ensure!(
                pipe.peer_pid(true)? == agent.pid && pipe.peer_session(true)? == session,
                "终端用户进程身份不符"
            );
            Ok(Self {
                pipe,
                agent,
                session,
            })
        }

        fn exchange(&self, cmd: &AgentCommand, stop: &CancellationToken) -> Result<PipeReply> {
            self.exchange_timeout(cmd, Duration::from_secs(10), stop)
        }

        fn exchange_timeout(
            &self,
            cmd: &AgentCommand,
            timeout: Duration,
            stop: &CancellationToken,
        ) -> Result<PipeReply> {
            let allowed = || {
                !stop.is_cancelled()
                    && self.agent.alive()
                    && process::active_session() == self.session
            };
            self.pipe.send(cmd, allowed)?;
            self.pipe.receive_timeout(timeout, allowed)
        }
    }

    fn shutdown_remote(remote: RemotePipe) {
        let deadline = CancellationToken::new();
        let _ = remote.exchange_timeout(&AgentCommand::Shutdown, Duration::from_secs(1), &deadline);
        drop(remote.pipe);
        let _ = remote.agent.finish();
    }

    enum NormalBridge {
        System(Option<RemotePipe>),
        Portable(Option<super::super::daemon::DaemonClient>),
    }

    impl NormalBridge {
        fn new(is_system: bool) -> Self {
            if is_system {
                Self::System(None)
            } else {
                Self::Portable(None)
            }
        }

        fn is_connected(&self) -> bool {
            match self {
                Self::System(r) => r.is_some(),
                Self::Portable(d) => d.is_some(),
            }
        }

        fn check_alive(&mut self) {
            if let Self::System(slot) = self {
                if let Some(r) = slot.as_ref()
                    && (r.session != process::active_session() || !r.agent.alive())
                {
                    *slot = None;
                }
            }
        }

        fn exchange(&mut self, cmd: &AgentCommand, stop: &CancellationToken) -> Result<PipeReply> {
            match self {
                Self::System(slot) => {
                    if slot.is_none() {
                        *slot = Some(RemotePipe::connect(stop)?);
                    }
                    match slot.as_ref().unwrap().exchange(cmd, stop) {
                        Ok(reply) => Ok(reply),
                        Err(error) => {
                            *slot = None;
                            Err(error)
                        }
                    }
                }
                Self::Portable(slot) => {
                    if slot.is_none() {
                        *slot = Some(super::super::daemon::DaemonClient::connect_or_spawn(stop)?);
                    }
                    match slot
                        .as_ref()
                        .unwrap()
                        .exchange(cmd, Duration::from_secs(10), || !stop.is_cancelled())
                    {
                        Ok(reply) => Ok(reply),
                        Err(error) => {
                            *slot = None;
                            Err(error)
                        }
                    }
                }
            }
        }

        fn poll(&mut self, stop: &CancellationToken) -> Option<Vec<StoreEvent>> {
            if !self.is_connected() {
                return None;
            }
            match self.exchange(&AgentCommand::Poll, stop) {
                Ok(reply) => Some(reply.events),
                Err(_) => None,
            }
        }

        fn shutdown(&mut self) {
            match self {
                Self::System(slot) => {
                    if let Some(r) = slot.take() {
                        shutdown_remote(r);
                    }
                }
                Self::Portable(slot) => {
                    if let Some(d) = slot.take() {
                        d.shutdown();
                    }
                }
            }
        }
    }

    struct ElevatedBridge {
        is_system: bool,
        conn: Option<(u32, super::super::daemon::DaemonClient)>,
    }

    impl ElevatedBridge {
        fn new(is_system: bool) -> Self {
            Self {
                is_system,
                conn: None,
            }
        }

        fn is_connected(&self) -> bool {
            self.conn.is_some()
        }

        fn check_alive(&mut self) {
            if self.is_system
                && let Some((session, _)) = self.conn.as_ref()
                && *session != process::active_session()
            {
                self.disconnect();
            }
        }

        fn disconnect(&mut self) {
            if let Some((_, client)) = self.conn.take() {
                client.shutdown();
            }
        }

        fn exchange_if_running(
            &mut self,
            cmd: &AgentCommand,
            stop: &CancellationToken,
        ) -> Option<PipeReply> {
            if self.conn.is_none() {
                if self.is_system {
                    let session = process::active_session();
                    if let Ok(Some(client)) =
                        super::super::daemon::DaemonClient::try_connect_elevated_from_system(
                            session,
                        )
                    {
                        self.conn = Some((session, client));
                    }
                } else if let Ok(Some(client)) =
                    super::super::daemon::DaemonClient::try_connect_elevated_local()
                {
                    self.conn = Some((0, client));
                }
            }
            let (session, client) = self.conn.as_ref()?;
            let expected_session = *session;
            let is_system = self.is_system;
            match client.exchange(cmd, Duration::from_secs(10), || {
                !stop.is_cancelled()
                    && (!is_system || process::active_session() == expected_session)
            }) {
                Ok(reply) => Some(reply),
                Err(_) => {
                    self.conn = None;
                    None
                }
            }
        }

        fn exchange(&mut self, cmd: &AgentCommand, stop: &CancellationToken) -> Result<PipeReply> {
            if self.conn.is_none() {
                if self.is_system {
                    let session = process::active_session();
                    let client =
                        super::super::daemon::DaemonClient::connect_or_spawn_elevated_from_system(
                            session, stop,
                        )?;
                    self.conn = Some((session, client));
                } else {
                    let client =
                        super::super::daemon::DaemonClient::connect_or_spawn_elevated_local(stop)?;
                    self.conn = Some((0, client));
                }
            }
            let (session, client) = self.conn.as_ref().unwrap();
            let expected_session = *session;
            let is_system = self.is_system;
            match client.exchange(cmd, Duration::from_secs(10), || {
                !stop.is_cancelled()
                    && (!is_system || process::active_session() == expected_session)
            }) {
                Ok(reply) => Ok(reply),
                Err(error) => {
                    self.conn = None;
                    Err(error)
                }
            }
        }

        fn poll(&mut self, stop: &CancellationToken) -> Option<Vec<StoreEvent>> {
            if !self.is_connected() {
                return None;
            }
            let (session, client) = self.conn.as_ref()?;
            let expected_session = *session;
            let is_system = self.is_system;
            match client.exchange(&AgentCommand::Poll, Duration::from_secs(10), || {
                !stop.is_cancelled()
                    && (!is_system || process::active_session() == expected_session)
            }) {
                Ok(reply) => Some(reply.events),
                Err(_) => {
                    self.conn = None;
                    None
                }
            }
        }
    }

    fn admin_denied_result(cmd: &AgentCommand) -> CommandResult {
        match cmd {
            AgentCommand::Open { session_id, .. } => CommandResult::Opened(OpenResult {
                session_id: *session_id,
                code: 403,
                message: "被控端未开启「允许管理员权限终端」".to_owned(),
                replay: Vec::new(),
            }),
            AgentCommand::KillSession { session_id } => CommandResult::Killed {
                session_id: *session_id,
                result: CodeResult {
                    code: 403,
                    message: "被控端未开启「允许管理员权限终端」".to_owned(),
                },
            },
            AgentCommand::RenameSession {
                request_id,
                session_id,
                ..
            } => CommandResult::Renamed {
                request_id: *request_id,
                session_id: *session_id,
                result: CodeResult {
                    code: 5,
                    message: "被控端未开启「允许管理员权限终端」".to_owned(),
                },
            },
            AgentCommand::Stdin { session_id, .. }
            | AgentCommand::Resize { session_id, .. }
            | AgentCommand::Signal { session_id, .. }
            | AgentCommand::CloseSession { session_id } => CommandResult::FrameError {
                session_id: *session_id,
                code: 1004,
                message: "admin_terminal_disabled".to_owned(),
            },
            _ => CommandResult::None,
        }
    }

    fn target_session_id(cmd: &AgentCommand) -> Option<u32> {
        match cmd {
            AgentCommand::Open { session_id, .. } if *session_id > 0 => Some(*session_id),
            AgentCommand::Stdin { session_id, .. }
            | AgentCommand::Resize { session_id, .. }
            | AgentCommand::Signal { session_id, .. }
            | AgentCommand::CloseSession { session_id }
            | AgentCommand::KillSession { session_id }
            | AgentCommand::RenameSession { session_id, .. } => Some(*session_id),
            AgentCommand::Detach { session_id } if *session_id > 0 => Some(*session_id),
            _ => None,
        }
    }

    fn is_elevated_session(
        session_id: u32,
        elevated_ids: &HashSet<u32>,
        normal_ids: &HashSet<u32>,
    ) -> bool {
        if elevated_ids.contains(&session_id) {
            return true;
        }
        if normal_ids.contains(&session_id) {
            return false;
        }
        session_id % 2 == 0
    }

    pub(super) fn bridge_loop(
        is_system: bool,
        mut admin_allowed: bool,
        calls: std::sync::mpsc::Receiver<PendingCall>,
        events: mpsc::UnboundedSender<StoreEvent>,
        stop: CancellationToken,
    ) {
        let mut normal = NormalBridge::new(is_system);
        let mut elevated = ElevatedBridge::new(is_system);
        let mut normal_ids: HashSet<u32> = HashSet::new();
        let mut elevated_ids: HashSet<u32> = HashSet::new();

        loop {
            let active_conn = normal.is_connected() || elevated.is_connected();
            let next = if stop.is_cancelled() {
                match calls.try_recv() {
                    Ok(c) => Ok(c),
                    Err(_) => break,
                }
            } else if active_conn {
                calls.recv_timeout(Duration::from_millis(8))
            } else {
                calls.recv_timeout(Duration::from_millis(50))
            };
            let call = match next {
                Ok(call) => Some(call),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };

            normal.check_alive();
            elevated.check_alive();

            if let Some(call) = call {
                match &call.cmd {
                    AgentCommand::Shutdown => {
                        elevated.disconnect();
                        normal.shutdown();
                        let _ = call.reply.send(Ok(CommandResult::None));
                        break;
                    }
                    AgentCommand::SetAdminAllowed(allowed) => {
                        admin_allowed = *allowed;
                        if !admin_allowed {
                            elevated.disconnect();
                        }
                        let _ = call.reply.send(Ok(CommandResult::None));
                        continue;
                    }
                    _ => {}
                }
                if stop.is_cancelled() {
                    let _ = call.reply.send(Err(anyhow::anyhow!("终端连接已取消")));
                    break;
                }

                let outcome: Result<CommandResult> = match &call.cmd {
                    AgentCommand::ListSessions => {
                        let mut list = match normal.exchange(&AgentCommand::ListSessions, &stop) {
                            Ok(reply) => {
                                for ev in reply.events {
                                    let _ = events.send(ev);
                                }
                                match reply.result {
                                    CommandResult::Sessions(s) => s,
                                    _ => Vec::new(),
                                }
                            }
                            Err(error) => {
                                let _ = call.reply.send(Err(error));
                                continue;
                            }
                        };
                        normal_ids.clear();
                        for item in &list {
                            normal_ids.insert(item.session_id);
                        }
                        elevated_ids.clear();
                        if admin_allowed
                            && let Some(reply) =
                                elevated.exchange_if_running(&AgentCommand::ListSessions, &stop)
                        {
                            for ev in reply.events {
                                let _ = events.send(ev);
                            }
                            if let CommandResult::Sessions(elev_list) = reply.result {
                                for item in elev_list {
                                    elevated_ids.insert(item.session_id);
                                    list.push(item);
                                }
                            }
                        }
                        list.sort_by_key(|s| s.session_id);
                        Ok(CommandResult::Sessions(list))
                    }
                    AgentCommand::ListNativeMeta => {
                        let mut items = match normal.exchange(&AgentCommand::ListNativeMeta, &stop)
                        {
                            Ok(reply) => {
                                for ev in reply.events {
                                    let _ = events.send(ev);
                                }
                                match reply.result {
                                    CommandResult::NativeMeta(m) => m,
                                    _ => Vec::new(),
                                }
                            }
                            Err(error) => {
                                let _ = call.reply.send(Err(error));
                                continue;
                            }
                        };
                        if admin_allowed
                            && let Some(reply) =
                                elevated.exchange_if_running(&AgentCommand::ListNativeMeta, &stop)
                        {
                            for ev in reply.events {
                                let _ = events.send(ev);
                            }
                            if let CommandResult::NativeMeta(elev_meta) = reply.result {
                                items.extend(elev_meta);
                            }
                        }
                        items.sort_by_key(|m| m.session_id);
                        Ok(CommandResult::NativeMeta(items))
                    }
                    AgentCommand::Detach { session_id: 0 } => {
                        if normal.is_connected()
                            && let Ok(reply) = normal.exchange(&call.cmd, &stop)
                        {
                            for ev in reply.events {
                                let _ = events.send(ev);
                            }
                        }
                        if elevated.is_connected()
                            && let Ok(reply) = elevated.exchange(&call.cmd, &stop)
                        {
                            for ev in reply.events {
                                let _ = events.send(ev);
                            }
                        }
                        Ok(CommandResult::None)
                    }
                    AgentCommand::Open {
                        session_id: 0,
                        elevated: true,
                        ..
                    } => {
                        if !admin_allowed {
                            Ok(admin_denied_result(&call.cmd))
                        } else {
                            match elevated.exchange(&call.cmd, &stop) {
                                Ok(reply) => {
                                    for ev in reply.events {
                                        let _ = events.send(ev);
                                    }
                                    if let CommandResult::Opened(ref opened) = reply.result
                                        && opened.code == 0
                                        && opened.session_id > 0
                                    {
                                        elevated_ids.insert(opened.session_id);
                                    }
                                    Ok(reply.result)
                                }
                                Err(error) => Err(error),
                            }
                        }
                    }
                    AgentCommand::Open {
                        session_id: 0,
                        elevated: false,
                        ..
                    } => match normal.exchange(&call.cmd, &stop) {
                        Ok(reply) => {
                            for ev in reply.events {
                                let _ = events.send(ev);
                            }
                            if let CommandResult::Opened(ref opened) = reply.result
                                && opened.code == 0
                                && opened.session_id > 0
                            {
                                normal_ids.insert(opened.session_id);
                            }
                            Ok(reply.result)
                        }
                        Err(error) => Err(error),
                    },
                    cmd => {
                        let route_elevated = target_session_id(cmd).is_some_and(|sid| {
                            is_elevated_session(sid, &elevated_ids, &normal_ids)
                        });
                        if route_elevated {
                            if matches!(cmd, AgentCommand::Detach { .. }) {
                                if elevated.is_connected()
                                    && let Ok(reply) = elevated.exchange(cmd, &stop)
                                {
                                    for ev in reply.events {
                                        let _ = events.send(ev);
                                    }
                                }
                                Ok(CommandResult::None)
                            } else if !admin_allowed {
                                Ok(admin_denied_result(cmd))
                            } else {
                                match elevated.exchange(cmd, &stop) {
                                    Ok(reply) => {
                                        for ev in reply.events {
                                            let _ = events.send(ev);
                                        }
                                        Ok(reply.result)
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                        } else {
                            match normal.exchange(cmd, &stop) {
                                Ok(reply) => {
                                    for ev in reply.events {
                                        let _ = events.send(ev);
                                    }
                                    Ok(reply.result)
                                }
                                Err(error) => Err(error),
                            }
                        }
                    }
                };
                let _ = call.reply.send(outcome);
            } else {
                if let Some(evs) = normal.poll(&stop) {
                    for ev in evs {
                        let _ = events.send(ev);
                    }
                }
                if admin_allowed && let Some(evs) = elevated.poll(&stop) {
                    for ev in evs {
                        let _ = events.send(ev);
                    }
                }
            }
        }

        elevated.disconnect();
        normal.shutdown();
    }
}
#[cfg(windows)]
use windows_bridge::bridge_loop;
