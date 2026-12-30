//! Domain 2: Tiered session lifecycle (`data_only` / `snapshot` / `interactive`),
//! metrics inspection, and GUI viewer popup coordination.

use super::{RegisteredTool, opt_bool, opt_str, req_str};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::input_guard::{is_paused_by_user, request_gui_show_viewer};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use crate::mcp::video_tap::is_gui_viewer_registered;
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "session_open".into(),
                description: "Open or reuse a remote session to a bound device. Defaults to 'data_only' tier (zero remote video encoding overhead; ready for terminal, files, port forwarding, diagnostics). Pass tier='snapshot' or 'interactive' to also prepare video capture. Passing takeover=true requires admin profile.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "tier": { "type": "string", "enum": ["data_only", "snapshot", "interactive"], "default": "data_only" },
                        "takeover": { "type": "boolean", "default": false, "description": "Force take over if another controller is currently connected (requires admin profile)" },
                        "show_gui": { "type": "boolean", "default": false, "description": "When attached to the Control Center GUI, also open the viewer window so the user can watch live" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "session_list".into(),
                description: "List all active MCP remote sessions, their current tier, GUI viewer/supervision status, and uptime.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "session_status".into(),
                description: "Get detailed real-time network, media, protocol, and supervision metrics for an active session (RTT, FPS, codec, route, bitrate, capability flags).".into(),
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
                name: "session_set_tier".into(),
                description: "Upgrade or downgrade an active session tier (e.g. downgrade from 'interactive'/'snapshot' back to 'data_only' to release remote video encoding immediately).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "tier"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "tier": { "type": "string", "enum": ["data_only", "snapshot", "interactive"] }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "session_close".into(),
                description: "Close an active MCP session, automatically releasing held remote inputs, annotations, and video leases. For Remote Assistance sessions, close_gui defaults to true (also closes any open GUI viewer window and disconnects the remote peer). For owned devices, close_gui defaults to false (keeps any user-opened GUI viewer open unless close_gui=true is passed).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "close_gui": {
                            "type": "boolean",
                            "description": "Whether to also close the Control Center GUI viewer window and force-disconnect the underlying remote session (default: true for Remote Assistance, false for owned devices)"
                        }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_show_viewer".into(),
                description: "Ask the running OpenUUYC Control Center GUI to open or focus the live viewer window for a device so the user can visually supervise or take over.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Readonly,
        },
    ]
}

pub fn session_summary_json(sess: &Arc<McpDeviceSession>) -> Value {
    let sc = sess.stream_control().snapshot();
    let native_ext = sess.peer_ext().cached_capabilities();
    json!({
        "device_id": sess.device_id,
        "alias": sess.alias,
        "platform": sess.platform,
        "is_assistance": sess.is_assistance,
        "assist_connect_id": sess.assist_connect_id,
        "tier": sess.current_tier(),
        "uptime_secs": sess.created_at.elapsed().as_secs(),
        "idle_secs": sess.last_activity.lock().unwrap_or_else(|e| e.into_inner()).elapsed().as_secs(),
        "gui_viewer_open": is_gui_viewer_registered(&sess.device_id),
        "paused_by_user": is_paused_by_user(&sess.device_id),
        "pb_connected": sc.pb_connected,
        "screen_count": sc.screens.len(),
        "clipboard_supported": sc.clipboard_supported,
        "openuuyc_native_ext": native_ext,
    })
}

