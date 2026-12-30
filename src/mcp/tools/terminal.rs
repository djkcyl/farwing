//! Domain 3: Remote Terminal (ConPTY / Linux PTY) — both structured single-command
//! execution (`terminal_exec`) and full interactive multi-tab PTY sessions.

use super::{RegisteredTool, opt_bool, opt_str, opt_u64, req_str};
use crate::features::terminal::controller::service::{self as term_svc, Command, Phase};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_status".into(),
                description: "Inspect remote terminal readiness, lock status, available shells (PowerShell 7 / PowerShell / CMD / Git Bash / WSL / bash), elevation capability, and existing persistent remote terminal sessions.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_unlock".into(),
                description: "Unlock a password-locked remote terminal session using the remote Windows account password. Password is zeroized and never logged.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "password"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "password": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_exec".into(),
                description: "Execute a command or process on the remote device and return clean stdout/stderr and exit code. On OpenUUYC-to-OpenUUYC peers, automatically uses native structured process execution (zero ConPTY scraping, supports program+args[], separate stderr, and peer-approved temporary diagnostic execution in Remote Assistance). Setting elevated=true requires admin profile.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "command": { "type": "string", "description": "Shell command line to execute (required unless `program` is provided)" },
                        "program": { "type": "string", "description": "Direct executable path/name to spawn without shell escaping (OpenUUYC-to-OpenUUYC)" },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Argument array when using `program`" },
                        "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional extra environment variables (OpenUUYC-to-OpenUUYC)" },
                        "shell": { "type": "string", "description": "Optional shell id/name from terminal_status (e.g. pwsh, powershell, cmd, bash)" },
                        "cwd": { "type": "string", "description": "Optional working directory" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "default": 60 },
                        "elevated": { "type": "boolean", "default": false, "description": "Run in elevated administrator daemon (requires admin profile and host permission)" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_open".into(),
                description: "Open a new interactive persistent remote terminal session (survives OpenUUYC updates/restarts). Returns session_id for subsequent write/read/signal/kill calls.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "shell": { "type": "string", "default": "" },
                        "name": { "type": "string", "default": "" },
                        "cols": { "type": "integer", "minimum": 20, "maximum": 500, "default": 120 },
                        "rows": { "type": "integer", "minimum": 5, "maximum": 200, "default": 36 },
                        "elevated": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_attach".into(),
                description: "Attach to an existing persistent remote terminal session by session_id (listed in terminal_status).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "cols": { "type": "integer", "default": 120 },
                        "rows": { "type": "integer", "default": 36 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_write".into(),
                description: "Send raw text/stdin bytes to an open interactive terminal session (append '\\r' or '\\n' to submit a line).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id", "data"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "data": { "type": "string" },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 250, "description": "Optional milliseconds to wait before returning the updated terminal screen" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_read".into(),
                description: "Read the rendered clean plain-text viewport (or full scrollback history) of an interactive terminal session, along with cursor position and exit status.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "include_history": { "type": "boolean", "default": false, "description": "Include scrollback history buffer above current viewport" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_signal".into(),
                description: "Send a control signal (e.g. SIGINT / Ctrl+C, SIGTERM) or resize an interactive terminal session.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" },
                        "signal": { "type": "string", "description": "Signal name such as SIGINT, SIGTERM, SIGKILL" },
                        "cols": { "type": "integer" },
                        "rows": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "terminal_kill".into(),
                description: "Terminate and remove a persistent remote terminal session by session_id.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "session_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "session_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Operator,
        },
    ]
}

async fn ensure_terminal_ready(
    ctx: &ToolContext<'_>,
    sess: &Arc<McpDeviceSession>,
) -> Result<term_svc::Handle> {
    ensure!(
        !sess.is_assistance,
        "当前会话为远程协助连接，协议与安全边界不开放后台远程终端；如需执行命令，请通过 input_key_press(['Win','r']) + input_type_text + screen_capture 在对方桌面交互操作"
    );
    let existing = sess
        .terminal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let handle = if let Some(h) = existing {
        h
    } else {
        let client = ctx.engine.authenticated_client()?;
        let device = ctx.engine.resolve_device(&sess.device_id).await?;
        let h = term_svc::start(client, device, ctx.engine.media_options());
        let mut slot = sess.terminal.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.as_ref() {
            prev.clone()
        } else {
            *slot = Some(h.clone());
            h
        }
    };

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        ensure!(!ctx.cancel.is_cancelled(), "终端连接已取消");
        let snap = handle.snapshot();
        match snap.phase {
            Phase::Ready | Phase::Locked { .. } => return Ok(handle),
            Phase::Disconnected(msg) => bail!("远程终端连接断开：{msg}"),
            Phase::Connecting | Phase::CheckingEnv => {
                if let Some(err) = snap.error {
                    bail!("远程终端初始化失败：{err}");
                }
                if Instant::now() >= deadline {
                    bail!("等待远程终端就绪超时");
                }
            }
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => bail!("终端连接已取消"),
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
        }
    }
}

