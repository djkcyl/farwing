//! Ordinary-user execution bridge for `OUMCP01` when OpenUUYC runs under the
//! privileged SYSTEM resident service (`OpenUUYCHost.exe resident`).
//!
//! Ensures that GDI snapshots, UI Automation, direct clipboard, process execution,
//! and file RPCs always execute inside the active logged-in user's interactive
//! desktop session with the user's own Windows token — never as `SYSTEM`.

use super::host_uia::UiaCache;
use super::protocol::{McpPeerRequest, McpPeerResponse};
use crate::features::host::assist::WindowProtection;
use crate::platform::windows::host_service::{pipe::Pipe, process, user_backend, vault};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(crate) const PREFIX: &str = r"\\.\pipe\OpenUUYC.McpPeerExt.";

#[derive(Serialize, Deserialize)]
struct AgentRequest {
    close: bool,
    request: Option<McpPeerRequest>,
    window_protection: Option<WindowProtection>,
    input_window_protection: Option<WindowProtection>,
}

#[derive(Serialize, Deserialize)]
struct AgentReply {
    response: McpPeerResponse,
}

/// Persistent SYSTEM -> ordinary-user proxy for one MCP host session.
/// Keeps `UiaCache` warm across `ui_inspect_tree` -> `ui_invoke` calls.
pub(crate) struct UserProxy {
    pipe: Pipe,
    agent: user_backend::Lease,
    session_id: u32,
}

impl UserProxy {
    fn connect(cancel: &CancellationToken) -> Result<Self> {
        let session_id = process::active_session();
        ensure!(
            session_id != 0,
            "当前无活跃交互式 Windows 用户会话（可能处于未登录锁屏界面）"
        );
        let pipe_name = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
        let pipe = Pipe::server(&pipe_name, true)?;
        let agent = user_backend::Lease::connect(
            user_backend::Role::McpPeerExt,
            &pipe_name,
            session_id,
            || !cancel.is_cancelled(),
        )
        .context("连接普通用户后台失败（当前可能尚未登录 Windows 桌面）")?;
        let until = Instant::now() + Duration::from_secs(10);
        pipe.accept(|| !cancel.is_cancelled() && agent.alive() && Instant::now() < until)?;
        ensure!(
            pipe.peer_pid(true)? == agent.pid,
            "MCP 用户代理进程身份不匹配"
        );
        ensure!(pipe.peer_session(true)? == session_id, "MCP 用户会话已切换");
        Ok(Self {
            pipe,
            agent,
            session_id,
        })
    }

    fn is_healthy(&self) -> bool {
        self.agent.alive() && process::active_session() == self.session_id
    }