pub fn session_metrics_json(sess: &Arc<McpDeviceSession>) -> Value {
    let perf = sess.performance().snapshot();
    let sc = sess.stream_control().snapshot();
    json!({
        "device_id": sess.device_id,
        "alias": sess.alias,
        "is_assistance": sess.is_assistance,
        "assist_connect_id": sess.assist_connect_id,
        "tier": sess.current_tier(),
        "gui_viewer_open": is_gui_viewer_registered(&sess.device_id),
        "paused_by_user": is_paused_by_user(&sess.device_id),
        "connection": perf.connection,
        "decoder": perf.decoder,
        "video_format": perf.video_format,
        "remote_encoder": perf.remote_encoder,
        "remote_capture": perf.remote_capture,
        "rtt_ms": perf.current_delay_ms,
        "receive_fps": perf.receive_fps,
        "decode_fps": perf.decode_fps,
        "render_fps": perf.render_fps,
        "bitrate_mbps": perf.bitrate_mbps,
        "packet_loss_pct": perf.packet_loss_percent,
        "protocol_ready": sc.ready,
        "waiting_for": sc.waiting_for,
        "remote_mute_system": sc.remote_mute_system,
        "remote_auto_lock": sc.remote_auto_lock,
        "privacy_mode": sc.privacy.mode.label(),
        "screen_count": sc.screens.len(),
    })
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "session_open" => {
            let device_id = req_str(args, "device_id")?;
            let tier = match opt_str(args, "tier") {
                Some(t) => SessionTier::parse(t)?,
                None => SessionTier::DataOnly,
            };
            let takeover = opt_bool(args, "takeover").unwrap_or(false);
            if takeover {
                ctx.policy
                    .check_profile(PermissionProfile::Admin, "session_open(takeover)")?;
            }
            ctx.report_progress(0.2, Some(1.0), format!("正在建立到 `{device_id}` 的会话…"));
            // Need Arc<McpEngine> — retrieve via engine helper or direct methods
            let sess = open_via_context(ctx, device_id, tier, takeover).await?;
            if opt_bool(args, "show_gui").unwrap_or(false) && ctx.engine.is_gui_hosted() {
                request_gui_show_viewer(device_id);
            }
            ctx.report_progress(1.0, Some(1.0), "会话已就绪");
            Ok(Some(CallToolResult::json(session_summary_json(&sess))))
        }
        "session_list" => {
            let list: Vec<Value> = ctx
                .engine
                .list_sessions()
                .await
                .iter()
                .map(session_summary_json)
                .collect();
            Ok(Some(CallToolResult::json(json!({
                "sessions": list,
                "count": list.len(),
            }))))
        }
        "session_status" => {
            let device_id = req_str(args, "device_id")?;
            let sess = ctx
                .engine
                .get_session(device_id)
                .await
                .ok_or_else(|| anyhow::anyhow!("设备 `{device_id}` 尚未打开会话"))?;
            Ok(Some(CallToolResult::json(session_metrics_json(&sess))))
        }
        "session_set_tier" => {
            let device_id = req_str(args, "device_id")?;
            let tier = SessionTier::parse(req_str(args, "tier")?)?;
            let sess = ctx
                .engine
                .get_session(device_id)
                .await
                .ok_or_else(|| anyhow::anyhow!("设备 `{device_id}` 尚未打开会话"))?;
            match tier {
                SessionTier::DataOnly => {
                    sess.input_ledger.release_all(&sess.stream_control());
                    sess.release_headless_video().await;
                }
                SessionTier::Snapshot | SessionTier::Interactive => {
                    ctx.engine
                        .ensure_video_ready(&sess, tier, &ctx.cancel)
                        .await?;
                }
            }
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/metrics"));
            Ok(Some(CallToolResult::json(session_summary_json(&sess))))
        }
        "session_close" => {
            let device_id = req_str(args, "device_id")?;
            let close_gui = opt_bool(args, "close_gui");
            let outcome = ctx.engine.close_session(device_id, close_gui).await?;
            let mut body = json!({
                "device_id": device_id,
                "closed": outcome.closed,
                "is_assistance": outcome.is_assistance,
                "gui_viewer_closed": outcome.gui_viewer_closed,
                "gui_viewer_still_open": outcome.gui_viewer_still_open,
                "remote_disconnected": outcome.remote_disconnected,
            });
            if outcome.gui_viewer_still_open {
                body["note"] = json!(
                    "MCP 会话租约已释放，但控制中心观看窗口仍处于打开状态，底层远控连接保持活跃；如需连同观看窗口一起彻底断开，请调用 session_close(..., close_gui=true)"
                );
            }
            Ok(Some(CallToolResult::json(body)))
        }
        "ui_show_viewer" => {
            let device_id = req_str(args, "device_id")?;
            if !ctx.engine.is_gui_hosted() {
                return Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "requested": false,
                    "reason": "当前 MCP 运行在纯独立无头（standalone）模式，未挂载到控制中心 GUI",
                }))));
            }
            request_gui_show_viewer(device_id);
            Ok(Some(CallToolResult::json(json!({
                "device_id": device_id,
                "requested": true,
                "message": "已通知控制中心打开/聚焦该设备的观看窗口",
            }))))
        }
        _ => Ok(None),
    }
}

/// Shared helper used by all tool domains to lazily open/reuse a device session.
pub(crate) async fn open_via_context(
    ctx: &ToolContext<'_>,
    device_id: &str,
    tier: SessionTier,
    force_takeover: bool,
) -> Result<Arc<McpDeviceSession>> {
    ctx.engine
        .ensure_session_ref(device_id, tier, force_takeover, &ctx.cancel)
        .await
}