pub fn read_tab_plain_text(
    sess: &Arc<McpDeviceSession>,
    session_id: u32,
    include_history: bool,
) -> Result<String> {
    let handle = sess
        .terminal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| anyhow!("该设备尚未初始化终端服务"))?;
    let snap = handle.snapshot();
    let tab = snap
        .tabs
        .iter()
        .find(|t| t.session_id == session_id)
        .ok_or_else(|| anyhow!("未找到已打开的终端标签页 session_id={session_id}"))?;
    let rt = tab.runtime.lock().unwrap_or_else(|e| e.into_inner());
    Ok(if include_history {
        rt.emulator.plain_text_with_history()
    } else {
        rt.emulator.plain_text_viewport()
    })
}

fn snapshot_to_json(snap: &term_svc::Snapshot) -> Value {
    let phase = match &snap.phase {
        Phase::Connecting => "connecting",
        Phase::CheckingEnv => "checking_env",
        Phase::Locked { .. } => "locked",
        Phase::Ready => "ready",
        Phase::Disconnected(_) => "disconnected",
    };
    let lock_error = match &snap.phase {
        Phase::Locked { error } => error.clone(),
        _ => None,
    };
    let shells: Vec<Value> = snap
        .available_shells
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "label": s.label,
            })
        })
        .collect();
    let sessions: Vec<Value> = snap
        .sessions
        .iter()
        .map(|s| {
            let meta = snap.native_meta.get(&s.session_id);
            json!({
                "session_id": s.session_id,
                "name": s.name,
                "shell": s.shell,
                "elevated": meta.is_some_and(|m| m.elevated),
                "title": meta.and_then(|m| m.title.clone()),
                "attached": snap.tabs.iter().any(|t| t.session_id == s.session_id),
            })
        })
        .collect();
    json!({
        "phase": phase,
        "lock_error": lock_error,
        "native_enhanced": snap.native_enhanced,
        "elevation_allowed": snap.elevation_allowed,
        "elevation_available": snap.elevation_available,
        "elevation_reason": snap.elevation_reason,
        "available_shells": shells,
        "sessions": sessions,
        "error": snap.error,
        "notice": snap.notice,
    })
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "terminal_status" => {
            let device_id = req_str(args, "device_id")?;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let _ = handle.send(Command::RefreshSessions);
            tokio::time::sleep(Duration::from_millis(120)).await;
            let snap = handle.snapshot();
            Ok(Some(CallToolResult::json(snapshot_to_json(&snap))))
        }
        "terminal_unlock" => {
            let device_id = req_str(args, "device_id")?;
            let password = req_str(args, "password")?.to_owned();
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.send(Command::Unlock(password))?;
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let snap = handle.snapshot();
                match snap.phase {
                    Phase::Ready => {
                        return Ok(Some(CallToolResult::json(json!({
                            "unlocked": true,
                            "status": snapshot_to_json(&snap),
                        }))));
                    }
                    Phase::Locked { error: Some(err) } if !snap.unlock_pending => {
                        bail!("远程终端解锁失败：{err}");
                    }
                    Phase::Disconnected(msg) => bail!("远程终端断开：{msg}"),
                    _ if Instant::now() >= deadline => bail!("等待远程终端解锁响应超时"),
                    _ => {}
                }
            }
        }
        "terminal_open" => {
            let device_id = req_str(args, "device_id")?;
            let elevated = opt_bool(args, "elevated").unwrap_or(false);
            if elevated {
                ctx.policy
                    .check_profile(PermissionProfile::Admin, "terminal_open(elevated)")?;
            }
            let shell = opt_str(args, "shell").unwrap_or("").to_owned();
            let tab_name = opt_str(args, "name").unwrap_or("").to_owned();
            let cols = opt_u64(args, "cols").unwrap_or(120).clamp(20, 500) as u16;
            let rows = opt_u64(args, "rows").unwrap_or(36).clamp(5, 200) as u16;

            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let snap_before = handle.snapshot();
            ensure!(
                matches!(snap_before.phase, Phase::Ready),
                "远程终端处于锁定状态，请先调用 terminal_unlock 解锁"
            );
            let existing_ids: std::collections::HashSet<u32> =
                snap_before.tabs.iter().map(|t| t.session_id).collect();

            handle.send(Command::OpenNew {
                shell,
                name: tab_name,
                cols,
                rows,
                elevated,
            })?;

            let deadline = Instant::now() + Duration::from_secs(15);
            let new_tab = loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("打开远程终端已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                }
                let snap = handle.snapshot();
                if let Some(tab) = snap.tabs.iter().find(|t| !existing_ids.contains(&t.session_id)) {
                    break tab.clone();
                }
                if let Some(err) = snap.error
                    && !snap.busy
                {
                    bail!("打开远程终端失败：{err}");
                }
                if Instant::now() >= deadline {
                    bail!("等待新远程终端会话创建超时");
                }
            };

            Ok(Some(CallToolResult::json(json!({
                "session_id": new_tab.session_id,
                "name": new_tab.name,
                "shell": new_tab.shell,
                "shell_label": new_tab.shell_label,
                "elevated": new_tab.elevated,
            }))))
        }
        "terminal_attach" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少 session_id"))? as u32;
            let cols = opt_u64(args, "cols").unwrap_or(120).clamp(20, 500) as u16;
            let rows = opt_u64(args, "rows").unwrap_or(36).clamp(5, 200) as u16;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.send(Command::Attach {
                session_id,
                cols,
                rows,
            })?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                let snap = handle.snapshot();
                if snap.tabs.iter().any(|t| t.session_id == session_id) {
                    let screen = read_tab_plain_text(&sess, session_id, false)?;
                    return Ok(Some(CallToolResult::json(json!({
                        "session_id": session_id,
                        "attached": true,
                        "screen": screen,
                    }))));
                }
                if Instant::now() >= deadline {
                    bail!("附加到终端会话 {session_id} 超时");
                }
            }
        }
        "terminal_write" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少 session_id"))? as u32;
            let data = req_str(args, "data")?;
            let wait_ms = opt_u64(args, "wait_ms").unwrap_or(250).min(30_000);
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.send(Command::Stdin {
                session_id,
                data: data.as_bytes().to_vec(),
            })?;
            if wait_ms > 0 {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {}
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }
            }
            let screen = read_tab_plain_text(&sess, session_id, false).unwrap_or_default();
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "written_bytes": data.len(),
                "screen": screen,
            }))))
        }
        "terminal_read" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少 session_id"))? as u32;
            let include_history = opt_bool(args, "include_history").unwrap_or(false);
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let snap = handle.snapshot();
            let tab = snap
                .tabs
                .iter()
                .find(|t| t.session_id == session_id)
                .ok_or_else(|| anyhow!("终端标签页 {session_id} 未打开，请先 terminal_open 或 terminal_attach"))?;
            let rt = tab.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let frame = rt.emulator.render();
            let text = if include_history {
                rt.emulator.plain_text_with_history()
            } else {
                rt.emulator.plain_text_viewport()
            };
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "title": tab.title,
                "exited": tab.exited,
                "cursor": { "col": frame.cursor.col, "line": frame.cursor.line, "visible": frame.cursor.visible },
                "history_lines": frame.history_size,
                "text": text,
            }))))
        }
        "terminal_signal" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少 session_id"))? as u32;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            if let Some(sig) = opt_str(args, "signal") {
                handle.send(Command::Signal {
                    session_id,
                    sig: sig.to_owned(),
                })?;
            }
            if let (Some(cols), Some(rows)) = (opt_u64(args, "cols"), opt_u64(args, "rows")) {
                handle.send(Command::Resize {
                    session_id,
                    cols: cols.clamp(20, 500) as u16,
                    rows: rows.clamp(5, 200) as u16,
                })?;
            }
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "ok": true,
            }))))
        }
        "terminal_kill" => {
            let device_id = req_str(args, "device_id")?;
            let session_id = opt_u64(args, "session_id")
                .ok_or_else(|| anyhow!("缺少 session_id"))? as u32;
            let sess = super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false).await?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            handle.send(Command::KillSession(session_id))?;
            Ok(Some(CallToolResult::json(json!({
                "session_id": session_id,
                "killed": true,
            }))))
        }
        "terminal_exec" => {
            let device_id = req_str(args, "device_id")?;
            let command_opt = opt_str(args, "command").filter(|s| !s.trim().is_empty());
            let program_opt = opt_str(args, "program").filter(|s| !s.trim().is_empty());
            ensure!(
                command_opt.is_some() || program_opt.is_some(),
                "请提供 `command` 或 `program` 参数"
            );
            let prog_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env_map: std::collections::BTreeMap<String, String> = args
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let shell = opt_str(args, "shell").unwrap_or("").to_owned();
            let cwd = opt_str(args, "cwd");
            let timeout_secs = opt_u64(args, "timeout_secs").unwrap_or(60).clamp(1, 600);
            let elevated = opt_bool(args, "elevated").unwrap_or(false);
            if elevated {
                ctx.policy
                    .check_profile(PermissionProfile::Admin, "terminal_exec(elevated)")?;
            }

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;

            // Fast path: OpenUUYC <-> OpenUUYC native structured ExecProcess (zero ConPTY scraping,
            // clean stdout/stderr separation, also supports peer-consented temp exec in assistance).
            if !elevated
                && let Some(caps) = sess.probe_peer_ext(sess.is_assistance, &ctx.cancel).await
            {
                if caps.terminal_allowed {
                    let resp = sess
                        .peer_ext()
                        .call(
                            crate::mcp::peer_ext::McpPeerRequest::ExecProcess {
                                program: program_opt.map(str::to_owned),
                                args: prog_args,
                                command: command_opt.map(str::to_owned),
                                shell: (!shell.is_empty()).then_some(shell.clone()),
                                cwd: cwd.map(str::to_owned),
                                env: env_map,
                                timeout_secs,
                                elevated: false,
                                max_output_bytes: 512 * 1024,
                            },
                            Duration::from_secs(timeout_secs + 10),
                            &ctx.cancel,
                        )
                        .await?;
                    if let crate::mcp::peer_ext::McpPeerResponse::Exec(res) = resp {
                        return Ok(Some(CallToolResult::json(json!({
                            "device_id": device_id,
                            "backend": "openuuyc_native_exec",
                            "program": res.program,
                            "exit_code": res.exit_code,
                            "timed_out": res.timed_out,
                            "truncated": res.truncated,
                            "elapsed_ms": res.elapsed_ms,
                            "stdout": res.stdout,
                            "stderr": res.stderr,
                            "output": res.stdout,
                        }))));
                    }
                } else if sess.is_assistance {
                    bail!(
                        "远程协助对端（OpenUUYC）尚未开启本次「临时诊断命令」授权；可请对方在控制中心「远程协助」页临时开启，或通过桌面交互（input_key_press(['Win','r']) + screen_capture）排查"
                    );
                }
            }

            let command = command_opt.ok_or_else(|| {
                anyhow!("直启 `program` + `args` 需要双端 OpenUUYC（OUMCP01）；请改用 `command` 参数")
            })?;
            let handle = ensure_terminal_ready(ctx, &sess).await?;
            let snap_before = handle.snapshot();
            ensure!(
                matches!(snap_before.phase, Phase::Ready),
                "远程终端处于锁定状态，请先调用 terminal_unlock 解锁"
            );

            // Spawn an isolated short-lived PTY tab with wide columns to avoid artificial wrapping.
            let existing_ids: std::collections::HashSet<u32> =
                snap_before.tabs.iter().map(|t| t.session_id).collect();
            let exec_tag = format!("mcp-exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            handle.send(Command::OpenNew {
                shell: shell.clone(),
                name: exec_tag.clone(),
                cols: 240,
                rows: 60,
                elevated,
            })?;

            let open_deadline = Instant::now() + Duration::from_secs(15);
            let tab = loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("执行远程命令已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(60)) => {}
                }
                let snap = handle.snapshot();
                if let Some(t) = snap.tabs.iter().find(|t| !existing_ids.contains(&t.session_id)) {
                    break t.clone();
                }
                if Instant::now() >= open_deadline {
                    bail!("创建临时执行终端超时");
                }
            };

            // Give the shell a brief moment to emit its initial banner/prompt.
            tokio::time::sleep(Duration::from_millis(350)).await;

            let start_marker = format!("__OUY_START_{}__", uuid::Uuid::new_v4().simple());
            let end_marker = format!("__OUY_END_{}__", uuid::Uuid::new_v4().simple());

            let flavor = classify_shell(sess.platform, &tab.shell);

            let wrapped = build_wrapped_command(
                command,
                cwd,
                &start_marker,
                &end_marker,
                flavor,
            );

            handle.send(Command::Stdin {
                session_id: tab.session_id,
                data: wrapped.into_bytes(),
            })?;

            let exec_deadline = Instant::now() + Duration::from_secs(timeout_secs);
            let mut timed_out = false;
            let mut exit_code: Option<i32> = None;
            let captured: String;

            loop {
                if ctx.cancel.is_cancelled() {
                    let _ = handle.send(Command::KillSession(tab.session_id));
                    bail!("远程命令执行已取消");
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                let text = read_tab_plain_text(&sess, tab.session_id, true).unwrap_or_default();
                if let Some((out, code)) = extract_marked_output(&text, &start_marker, &end_marker)
                {
                    captured = out;
                    exit_code = code;
                    break;
                }
                if Instant::now() >= exec_deadline {
                    timed_out = true;
                    captured = text;
                    break;
                }
            }

            // Always tear down the temporary execution tab cleanly.
            let _ = handle.send(Command::KillSession(tab.session_id));

            Ok(Some(CallToolResult::json(json!({
                "device_id": device_id,
                "shell": tab.shell,
                "exit_code": exit_code,
                "timed_out": timed_out,
                "output": captured,
            }))))
        }
        _ => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellFlavor {
    PowerShell,
    Cmd,
    Posix,
}

