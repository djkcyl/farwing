//! Domain 4: Independent Remote File Transfer & Directory Management (Windows & POSIX paths).

use super::{RegisteredTool, opt_bool, opt_str, opt_u64, req_str};
use crate::features::file_transfer::service::{self as ft_svc, Command, Direction, Record, TaskState};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_list".into(),
                description: "List files and directories on the remote device (supports Windows drive/UNC paths and macOS/Linux POSIX paths). Empty path lists root/drives.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string", "default": "", "description": "Remote directory path (empty for root/drives)" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_mkdir".into(),
                description: "Create a new directory inside a remote parent directory.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "parent_path", "name"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "parent_path": { "type": "string" },
                        "name": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_rename".into(),
                description: "Rename a file or directory on the remote device.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "path", "new_name"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string", "description": "Full remote path of item to rename" },
                        "new_name": { "type": "string", "description": "New leaf file/folder name" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_delete".into(),
                description: "Delete a file or directory on the remote device (requires admin profile).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "path"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string" },
                        "is_dir": { "type": "boolean", "default": false, "description": "Set true when deleting a directory" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Admin,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_upload".into(),
                description: "Upload a local file or directory to a remote directory with progress reporting and resumable transfer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "local_path", "remote_dir"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "local_path": { "type": "string" },
                        "remote_dir": { "type": "string" },
                        "overwrite": { "type": "boolean", "default": false },
                        "wait": { "type": "boolean", "default": true, "description": "Wait for transfer to complete before returning" },
                        "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 3600, "default": 300 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_download".into(),
                description: "Download a remote file or directory to a local directory with progress reporting and resumable transfer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "remote_path", "local_dir"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "remote_path": { "type": "string" },
                        "local_dir": { "type": "string" },
                        "overwrite": { "type": "boolean", "default": false },
                        "wait": { "type": "boolean", "default": true },
                        "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 3600, "default": 300 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_transfer_list".into(),
                description: "List current and historical file transfer tasks and their byte progress for a device.".into(),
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
                name: "fs_transfer_control".into(),
                description: "Pause, resume, cancel, remove a file transfer task, or clear completed records.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["pause", "resume", "cancel", "remove", "pause_all", "resume_all", "clear_completed"] },
                        "task_key": { "type": "string", "description": "Required for pause/resume/cancel/remove" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
    ]
}

async fn ensure_files_ready(
    ctx: &ToolContext<'_>,
    sess: &Arc<McpDeviceSession>,
) -> Result<ft_svc::Handle> {
    ensure!(
        !sess.is_assistance,
        "当前会话为远程协助连接，协议与安全边界不开放后台独立文件管理器；如需向对方发送文件，请使用 clipboard_send_files（需对端开启剪贴板文件复制）"
    );
    let existing = sess
        .files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let handle = if let Some(h) = existing {
        h
    } else {
        let client = ctx.engine.authenticated_client()?;
        let device = ctx.engine.resolve_device(&sess.device_id).await?;
        let h = ft_svc::start(client, device, ctx.engine.media_options());
        let _ = h.send(Command::Connect);
        let mut slot = sess.files.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.as_ref() {
            prev.clone()
        } else {
            *slot = Some(h.clone());
            h
        }
    };

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        ensure!(!ctx.cancel.is_cancelled(), "文件服务连接已取消");
        let snap = handle.snapshot();
        if snap.connected {
            return Ok(handle);
        }
        if let Some(err) = snap.error
            && !snap.connecting
        {
            bail!("文件传输服务连接失败：{err}");
        }
        if Instant::now() >= deadline {
            bail!("等待远端文件传输服务就绪超时");
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => bail!("文件服务连接已取消"),
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
        }
    }
}

