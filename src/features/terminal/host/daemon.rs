//! Detached per-user terminal daemon (`OpenUUYC.exe terminal-daemon`).
//!
//! Owns the ConPTY `Store` outside the GUI / `user_backend` process lifetime so
//! updating or restarting OpenUUYC never terminates active remote terminal tasks.
//! On Windows NTFS (and POSIX), the running executable can be atomically renamed
//! aside during an update while this daemon keeps running; the newly started
//! OpenUUYC reconnects to this daemon's user-scoped named pipe and seamlessly
//! reattaches every running session with full scrollback replay.

use super::agent::{AgentCommand, PipeReply, execute_local};
use super::store::{Store, StoreEvent};
use crate::platform::windows::host_service::{pipe::Pipe, process, vault};
use anyhow::{Context, Result, bail, ensure};
use std::os::windows::process::CommandExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const PIPE_PREFIX: &str = r"\\.\pipe\OpenUUYC.Terminal.Daemon.v1.";
const MAX_CLIENTS: u32 = 16;
const IDLE_GRACE: Duration = Duration::from_secs(30);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DRAIN_BYTES: usize = 256 * 1024;

// Win32 process creation flags for a fully detached background worker.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

fn current_user_pipe_identity() -> Result<(String, u32, String)> {
    let pid = std::process::id();
    let sid = vault::sid(pid).context("无法读取当前用户安全标识")?;
    ensure!(sid != "S-1-5-18", "终端守护进程不能以 SYSTEM 身份运行");
    let session = process::session(pid).context("无法读取当前 Windows 会话")?;
    let name = format!("{PIPE_PREFIX}{sid}.{session}");
    Ok((sid, session, name))
}

/// Entrypoint for `OpenUUYC.exe terminal-daemon`.
pub(crate) fn run() -> Result<()> {
    let (sid, session, pipe_name) = current_user_pipe_identity()?;
    tracing::info!(session, "starting detached remote terminal daemon");
    let result = serve_pipe(&pipe_name, &sid, session, Store::global());
    tracing::info!(
        session,
        ok = result.is_ok(),
        "detached remote terminal daemon exited"
    );
    result
}

