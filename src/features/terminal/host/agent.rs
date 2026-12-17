//! User-session terminal backend bridge (`portable` direct + `SYSTEM` -> `user_backend` pipe).

use super::store::{CodeResult, OpenResult, Store, StoreEvent};
use crate::features::terminal::protocol::{NativeSessionMeta, SessionSummary, ShellOption};
use crate::platform::windows::host_service::{pipe::Pipe, process, user_backend, vault};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PipeReply {
    result: CommandResult,
    events: Vec<StoreEvent>,
}

/// Runs inside the ordinary user's `user_backend` process when invoked by `SYSTEM`.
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

    let store = Store::global();
    let (client_id, mut events_rx) = store.register_client();
    let _unregister = crate::lifecycle::OnDrop::new(move || {
        store.unregister_client(client_id);
    });

    while permitted() {
        let cmd: AgentCommand = pipe.receive_timeout(Duration::from_secs(10), permitted)?;
        let shutdown = matches!(cmd, AgentCommand::Shutdown);
        let result = execute_local(store, client_id, cmd);
        let mut events = Vec::new();
        let mut raw_bytes: usize = 0;
        const MAX_DRAIN_BYTES: usize = 256 * 1024;
        while let Ok(ev) = events_rx.try_recv() {
            if let StoreEvent::Stdout { ref data, .. } = ev {
                raw_bytes += data.len();
            }
            events.push(ev);
            if events.len() >= 64 || raw_bytes >= MAX_DRAIN_BYTES {
                break;
            }
        }
        pipe.send(&PipeReply { result, events }, permitted)?;
        if shutdown {
            break;
        }
    }
    Ok(())
}

fn execute_local(store: &Store, client_id: u64, cmd: AgentCommand) -> CommandResult {
    match cmd {
        AgentCommand::Open {
            session_id,
            cols,
            rows,
            shell,
            name,
            native_replay,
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
        AgentCommand::Poll | AgentCommand::Shutdown => CommandResult::None,
    }
}

struct PendingCall {
    cmd: AgentCommand,
    reply: oneshot::Sender<Result<CommandResult>>,
}

/// Async handle used by `host::Receiver` to execute terminal operations in the
/// interactive user context (directly in portable mode, via `user_backend` in service mode).
pub(crate) struct Backend {
    mode: BackendMode,
}

enum BackendMode {
    Local {
        client_id: u64,
    },
    Remote {
        tx: std::sync::mpsc::Sender<PendingCall>,
        stop: CancellationToken,
    },
}

impl Backend {
    pub(crate) fn start() -> Result<(Self, mpsc::UnboundedReceiver<StoreEvent>)> {
        // Fail closed: if SID lookup fails or process is resident SYSTEM owner,
        // never spawn interactive shells in-process.
        let is_system = crate::platform::windows::host_service::resident::is_owner()
            || vault::sid(std::process::id()).context("无法确认当前进程安全身份")? == "S-1-5-18";
        if !is_system {
            let (client_id, events_rx) = Store::global().register_client();
            return Ok((
                Self {
                    mode: BackendMode::Local { client_id },
                },
                events_rx,
            ));
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (call_tx, call_rx) = std::sync::mpsc::channel::<PendingCall>();
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        std::thread::Builder::new()
            .name("terminal-user-bridge".into())
            .spawn(move || {
                remote_bridge_loop(call_rx, events_tx, worker_stop);
            })
            .context("启动终端用户桥接线程失败")?;

        Ok((
            Self {
                mode: BackendMode::Remote { tx: call_tx, stop },
            },
            events_rx,
        ))
    }

    pub(crate) async fn call(&self, cmd: AgentCommand) -> Result<CommandResult> {
        match &self.mode {
            BackendMode::Local { client_id } => {
                let id = *client_id;
                tokio::task::spawn_blocking(move || execute_local(Store::global(), id, cmd))
                    .await
                    .context("本地终端执行任务中断")
            }
            BackendMode::Remote { tx, .. } => {
                let (reply_tx, reply_rx) = oneshot::channel();
                tx.send(PendingCall {
                    cmd,
                    reply: reply_tx,
                })
                .map_err(|_| anyhow::anyhow!("终端用户桥接已关闭"))?;
                reply_rx
                    .await
                    .context("终端用户桥接未返回响应")?
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        match &mut self.mode {
            BackendMode::Local { client_id } => {
                Store::global().unregister_client(*client_id);
            }
            BackendMode::Remote { tx, stop } => {
                // Non-blocking teardown so Drop never stalls Tokio async workers:
                // enqueue Shutdown first; bridge thread drains Shutdown and exits cleanly.
                let (reply_tx, _) = oneshot::channel();
                let _ = tx.send(PendingCall {
                    cmd: AgentCommand::Shutdown,
                    reply: reply_tx,
                });
                stop.cancel();
            }
        }
    }
}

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
        let agent = user_backend::Lease::connect(
            user_backend::Role::Terminal,
            &name,
            session,
            || !stop.is_cancelled(),
        )?;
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
            !stop.is_cancelled() && self.agent.alive() && process::active_session() == self.session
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

fn remote_bridge_loop(
    calls: std::sync::mpsc::Receiver<PendingCall>,
    events: mpsc::UnboundedSender<StoreEvent>,
    stop: CancellationToken,
) {
    let mut remote: Option<RemotePipe> = None;
    loop {
        let next = if stop.is_cancelled() {
            match calls.try_recv() {
                Ok(c) => Ok(c),
                Err(_) => break,
            }
        } else if remote.is_some() {
            calls.recv_timeout(Duration::from_millis(8))
        } else {
            calls.recv_timeout(Duration::from_millis(50))
        };
        let call = match next {
            Ok(call) => Some(call),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };

        if let Some(r) = &remote {
            if r.session != process::active_session() || !r.agent.alive() {
                remote = None;
            }
        }

        if let Some(call) = call {
            if matches!(call.cmd, AgentCommand::Shutdown) {
                if let Some(r) = remote.take() {
                    shutdown_remote(r);
                }
                let _ = call.reply.send(Ok(CommandResult::None));
                break;
            }
            if stop.is_cancelled() {
                let _ = call.reply.send(Err(anyhow::anyhow!("终端连接已取消")));
                break;
            }
            if remote.is_none() {
                match RemotePipe::connect(&stop) {
                    Ok(r) => remote = Some(r),
                    Err(error) => {
                        let _ = call.reply.send(Err(error));
                        continue;
                    }
                }
            }
            let r = remote.as_ref().unwrap();
            match r.exchange(&call.cmd, &stop) {
                Ok(reply) => {
                    for ev in reply.events {
                        let _ = events.send(ev);
                    }
                    let _ = call.reply.send(Ok(reply.result));
                }
                Err(error) => {
                    remote = None;
                    let _ = call.reply.send(Err(error));
                }
            }
        } else if let Some(r) = &remote {
            match r.exchange(&AgentCommand::Poll, &stop) {
                Ok(reply) => {
                    for ev in reply.events {
                        let _ = events.send(ev);
                    }
                }
                Err(_) => {
                    remote = None;
                }
            }
        }
    }

    if let Some(r) = remote.take() {
        shutdown_remote(r);
    }
}