pub fn transfers_snapshot_json(sess: &Arc<McpDeviceSession>) -> Value {
    let Some(handle) = sess.files.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return json!({ "connected": false, "records": [] });
    };
    let snap = handle.snapshot();
    let records: Vec<Value> = snap
        .records
        .iter()
        .map(|r| {
            let prog = snap.progress.get(&r.key);
            json!({
                "key": r.key,
                "direction": match r.direction {
                    Direction::Upload => "upload",
                    Direction::Download => "download",
                },
                "source": r.source,
                "destination": r.destination,
                "state": r.state.label(),
                "total_bytes": r.total,
                "transferred_bytes": prog.map_or(r.confirmed, |p| p.bytes),
                "speed_bps": prog.map_or(0.0, |p| p.speed),
                "error": r.error,
            })
        })
        .collect();
    json!({
        "connected": snap.connected,
        "error": snap.error,
        "records": records,
    })
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "fs_list" => {
            let device_id = req_str(args, "device_id")?;
            let path = opt_str(args, "path").unwrap_or("").to_owned();
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let prev_rev = handle.snapshot().remote.revision;
            handle.send(Command::Browse(true, path.clone()))?;

            let deadline = Instant::now() + Duration::from_secs(20);
            let snap = loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("列举远端目录已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(60)) => {}
                }
                let s = handle.snapshot();
                if s.remote.revision > prev_rev && !s.remote.busy {
                    break s;
                }
                if Instant::now() >= deadline {
                    bail!("列举远端目录超时");
                }
            };
            if let Some(err) = snap.remote.error {
                bail!("列举远端目录失败：{err}");
            }
            let entries: Vec<Value> = snap
                .remote
                .entries
                .iter()
                .map(|e| {
                    json!({
                        "name": e.name,
                        "full_path": e.full_path,
                        "is_dir": e.entry_type == 1,
                        "entry_type": e.entry_type,
                        "size": e.size,
                        "modified_time": e.modified_time,
                    })
                })
                .collect();
            Ok(Some(CallToolResult::json(json!({
                "path": snap.remote.path,
                "count": entries.len(),
                "entries": entries,
            }))))
        }
        "fs_mkdir" => {
            let device_id = req_str(args, "device_id")?;
            let parent_path = req_str(args, "parent_path")?.to_owned();
            let dir_name = req_str(args, "name")?.to_owned();
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let err_seq = handle.snapshot().error_seq;
            handle.send(Command::Create(true, parent_path.clone(), dir_name.clone()))?;
            wait_operation_done(ctx, &handle, err_seq).await?;
            Ok(Some(CallToolResult::json(json!({
                "created": true,
                "parent_path": parent_path,
                "name": dir_name,
            }))))
        }
        "fs_rename" => {
            let device_id = req_str(args, "device_id")?;
            let path = req_str(args, "path")?.to_owned();
            let new_name = req_str(args, "new_name")?.to_owned();
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let err_seq = handle.snapshot().error_seq;
            handle.send(Command::Rename(true, path.clone(), new_name.clone()))?;
            wait_operation_done(ctx, &handle, err_seq).await?;
            Ok(Some(CallToolResult::json(json!({
                "renamed": true,
                "path": path,
                "new_name": new_name,
            }))))
        }
        "fs_delete" => {
            let device_id = req_str(args, "device_id")?;
            let path = req_str(args, "path")?.to_owned();
            let is_dir = opt_bool(args, "is_dir").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let err_seq = handle.snapshot().error_seq;
            handle.send(Command::Delete(true, path.clone(), is_dir))?;
            wait_operation_done(ctx, &handle, err_seq).await?;
            Ok(Some(CallToolResult::json(json!({
                "deleted": true,
                "path": path,
                "is_dir": is_dir,
            }))))
        }
        "fs_upload" | "fs_download" => {
            let is_upload = name == "fs_upload";
            let device_id = req_str(args, "device_id")?;
            let (source, dest, dir) = if is_upload {
                (
                    req_str(args, "local_path")?.to_owned(),
                    req_str(args, "remote_dir")?.to_owned(),
                    Direction::Upload,
                )
            } else {
                (
                    req_str(args, "remote_path")?.to_owned(),
                    req_str(args, "local_dir")?.to_owned(),
                    Direction::Download,
                )
            };
            let policy_code = if opt_bool(args, "overwrite").unwrap_or(false) {
                1
            } else {
                0
            };
            let wait = opt_bool(args, "wait").unwrap_or(true);
            let timeout_secs = opt_u64(args, "timeout_secs").unwrap_or(300).clamp(5, 3600);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let record = Record::new(dir, source.clone(), dest.clone(), policy_code);
            let key = record.key.clone();
            handle.send(Command::Add(vec![record]))?;

            if !wait {
                return Ok(Some(CallToolResult::json(json!({
                    "task_key": key,
                    "state": "queued",
                    "source": source,
                    "destination": dest,
                }))));
            }

            let deadline = Instant::now() + Duration::from_secs(timeout_secs);
            loop {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {
                        let _ = handle.send(Command::Cancel(key.clone()));
                        bail!("文件传输已取消");
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
                let snap = handle.snapshot();
                if let Some(rec) = snap.records.iter().find(|r| r.key == key) {
                    let bytes = snap
                        .progress
                        .get(&key)
                        .map_or(rec.confirmed, |p| p.bytes);
                    if rec.total > 0 {
                        ctx.report_progress(
                            bytes as f64,
                            Some(rec.total as f64),
                            format!("{}: {bytes} / {} bytes", rec.state.label(), rec.total),
                        );
                    }
                    match rec.state {
                        TaskState::Done | TaskState::Skipped => {
                            ctx.engine.notify_resource_updated(format!(
                                "uuyc://sessions/{device_id}/transfers"
                            ));
                            return Ok(Some(CallToolResult::json(json!({
                                "task_key": key,
                                "state": rec.state.label(),
                                "source": rec.source,
                                "destination": rec.destination,
                                "total_bytes": rec.total,
                                "transferred_bytes": bytes,
                            }))));
                        }
                        TaskState::Failed => {
                            bail!(
                                "文件传输失败：{}",
                                rec.error.as_deref().unwrap_or("未知错误")
                            );
                        }
                        TaskState::Cancelled => bail!("文件传输已取消"),
                        TaskState::Paused => {
                            return Ok(Some(CallToolResult::json(json!({
                                "task_key": key,
                                "state": "paused",
                                "total_bytes": rec.total,
                                "transferred_bytes": bytes,
                            }))));
                        }
                        TaskState::Queued | TaskState::Running => {}
                    }
                }
                if Instant::now() >= deadline {
                    bail!("等待文件传输完成超时（task_key={key}，传输仍在后台进行，可用 fs_transfer_list 查询）");
                }
            }
        }
        "fs_transfer_list" => {
            let device_id = req_str(args, "device_id")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let _ = ensure_files_ready(ctx, &sess).await?;
            Ok(Some(CallToolResult::json(transfers_snapshot_json(&sess))))
        }
        "fs_transfer_control" => {
            let device_id = req_str(args, "device_id")?;
            let action = req_str(args, "action")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_files_ready(ctx, &sess).await?;
            let cmd = match action {
                "pause" => Command::Pause(req_str(args, "task_key")?.to_owned()),
                "resume" => Command::Resume(req_str(args, "task_key")?.to_owned()),
                "cancel" => Command::Cancel(req_str(args, "task_key")?.to_owned()),
                "remove" => Command::Remove(req_str(args, "task_key")?.to_owned()),
                "pause_all" => Command::PauseAll,
                "resume_all" => Command::ResumeAll,
                "clear_completed" => Command::ClearCompleted,
                other => bail!("无效传输控制操作 `{other}`"),
            };
            handle.send(cmd)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "action": action,
            }))))
        }
        _ => Ok(None),
    }
}

async fn wait_operation_done(
    ctx: &ToolContext<'_>,
    handle: &ft_svc::Handle,
    prev_err_seq: u64,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    // Allow worker to pick up the queued command.
    tokio::time::sleep(Duration::from_millis(80)).await;
    loop {
        let snap = handle.snapshot();
        if snap.error_seq > prev_err_seq
            && let Some(err) = snap.error
        {
            bail!("远端文件操作失败：{err}");
        }
        if !snap.operation_busy {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待远端文件操作完成超时");
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => bail!("远端文件操作已取消"),
            _ = tokio::time::sleep(Duration::from_millis(60)) => {}
        }
    }
}