fn serve_pipe(pipe_name: &str, owner_sid: &str, owner_session: u32, store: &Store) -> Result<()> {
    let first_listener = match Pipe::user_listener(pipe_name, owner_sid, MAX_CLIENTS, true) {
        Ok(pipe) => pipe,
        Err(error) => {
            // Another daemon instance already holds `FILE_FLAG_FIRST_PIPE_INSTANCE`
            // for this user and session; exit cleanly so callers use the winner.
            if error
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|e| {
                    e.code() == windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult()
                })
            {
                tracing::debug!("another terminal daemon already owns this user pipe; exiting");
                return Ok(());
            }
            return Err(error).context("创建终端守护进程命名管道失败");
        }
    };

    let active_clients = Arc::new(AtomicUsize::new(0));
    let idle_since = Arc::new(Mutex::new(None::<Instant>));

    let should_stop = || -> bool {
        if active_clients.load(Ordering::Acquire) > 0 || store.has_running_sessions() {
            *idle_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return false;
        }
        let mut since = idle_since.lock().unwrap_or_else(|e| e.into_inner());
        let start = *since.get_or_insert_with(Instant::now);
        start.elapsed() >= IDLE_GRACE
    };

    std::thread::scope(|scope| -> Result<()> {
        let mut listener = first_listener;
        let mut workers = Vec::new();

        while !should_stop() {
            workers.retain(|h: &std::thread::ScopedJoinHandle<'_, ()>| !h.is_finished());
            if workers.len() >= (MAX_CLIENTS as usize).saturating_sub(1) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            if listener.accept(|| !should_stop()).is_err() {
                continue;
            }

            let next = match Pipe::user_listener(pipe_name, owner_sid, MAX_CLIENTS, false) {
                Ok(pipe) => pipe,
                Err(error) => {
                    tracing::warn!(%error, "failed creating next terminal daemon pipe instance");
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            let client_pipe = std::mem::replace(&mut listener, next);

            // Verify peer belongs to the exact same Windows user and logon session.
            let peer_ok = (|| -> Result<()> {
                let peer_pid = client_pipe.peer_pid(true)?;
                let peer_session = client_pipe.peer_session(true)?;
                ensure!(peer_session == owner_session, "终端守护连接跨会话");
                let peer_sid = vault::sid(peer_pid)?;
                ensure!(peer_sid == owner_sid, "终端守护连接用户身份不匹配");
                Ok(())
            })();
            if let Err(error) = peer_ok {
                tracing::warn!(%error, "rejected unauthorized terminal daemon client");
                drop(client_pipe);
                continue;
            }

            active_clients.fetch_add(1, Ordering::AcqRel);
            *idle_since.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let clients_ref = Arc::clone(&active_clients);
            workers.push(scope.spawn(move || {
                let _dec = crate::lifecycle::OnDrop::new(move || {
                    clients_ref.fetch_sub(1, Ordering::AcqRel);
                });
                if let Err(error) = handle_client(client_pipe, store) {
                    tracing::debug!(%error, "terminal daemon client disconnected");
                }
            }));
        }
        Ok(())
    })
}

fn handle_client(pipe: Pipe, store: &Store) -> Result<()> {
    let (client_id, mut events_rx) = store.register_client();
    let _unregister = crate::lifecycle::OnDrop::new(move || {
        store.unregister_client(client_id);
    });
    let permitted = || pipe.queued_bytes().is_ok();

    while permitted() {
        let cmd: AgentCommand = pipe.receive_timeout(Duration::from_secs(10), permitted)?;
        let shutdown = matches!(cmd, AgentCommand::Shutdown);
        let result = execute_local(store, client_id, cmd);
        let mut events = Vec::new();
        let mut raw_bytes: usize = 0;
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

/// Client handle to the detached user-session `terminal-daemon`.
pub(super) struct DaemonClient {
    pipe: Pipe,
}

impl DaemonClient {
    fn connect_pipe(
        pipe_name: &str,
        expected_sid: &str,
        expected_session: u32,
    ) -> Result<Option<Self>> {
        let Some(pipe) = Pipe::client_retry_busy(pipe_name, Duration::from_millis(300))? else {
            return Ok(None);
        };
        let server_pid = pipe.peer_pid(false)?;
        let server_session = pipe.peer_session(false)?;
        ensure!(server_session == expected_session, "终端守护进程会话不符");
        let server_sid = vault::sid(server_pid)?;
        ensure!(server_sid == expected_sid, "终端守护进程用户身份不符");
        Ok(Some(Self { pipe }))
    }

    /// Connects to the detached daemon, spawning `OpenUUYC.exe terminal-daemon` if none is active.
    pub(super) fn connect_or_spawn(stop: &CancellationToken) -> Result<Self> {
        let (sid, session, pipe_name) = current_user_pipe_identity()?;
        if let Some(client) = Self::connect_pipe(&pipe_name, &sid, session)? {
            return Ok(client);
        }
        spawn_daemon()?;
        let deadline = Instant::now() + CLIENT_CONNECT_TIMEOUT;
        while !stop.is_cancelled() && Instant::now() < deadline {
            if let Some(client) = Self::connect_pipe(&pipe_name, &sid, session)? {
                return Ok(client);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        bail!("连接独立远程终端守护进程超时")
    }

    pub(super) fn exchange(
        &self,
        cmd: &AgentCommand,
        timeout: Duration,
        permitted: impl Fn() -> bool,
    ) -> Result<PipeReply> {
        self.pipe.send(cmd, &permitted)?;
        self.pipe.receive_timeout(timeout, &permitted)
    }

    pub(super) fn shutdown(self) {
        let _ = self.exchange(&AgentCommand::Shutdown, Duration::from_secs(1), || true);
    }
}

fn spawn_daemon() -> Result<()> {
    let exe = std::env::current_exe().context("无法定位当前程序路径以启动终端守护进程")?;
    let base_flags = CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    let try_spawn = |flags: u32| {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("terminal-daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        cmd.spawn()
    };
    match try_spawn(base_flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(5) => {
            // Parent is inside a Job Object without JOB_OBJECT_LIMIT_BREAKAWAY_OK.
            try_spawn(base_flags).context("启动独立终端守护进程失败")?;
            Ok(())
        }
        Err(error) => Err(error).context("启动独立终端守护进程失败"),
    }
}