fn classify_shell(platform: i32, shell: &str) -> ShellFlavor {
    let lower = shell.trim().to_ascii_lowercase();
    if lower.contains("powershell") || lower.contains("pwsh") {
        return ShellFlavor::PowerShell;
    }
    if lower.contains("cmd") {
        return ShellFlavor::Cmd;
    }
    if platform != 1
        || lower == "sh"
        || lower.ends_with("/sh")
        || lower.ends_with("\\sh")
        || lower.contains("bash")
        || lower.contains("zsh")
        || lower.contains("fish")
        || lower.contains("dash")
        || lower.contains("wsl")
        || lower.contains("msys")
    {
        return ShellFlavor::Posix;
    }
    ShellFlavor::PowerShell
}

fn build_wrapped_command(
    command: &str,
    cwd: Option<&str>,
    start_marker: &str,
    end_marker: &str,
    flavor: ShellFlavor,
) -> String {
    let cmd_trimmed = command.trim();
    match flavor {
        ShellFlavor::Posix => {
            let cd_part = cwd
                .map(|d| format!("cd '{}' && ", d.replace('\'', "'\\''")))
                .unwrap_or_default();
            format!(
                "printf '\\n{start_marker}\\n'; {cd_part}{{ {cmd_trimmed} ; }}; __rc=$?; printf '\\n{end_marker}:%d\\n' \"$__rc\"\n"
            )
        }
        ShellFlavor::Cmd => {
            let cd_part = cwd
                .map(|d| format!("cd /d \"{d}\" & "))
                .unwrap_or_default();
            format!(
                "echo {start_marker} & {cd_part}({cmd_trimmed}) & call echo {end_marker}:%ERRORLEVEL%\r\n"
            )
        }
        ShellFlavor::PowerShell => {
            let cd_part = cwd
                .map(|d| format!("Set-Location -LiteralPath '{}'; ", d.replace('\'', "''")))
                .unwrap_or_default();
            let body = cmd_trimmed.trim_end_matches(';');
            format!(
                "Write-Output '{start_marker}'; {cd_part}$global:LASTEXITCODE = 0; $__ok = $true; try {{ {body}; $__ok = $? }} catch {{ Write-Error $_; $__ok = $false; if (-not $LASTEXITCODE) {{ $global:LASTEXITCODE = 1 }} }}; $ec = if ($LASTEXITCODE -ne 0) {{ $LASTEXITCODE }} elseif ($__ok) {{ 0 }} else {{ 1 }}; Write-Output ('{end_marker}:' + $ec)\r\n"
            )
        }
    }
}

fn extract_marked_output(
    full_text: &str,
    start_marker: &str,
    end_marker: &str,
) -> Option<(String, Option<i32>)> {
    // Look for actual standalone marker lines (skipping echoed command line that contains both markers).
    let lines: Vec<&str> = full_text.lines().collect();
    let mut start_idx = None;
    let mut end_idx = None;
    let mut exit_code = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == start_marker {
            start_idx = Some(i);
            end_idx = None;
        } else if let Some(rest) = trimmed.strip_prefix(&format!("{end_marker}:"))
            && start_idx.is_some()
        {
            if let Ok(code) = rest.trim().parse::<i32>() {
                end_idx = Some(i);
                exit_code = Some(code);
                break;
            }
        }
    }

    let (s, e) = (start_idx?, end_idx?);
    let body = lines[(s + 1)..e].join("\n");
    Some((body, exit_code))
}
