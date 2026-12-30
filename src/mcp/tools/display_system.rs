//! Domain 8: Remote Display Mode/DPI, Virtual Displays, Super Screen,
//! Privacy Screen / Monitor Off, Remote System Actions, and Visual Annotations.

use super::{RegisteredTool, opt_bool, opt_f64, opt_i64, opt_u64, req_str};
use crate::features::stream_control::annotation::{LaserOptions, Point, Style};
use crate::features::stream_control::{
    DisplayChangeRequest, DisplayResolution, DisplayTopologyAction, PrivacyScreenMode,
    RemoteDisplayMode,
};
use crate::mcp::engine::{SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MCP_ANNOTATION_OWNER: u64 = 0x4D43_505F_414E_4E4F; // "MCP_ANNO"

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "display_set_mode".into(),
                description: "Change resolution and/or DPI scale on a specific remote monitor.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "screen_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" },
                        "width": { "type": "integer", "minimum": 640, "maximum": 7680 },
                        "height": { "type": "integer", "minimum": 480, "maximum": 4320 },
                        "dpi": { "type": "integer", "description": "DPI percentage (e.g. 100, 125, 150, 200)" },
                        "restore_initial": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "display_virtual_create".into(),
                description: "Create a new dedicated OpenUUYC/UU virtual display on the remote Windows host (ideal for non-intrusive background GUI tasks). On OpenUUYC-to-OpenUUYC peers, ephemeral=true (default) creates a session-bound virtual display with zero video streaming and automatic reclamation if MCP disconnects.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "width": { "type": "integer", "minimum": 800, "maximum": 3840, "default": 1920 },
                        "height": { "type": "integer", "minimum": 600, "maximum": 2160, "default": 1080 },
                        "ephemeral": { "type": "boolean", "default": true, "description": "Bind virtual display lifetime to this MCP session on OpenUUYC peers (auto-removed on disconnect)" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "display_virtual_remove".into(),
                description: "Remove a UU/OpenUUYC virtual display by its screen_id.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "screen_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "display_super_screen".into(),
                description: "Enter or exit Super Screen mode on the remote Windows host.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["enter", "exit"] },
                        "width": { "type": "integer", "default": 1920 },
                        "height": { "type": "integer", "default": 1080 },
                        "dpi": { "type": "integer", "default": 100 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "remote_privacy_screen".into(),
                description: "Switch remote privacy screen mode: 'off', 'normal' (privacy screensaver overlay), or 'enhanced' (turn off physical monitors). Requires admin profile.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "mode"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "mode": { "type": "string", "enum": ["off", "normal", "enhanced"] }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Admin,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "remote_system_action".into(),
                description: "Execute a remote system control action: mute / unmute remote speakers, toggle auto-lock on disconnect, lock workstation now, open task manager, show desktop, or open file explorer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "action": {
                            "type": "string",
                            "enum": [
                                "lock_screen",
                                "task_manager",
                                "show_desktop",
                                "file_explorer",
                                "mute_session",
                                "unmute_session",
                                "mute_permanent_on",
                                "mute_permanent_off",
                                "auto_lock_on",
                                "auto_lock_off"
                            ]
                        }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "annotate_draw".into(),
                description: "Draw visual annotations on the remote screen so a human watching the remote monitor can see AI guidance: highlight box, arrow/polyline, laser pulse, clear all, or turn off annotations.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["box", "polyline", "laser", "clear", "off"] },
                        "screen_id": { "type": "integer" },
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "width": { "type": "number", "minimum": 0.01, "maximum": 1.0 },
                        "height": { "type": "number", "minimum": 0.01, "maximum": 1.0 },
                        "points": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["x", "y"],
                                "properties": {
                                    "x": { "type": "number" },
                                    "y": { "type": "number" }
                                }
                            }
                        },
                        "color_argb": { "type": "integer", "description": "32-bit ARGB color (default 0xFFFF3B30 red)" },
                        "line_width": { "type": "number", "default": 4.0 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
    ]
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "display_set_mode" => {
            let device_id = req_str(args, "device_id")?;
            let screen_id = opt_i64(args, "screen_id")
                .ok_or_else(|| anyhow!("缺少 screen_id"))? as i32;
            let restore_initial = opt_bool(args, "restore_initial").unwrap_or(false);
            let dpi = opt_u64(args, "dpi").map(|v| v as u32);
            let resolution = if restore_initial {
                Some(DisplayResolution::Initial)
            } else if let (Some(w), Some(h)) = (opt_u64(args, "width"), opt_u64(args, "height")) {
                Some(DisplayResolution::Mode(RemoteDisplayMode {
                    width: w as u32,
                    height: h as u32,
                    pixel_width: 0,
                    pixel_height: 0,
                }))
            } else {
                None
            };
            ensure!(
                resolution.is_some() || dpi.is_some(),
                "请至少提供 width+height、dpi 或 restore_initial=true"
            );

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Snapshot, false)
                    .await?;
            let control = sess.stream_control();
            control.apply_display_change(screen_id, DisplayChangeRequest { resolution, dpi })?;

            let deadline = Instant::now() + Duration::from_secs(12);
            while control.display_change_pending(screen_id) && Instant::now() < deadline {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("显示设置等待已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                }
            }
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));
            Ok(Some(CallToolResult::json(super::screen::screens_json(
                &sess,
            ))))
        }
        "display_virtual_create" => {
            let device_id = req_str(args, "device_id")?;
            let width = opt_u64(args, "width").unwrap_or(1920).clamp(800, 3840) as u32;
            let height = opt_u64(args, "height").unwrap_or(1080).clamp(600, 2160) as u32;
            let ephemeral = opt_bool(args, "ephemeral").unwrap_or(true);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            ensure!(
                !sess.is_assistance,
                "当前会话为远程协助连接，协议与安全边界不开放虚拟显示器扩展"
            );

            // Fast path: session-bound ephemeral virtual display on OpenUUYC peers (no video needed,
            // auto-reclaimed by host watchdog if MCP disconnects).
            if ephemeral
                && let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && caps.display_virtual_allowed
            {
                let resp = sess
                    .peer_ext()
                    .call(
                        crate::mcp::peer_ext::McpPeerRequest::CreateEphemeralVirtualDisplay {
                            width,
                            height,
                        },
                        Duration::from_secs(20),
                        &ctx.cancel,
                    )
                    .await?;
                if let crate::mcp::peer_ext::McpPeerResponse::Ok { data } = resp {
                    if let Some(sid) = data.get("screen_id").and_then(Value::as_i64) {
                        sess.created_virtual_screens
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(sid as i32);
                    }
                    ctx.engine
                        .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));
                    return Ok(Some(CallToolResult::json(data)));
                }
            }

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Snapshot, false)
                    .await?;
            let control = sess.stream_control();
            let before_ids: std::collections::HashSet<i32> = control
                .snapshot()
                .screens
                .iter()
                .map(|s| s.id)
                .collect();
            let origin = control
                .snapshot()
                .screens
                .first()
                .map(|s| s.id)
                .ok_or_else(|| anyhow!("尚未收到远端屏幕列表"))?;

            control.apply_display_topology(origin, DisplayTopologyAction::Create { width, height })?;

            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                let snap = control.snapshot();
                if !snap.topology.pending {
                    if snap.topology.error {
                        bail!("创建虚拟屏失败：{}", snap.topology.message);
                    }
                    break;
                }
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("创建虚拟屏已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                }
            }

            let after = control.snapshot();
            let created_ids: Vec<i32> = after
                .screens
                .iter()
                .filter(|s| !before_ids.contains(&s.id))
                .map(|s| s.id)
                .collect();
            sess.created_virtual_screens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(&created_ids);
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));

            Ok(Some(CallToolResult::json(json!({
                "created_screen_ids": created_ids,
                "screens": super::screen::screens_json(&sess),
            }))))
        }
        "display_virtual_remove" => {
            let device_id = req_str(args, "device_id")?;
            let screen_id = opt_i64(args, "screen_id")
                .ok_or_else(|| anyhow!("缺少 screen_id"))? as i32;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            if sess.probe_peer_ext(false, &ctx.cancel).await.is_some()
                && let Ok(crate::mcp::peer_ext::McpPeerResponse::Ok { data }) = sess
                    .peer_ext()
                    .call(
                        crate::mcp::peer_ext::McpPeerRequest::RemoveEphemeralVirtualDisplay {
                            screen_id,
                        },
                        Duration::from_secs(15),
                        &ctx.cancel,
                    )
                    .await
            {
                sess.created_virtual_screens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|id| *id != screen_id);
                ctx.engine
                    .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));
                return Ok(Some(CallToolResult::json(data)));
            }
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Snapshot, false)
                    .await?;
            let control = sess.stream_control();
            control.apply_display_topology(screen_id, DisplayTopologyAction::Remove { screen_id })?;

            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                let snap = control.snapshot();
                if !snap.topology.pending {
                    if snap.topology.error {
                        bail!("删除虚拟屏失败：{}", snap.topology.message);
                    }
                    break;
                }
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("删除虚拟屏已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                }
            }
            sess.created_virtual_screens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id| *id != screen_id);
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));
            Ok(Some(CallToolResult::json(super::screen::screens_json(
                &sess,
            ))))
        }
        "display_super_screen" => {
            let device_id = req_str(args, "device_id")?;
            let action = req_str(args, "action")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Snapshot, false)
                    .await?;
            ensure!(
                !sess.is_assistance,
                "当前会话为远程协助连接，协议与安全边界不开放超级屏模式"
            );
            let control = sess.stream_control();
            let origin = control
                .snapshot()
                .screens
                .first()
                .map(|s| s.id)
                .ok_or_else(|| anyhow!("尚未收到远端屏幕列表"))?;
            let topology_action = match action {
                "enter" => DisplayTopologyAction::Enter {
                    width: opt_u64(args, "width").unwrap_or(1920) as u32,
                    height: opt_u64(args, "height").unwrap_or(1080) as u32,
                    dpi: opt_u64(args, "dpi").unwrap_or(100) as u32,
                },
                "exit" => DisplayTopologyAction::Exit,
                other => bail!("无效超级屏动作 `{other}`"),
            };
            control.apply_display_topology(origin, topology_action)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                let snap = control.snapshot();
                if !snap.topology.pending {
                    if snap.topology.error {
                        bail!("超级屏操作失败：{}", snap.topology.message);
                    }
                    break;
                }
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("超级屏操作已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                }
            }
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/screens"));
            Ok(Some(CallToolResult::json(super::screen::screens_json(
                &sess,
            ))))
        }
        "remote_privacy_screen" => {
            let device_id = req_str(args, "device_id")?;
            let mode = match req_str(args, "mode")? {
                "off" => PrivacyScreenMode::Off,
                "normal" => PrivacyScreenMode::Normal,
                "enhanced" => PrivacyScreenMode::Enhanced,
                other => bail!("无效隐私屏模式 `{other}`"),
            };
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            ensure!(
                !sess.is_assistance,
                "当前会话为远程协助连接，协议与安全边界不开放隐私屏/息屏"
            );
            let control = sess.stream_control();
            control.set_privacy_mode(mode, "mcp")?;
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                let snap = control.snapshot().privacy;
                if snap.pending.is_none() {
                    if let Some(err) = snap.error {
                        bail!("隐私屏切换失败：{err}");
                    }
                    return Ok(Some(CallToolResult::json(json!({
                        "device_id": device_id,
                        "mode": snap.mode.label(),
                        "active": snap.mode.is_active(),
                    }))));
                }
                if Instant::now() >= deadline {
                    bail!("等待远端隐私屏确认超时");
                }
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("隐私屏操作已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
        "remote_system_action" => {
            let device_id = req_str(args, "device_id")?;
            let action = req_str(args, "action")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let control = sess.stream_control();
            // Align with official 4.51 SimpleAction opcodes verified in status.md
            let (code, value) = match action {
                "lock_screen" => (10, None),
                "task_manager" => (2, None),
                "show_desktop" => (3, None),
                "file_explorer" => (13, None),
                "mute_session" => (14, Some(1)),
                "unmute_session" => (14, Some(0)),
                "mute_permanent_on" => (16, Some(1)),
                "mute_permanent_off" => (17, Some(0)),
                "auto_lock_on" => (18, Some(1)),
                "auto_lock_off" => (19, Some(0)),
                other => bail!("未知系统快捷动作 `{other}`"),
            };
            control.send_simple_action(code, value)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "device_id": device_id,
                "action": action,
            }))))
        }
        "annotate_draw" => {
            let device_id = req_str(args, "device_id")?;
            let action = req_str(args, "action")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Snapshot, false)
                    .await?;
            let control = sess.stream_control();
            control.annotation_register(MCP_ANNOTATION_OWNER);

            if action == "off" {
                let _ = control.annotation_clear();
                let _ = control.annotation_toggle(false);
                control.annotation_leave(MCP_ANNOTATION_OWNER);
                return Ok(Some(CallToolResult::json(json!({ "ok": true, "enabled": false }))));
            }

            if !control.annotation_snapshot().enabled {
                control.annotation_toggle(true)?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while !control.annotation_snapshot().enabled && Instant::now() < deadline {
                    control.annotation_tick();
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                ensure!(
                    control.annotation_snapshot().enabled,
                    "远端未开启批注模式（被控端可能处于锁屏或不支持批注）"
                );
            }

            if action == "clear" {
                control.annotation_clear()?;
                control.annotation_tick();
                return Ok(Some(CallToolResult::json(json!({ "ok": true, "cleared": true }))));
            }

            let screen_id = opt_i64(args, "screen_id")
                .map(|v| v as i32)
                .or_else(|| {
                    let s = control.snapshot();
                    s.screens
                        .iter()
                        .find(|sc| sc.primary)
                        .or_else(|| s.screens.first())
                        .map(|sc| sc.id)
                })
                .ok_or_else(|| anyhow!("尚未收到远端屏幕列表"))?;

            let style = Style {
                argb: opt_u64(args, "color_argb").unwrap_or(0xFFFF_3B30) as u32,
                width: opt_f64(args, "line_width").unwrap_or(4.0).clamp(1.0, 24.0) as f32,
            };

            match action {
                "box" => {
                    let x = opt_f64(args, "x").ok_or_else(|| anyhow!("box 需要 x"))? as f32;
                    let y = opt_f64(args, "y").ok_or_else(|| anyhow!("box 需要 y"))? as f32;
                    let w = opt_f64(args, "width").ok_or_else(|| anyhow!("box 需要 width"))? as f32;
                    let h = opt_f64(args, "height").ok_or_else(|| anyhow!("box 需要 height"))? as f32;
                    let x2 = (x + w).clamp(0.0, 1.0);
                    let y2 = (y + h).clamp(0.0, 1.0);
                    let pts = vec![
                        Point { x, y },
                        Point { x: x2, y },
                        Point { x: x2, y: y2 },
                        Point { x, y: y2 },
                        Point { x, y },
                    ];
                    control.annotation_begin(MCP_ANNOTATION_OWNER, screen_id, pts, style)?;
                    control.annotation_finish(MCP_ANNOTATION_OWNER);
                    control.annotation_tick();
                }
                "polyline" => {
                    let raw_pts = args
                        .get("points")
                        .and_then(Value::as_array)
                        .ok_or_else(|| anyhow!("polyline 需要 points 数组"))?;
                    ensure!(raw_pts.len() >= 2, "polyline 至少需要 2 个点");
                    let mut pts = Vec::with_capacity(raw_pts.len());
                    for item in raw_pts {
                        let px = item.get("x").and_then(Value::as_f64).ok_or_else(|| anyhow!("点缺少 x"))? as f32;
                        let py = item.get("y").and_then(Value::as_f64).ok_or_else(|| anyhow!("点缺少 y"))? as f32;
                        pts.push(Point { x: px.clamp(0.0, 1.0), y: py.clamp(0.0, 1.0) });
                    }
                    control.annotation_begin(MCP_ANNOTATION_OWNER, screen_id, pts, style)?;
                    control.annotation_finish(MCP_ANNOTATION_OWNER);
                    control.annotation_tick();
                }
                "laser" => {
                    let x = opt_f64(args, "x").ok_or_else(|| anyhow!("laser 需要 x"))? as f32;
                    let y = opt_f64(args, "y").ok_or_else(|| anyhow!("laser 需要 y"))? as f32;
                    let opts = LaserOptions { tail_ms: 200 };
                    control.annotation_laser_move(
                        MCP_ANNOTATION_OWNER,
                        screen_id,
                        Point { x: x.clamp(0.0, 1.0), y: y.clamp(0.0, 1.0) },
                        style,
                        opts,
                    )?;
                    control.annotation_tick();
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    control.annotation_laser_stop(MCP_ANNOTATION_OWNER);
                    control.annotation_tick();
                }
                other => bail!("未知批注动作 `{other}`"),
            }

            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "action": action,
                "screen_id": screen_id,
            }))))
        }
        _ => Ok(None),
    }
}
