//! Domain 8: Remote Display Mode/DPI, Virtual Displays, Super Screen,
//! Privacy Screen / Monitor Off, Remote System Actions, and Visual Annotations.

use super::{opt_bool, opt_f64, opt_i64, opt_u64, req_str};
use crate::features::stream_control::annotation::{LaserOptions, Point, Style};
use crate::features::stream_control::{
    DisplayChangeRequest, DisplayResolution, DisplayTopologyAction, PrivacyScreenMode,
    RemoteDisplayMode,
};
use crate::mcp::engine::{SessionTier, ToolContext};
use crate::mcp::protocol::CallToolResult;
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MCP_ANNOTATION_OWNER: u64 = 0x4D43_505F_414E_4E4F; // "MCP_ANNO"

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "display_set_mode" => {
            let device_id = req_str(args, "device_id")?;
            let screen_id =
                opt_i64(args, "screen_id").ok_or_else(|| anyhow!("缺少 screen_id"))? as i32;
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
            let before_ids: std::collections::HashSet<i32> =
                control.snapshot().screens.iter().map(|s| s.id).collect();
            let origin = control
                .snapshot()
                .screens
                .first()
                .map(|s| s.id)
                .ok_or_else(|| anyhow!("尚未收到远端屏幕列表"))?;

            control
                .apply_display_topology(origin, DisplayTopologyAction::Create { width, height })?;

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
            let screen_id =
                opt_i64(args, "screen_id").ok_or_else(|| anyhow!("缺少 screen_id"))? as i32;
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
            control
                .apply_display_topology(screen_id, DisplayTopologyAction::Remove { screen_id })?;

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
            let (code, value) = system_action_opcode(action)?;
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
                return Ok(Some(CallToolResult::json(
                    json!({ "ok": true, "enabled": false }),
                )));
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
                return Ok(Some(CallToolResult::json(
                    json!({ "ok": true, "cleared": true }),
                )));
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
                    let h =
                        opt_f64(args, "height").ok_or_else(|| anyhow!("box 需要 height"))? as f32;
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
                        let px = item
                            .get("x")
                            .and_then(Value::as_f64)
                            .ok_or_else(|| anyhow!("点缺少 x"))?
                            as f32;
                        let py = item
                            .get("y")
                            .and_then(Value::as_f64)
                            .ok_or_else(|| anyhow!("点缺少 y"))?
                            as f32;
                        pts.push(Point {
                            x: px.clamp(0.0, 1.0),
                            y: py.clamp(0.0, 1.0),
                        });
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
                        Point {
                            x: x.clamp(0.0, 1.0),
                            y: y.clamp(0.0, 1.0),
                        },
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

/// Official 4.51 `gv_pb.SimpleAction.ActionType` enum values:
/// 2=SHOW_DESKTOP, 3=SHOW_WINDOWS (Task View), 10=LOCK_SYSTEM,
/// 13=SHOW_TASKMGR, 14=MUTE_SYSTEM, 16=MUTE_RESTORE,
/// 17=MUTE_PERMANENT, 18=MUTE_TEMPORARY, 19=SET_AUTO_LOCK (2=on, 1=off).
fn system_action_opcode(action: &str) -> Result<(i32, Option<u32>)> {
    Ok(match action {
        "show_desktop" => (2, None),
        "task_view" | "show_windows" => (3, None),
        "lock_screen" => (10, None),
        "task_manager" => (13, None),
        "mute_session" => (14, None),
        "unmute_session" => (16, None),
        "mute_permanent_on" => (17, None),
        "mute_permanent_off" => (18, None),
        "auto_lock_on" => (19, Some(2)),
        "auto_lock_off" => (19, Some(1)),
        other => bail!("未知系统快捷动作 `{other}`"),
    })
}

#[cfg(test)]
mod tests {
    use super::system_action_opcode;

    #[test]
    fn remote_system_action_opcodes_match_official_enum() {
        assert_eq!(system_action_opcode("show_desktop").unwrap(), (2, None));
        assert_eq!(system_action_opcode("task_view").unwrap(), (3, None));
        assert_eq!(system_action_opcode("show_windows").unwrap(), (3, None));
        assert_eq!(system_action_opcode("lock_screen").unwrap(), (10, None));
        assert_eq!(system_action_opcode("task_manager").unwrap(), (13, None));
        assert_eq!(system_action_opcode("mute_session").unwrap(), (14, None));
        assert_eq!(system_action_opcode("unmute_session").unwrap(), (16, None));
        assert_eq!(
            system_action_opcode("mute_permanent_on").unwrap(),
            (17, None)
        );
        assert_eq!(
            system_action_opcode("mute_permanent_off").unwrap(),
            (18, None)
        );
        assert_eq!(system_action_opcode("auto_lock_on").unwrap(), (19, Some(2)));
        assert_eq!(
            system_action_opcode("auto_lock_off").unwrap(),
            (19, Some(1))
        );
        assert!(system_action_opcode("file_explorer").is_err());
    }
}