    fn exchange(
        &self,
        request: McpPeerRequest,
        window_protection: Option<WindowProtection>,
        input_window_protection: Option<WindowProtection>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<McpPeerResponse> {
        let permitted = || !cancel.is_cancelled() && self.agent.alive();
        let envelope = AgentRequest {
            close: false,
            request: Some(request),
            window_protection,
            input_window_protection,
        };
        self.pipe
            .send_timeout(&envelope, Duration::from_secs(5), permitted)?;
        let reply: AgentReply = self.pipe.receive_timeout(timeout, permitted)?;
        Ok(reply.response)
    }

    pub(crate) fn close(self) {
        let _ = self.pipe.send_timeout(
            &AgentRequest {
                close: true,
                request: None,
                window_protection: None,
                input_window_protection: None,
            },
            Duration::from_millis(500),
            || true,
        );
        let Self { pipe, agent, .. } = self;
        drop(pipe);
        let _ = agent.finish();
    }
}

/// Calls the persistent session-scoped user proxy (reconnecting automatically if
/// the user session switched or the user-backend restarted).
pub(crate) async fn call_persistent(
    slot: Arc<tokio::sync::Mutex<Option<UserProxy>>>,
    request: McpPeerRequest,
    window_protection: Option<WindowProtection>,
    input_window_protection: Option<WindowProtection>,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<McpPeerResponse> {
    let mut guard = slot.lock().await;
    let existing = guard.take();
    let result =
        crate::spawn_blocking_erased(move || -> (Option<UserProxy>, Result<McpPeerResponse>) {
            let proxy = match existing {
                Some(p) if p.is_healthy() => p,
                Some(stale) => {
                    stale.close();
                    match UserProxy::connect(&cancel) {
                        Ok(p) => p,
                        Err(e) => return (None, Err(e)),
                    }
                }
                None => match UserProxy::connect(&cancel) {
                    Ok(p) => p,
                    Err(e) => return (None, Err(e)),
                },
            };
            match proxy.exchange(
                request,
                window_protection,
                input_window_protection,
                timeout,
                &cancel,
            ) {
                Ok(resp) => (Some(proxy), Ok(resp)),
                Err(err) => {
                    proxy.close();
                    (None, Err(err))
                }
            }
        })
        .await
        .context("MCP 用户代理调度线程中断")?;
    *guard = result.0;
    result.1
}

/// Opens a dedicated per-call user proxy for long-running operations (`ExecProcess`,
/// `WaitScreenChange`) so they run concurrently without blocking fast UIA/capture
/// calls and cancel immediately when `cancel` fires.
pub(crate) async fn call_dedicated(
    request: McpPeerRequest,
    window_protection: Option<WindowProtection>,
    input_window_protection: Option<WindowProtection>,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<McpPeerResponse> {
    crate::spawn_blocking_erased(move || {
        let proxy = UserProxy::connect(&cancel)?;
        let res = proxy.exchange(
            request,
            window_protection,
            input_window_protection,
            timeout,
            &cancel,
        );
        proxy.close();
        res
    })
    .await
    .context("MCP 独立用户代理线程中断")?
}

/// Entrypoint executed inside the ordinary-user `user_backend` process (`Role::McpPeerExt`).
pub(crate) fn run(pipe_name: &str, parent: u32) -> Result<()> {
    ensure!(
        pipe_name.starts_with(PREFIX) && pipe_name.len() < 150,
        "MCP 用户代理管道无效"
    );
    ensure!(
        vault::sid(std::process::id())? != "S-1-5-18",
        "MCP 用户代理禁止使用 SYSTEM 身份运行"
    );
    let pipe = Pipe::client(pipe_name)?.ok_or_else(|| anyhow::anyhow!("MCP 用户代理会话已结束"))?;
    ensure!(pipe.peer_pid(false)? == parent, "MCP 父进程身份不匹配");
    let session = process::session(std::process::id())?;
    ensure!(pipe.peer_session(false)? == session, "MCP 用户会话不匹配");

    let rt = tokio::runtime::Handle::current();
    let uia_cache = Arc::new(UiaCache::default());
    let permitted = || {
        user_backend::permitted()
            && process::active_session() == session
            && pipe.queued_bytes().is_ok()
    };

    while permitted() {
        if !pipe.available()? {
            continue;
        }
        let req: AgentRequest = pipe.receive_timeout(Duration::from_secs(5), permitted)?;
        if req.close {
            break;
        }
        let Some(peer_req) = req.request else {
            break;
        };

        let op_cancel = CancellationToken::new();
        let child_cancel = op_cancel.clone();
        let uia_c = Arc::clone(&uia_cache);
        let wp = req.window_protection;
        let iwp = req.input_window_protection;

        // Run the async handler on the user-backend Tokio runtime while the current
        // thread watches for parent disconnect / session switch / shutdown so
        // long-running ExecProcess / WaitScreenChange tasks cancel immediately.
        let handle = rt.spawn(crate::box_fut(async move {
            execute_in_user_session(peer_req, wp, iwp, &uia_c, child_cancel).await
        }));

        while !handle.is_finished() {
            if !permitted() {
                op_cancel.cancel();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let response = match rt.block_on(handle) {
            Ok(resp) => resp,
            Err(err) => McpPeerResponse::Error {
                code: "USER_AGENT_PANIC".into(),
                message: format!("用户会话执行异常：{err}"),
            },
        };

        if !permitted() {
            break;
        }
        pipe.send_timeout(&AgentReply { response }, Duration::from_secs(5), permitted)?;
    }

    Ok(())
}

async fn execute_in_user_session(
    request: McpPeerRequest,
    window_protection: Option<WindowProtection>,
    input_window_protection: Option<WindowProtection>,
    uia_cache: &Arc<UiaCache>,
    cancel: CancellationToken,
) -> McpPeerResponse {
    match request {
        McpPeerRequest::CaptureSnapshot {
            screen_id,
            hwnd,
            region,
            max_width,
            format,
            quality,
            grid_overlay,
        } => {
            match super::host_capture::handle_snapshot(
                screen_id,
                hwnd,
                region,
                max_width,
                format,
                quality,
                grid_overlay,
                window_protection,
            )
            .await
            {
                Ok(snap) => McpPeerResponse::Snapshot(snap),
                Err(err) => err_resp("CAPTURE_FAILED", err),
            }
        }
        McpPeerRequest::WaitScreenChange {
            screen_id,
            region,
            threshold,
            timeout_ms,
            max_width,
            format,
            quality,
            grid_overlay,
        } => {
            match super::host_capture::handle_wait_screen_change(
                screen_id,
                region,
                threshold,
                timeout_ms,
                max_width,
                format,
                quality,
                grid_overlay,
                window_protection,
                cancel,
            )
            .await
            {
                Ok(snap) => McpPeerResponse::Snapshot(snap),
                Err(err) => err_resp("WAIT_CHANGE_FAILED", err),
            }
        }
        McpPeerRequest::ExecProcess {
            program,
            args,
            command,
            shell,
            cwd,
            env,
            timeout_secs,
            elevated: _,
            max_output_bytes,
        } => {
            match super::host_exec::handle_exec(
                program,
                args,
                command,
                shell,
                cwd,
                env,
                timeout_secs,
                max_output_bytes,
                cancel,
            )
            .await
            {
                Ok(res) => McpPeerResponse::Exec(res),
                Err(err) => err_resp("EXEC_FAILED", err),
            }
        }
        McpPeerRequest::ClipboardGet => {
            match super::host_clipboard::handle_clipboard_get(window_protection).await {
                Ok(text) => {
                    let length = text.chars().count();
                    McpPeerResponse::ClipboardText { text, length }
                }
                Err(err) => err_resp("CLIPBOARD_FAILED", err),
            }
        }
        McpPeerRequest::ClipboardSet { text } => {
            match super::host_clipboard::handle_clipboard_set(text, window_protection).await {
                Ok(length) => McpPeerResponse::Ok {
                    data: serde_json::json!({ "ok": true, "length": length }),
                },
                Err(err) => err_resp("CLIPBOARD_FAILED", err),
            }
        }
        McpPeerRequest::UiListWindows { include_minimized } => {
            match super::host_uia::handle_list_windows(include_minimized, window_protection).await {
                Ok((windows, foreground_hwnd)) => McpPeerResponse::Windows {
                    windows,
                    foreground_hwnd,
                },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiFocusWindow { hwnd, action } => {
            match super::host_uia::handle_focus_window(hwnd, action, input_window_protection).await
            {
                Ok(data) => McpPeerResponse::Ok { data },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiInspectTree {
            hwnd,
            max_depth,
            max_nodes,
        } => {
            match super::host_uia::handle_inspect_tree(
                hwnd,
                max_depth,
                max_nodes,
                window_protection,
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok((hwnd, title, screen_id, node_count, truncated, root)) => {
                    McpPeerResponse::UiaTree {
                        hwnd,
                        title,
                        screen_id,
                        node_count,
                        truncated,
                        root,
                    }
                }
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiInvoke {
            element_id,
            action,
            value,
        } => {
            match super::host_uia::handle_invoke(
                element_id,
                action,
                value,
                input_window_protection,
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok(data) => McpPeerResponse::Ok { data },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiFindElements {
            hwnd,
            query,
            control_type,
            interactive_only,
            max_results,
        } => {
            match super::host_uia::handle_find_elements(
                hwnd,
                query,
                control_type,
                interactive_only,
                max_results,
                window_protection,
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok((hwnd, title, screen_id, total_scanned, truncated, elements)) => {
                    McpPeerResponse::UiaElements {
                        hwnd,
                        title,
                        screen_id,
                        total_scanned,
                        truncated,
                        elements,
                    }
                }
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiOcr {
            hwnd,
            screen_id,
            region,
            query,
            language,
        } => {
            match super::host_ocr::handle_ocr(
                hwnd,
                screen_id,
                region,
                query,
                language,
                window_protection,
            )
            .await
            {
                Ok(res) => McpPeerResponse::Ocr(res),
                Err(err) => err_resp("OCR_FAILED", err),
            }
        }
        McpPeerRequest::FsReadText {
            path,
            start_line,
            max_lines,
            tail_lines,
            max_bytes,
        } => {
            match super::host_fs::handle_read_text(
                path, start_line, max_lines, tail_lines, max_bytes,
            )
            .await
            {
                Ok(res) => McpPeerResponse::FileRead(res),
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::FsWriteText {
            path,
            content,
            append,
            create_dirs,
        } => match super::host_fs::handle_write_text(path, content, append, create_dirs).await {
            Ok(data) => McpPeerResponse::Ok { data },
            Err(err) => err_resp("FS_FAILED", err),
        },
        McpPeerRequest::FsSearch {
            root,
            name_pattern,
            content_regex,
            max_depth,
            max_results,
        } => {
            match super::host_fs::handle_search(
                root.clone(),
                name_pattern,
                content_regex,
                max_depth,
                max_results,
            )
            .await
            {
                Ok((matches, truncated)) => McpPeerResponse::FileSearch {
                    root,
                    matches,
                    truncated,
                },
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::FsStat {
            path,
            compute_sha256,
        } => match super::host_fs::handle_stat(path, compute_sha256).await {
            Ok(res) => McpPeerResponse::FileStat(res),
            Err(err) => err_resp("FS_FAILED", err),
        },
        other => McpPeerResponse::Error {
            code: "UNSUPPORTED_USER_OP".into(),
            message: format!("不支持在用户代理中执行的请求：{other:?}"),
        },
    }
}

fn err_resp(code: &str, err: anyhow::Error) -> McpPeerResponse {
    McpPeerResponse::Error {
        code: code.to_owned(),
        message: format!("{err:#}"),
    }
}
