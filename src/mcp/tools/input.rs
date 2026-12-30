//! Domain 7: Precision Keyboard, Mouse, Native Touch, and Clipboard Control.
//!
//! All coordinates support both normalized `[0..1]` (default) and logical `pixels` bound to
//! an explicit `screen_id`. Every held key/button is tracked in `HeldInputLedger` and
//! automatically released on error, user GUI takeover, or disconnect.

use super::{RegisteredTool, opt_bool, opt_f64, opt_i64, opt_str, opt_u64, req_str};
use crate::features::remote_input::TouchPoint;
use crate::mcp::engine::{SessionTier, ToolContext};
use crate::mcp::input_guard::{
    get_local_clipboard_text, parse_key_name, parse_mouse_button, resolve_screen_coords,
    set_local_clipboard_text,
};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_mouse_move".into(),
                description: "Move the remote cursor to an absolute position on the specified screen_id (normalized [0..1] or logical pixels).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "x", "y"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" },
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "coord_mode": { "type": "string", "enum": ["normalized", "pixels"], "default": "normalized" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_mouse_click".into(),
                description: "Click (single/double/triple) at a screen coordinate using left/right/middle/x1/x2 mouse button.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "x", "y"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" },
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "coord_mode": { "type": "string", "enum": ["normalized", "pixels"], "default": "normalized" },
                        "button": { "type": "string", "enum": ["left", "right", "middle", "x1", "x2"], "default": "left" },
                        "count": { "type": "integer", "minimum": 1, "maximum": 3, "default": 1 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_mouse_drag".into(),
                description: "Smoothly drag from (from_x, from_y) to (to_x, to_y) on a screen while holding a mouse button, releasing automatically on completion or error.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "from_x", "from_y", "to_x", "to_y"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" },
                        "from_x": { "type": "number" },
                        "from_y": { "type": "number" },
                        "to_x": { "type": "number" },
                        "to_y": { "type": "number" },
                        "coord_mode": { "type": "string", "enum": ["normalized", "pixels"], "default": "normalized" },
                        "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                        "steps": { "type": "integer", "minimum": 2, "maximum": 60, "default": 16 },
                        "duration_ms": { "type": "integer", "minimum": 40, "maximum": 5000, "default": 280 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_mouse_scroll".into(),
                description: "Send vertical or horizontal mouse wheel scroll (positive delta scrolls up/right, negative scrolls down/left; 120 = one notch). Optionally moves to (x, y) first.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "delta"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "delta": { "type": "integer", "description": "Wheel delta (e.g. -360 to scroll down 3 notches, 360 to scroll up)" },
                        "horizontal": { "type": "boolean", "default": false },
                        "screen_id": { "type": "integer" },
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "coord_mode": { "type": "string", "enum": ["normalized", "pixels"], "default": "normalized" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_mouse_relative".into(),
                description: "Send raw relative mouse motion (dx, dy) for 3D viewports or games.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "dx", "dy"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "dx": { "type": "integer" },
                        "dy": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_key_press".into(),
                description: "Press and release a single key or shortcut chord (e.g. ['Ctrl', 'c'], ['Alt', 'Tab'], ['Win', 'r'], ['Enter']). Automatically maps keys for Windows, Linux, and macOS peers.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "keys"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "keys": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "Ordered key names to press together and release in reverse (e.g. ['Ctrl', 'Shift', 'Esc'])"
                        }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_key_state".into(),
                description: "Explicitly press down or release a single key (tracked in the held-key ledger and auto-released on disconnect).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "key", "down"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "key": { "type": "string" },
                        "down": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_type_text".into(),
                description: "Type arbitrary UTF-8 text into the focused remote window. Uses direct keystrokes for short ASCII text and clipboard-paste for CJK/Unicode or long blocks.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "text"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "text": { "type": "string" },
                        "prefer_clipboard": { "type": "boolean", "default": false },
                        "press_enter": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_touch".into(),
                description: "Send a native touch gesture (tap or swipe) in normalized [0..1] screen coordinates.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "gesture", "x", "y"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "gesture": { "type": "string", "enum": ["tap", "swipe"] },
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "to_x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "to_y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "duration_ms": { "type": "integer", "minimum": 30, "maximum": 3000, "default": 220 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "input_release_all".into(),
                description: "Immediately release all keyboard keys, mouse buttons, and touch points held by MCP on the remote device.".into(),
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
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "clipboard_get".into(),
                description: "Enable clipboard synchronization on the active device session and read the synced plain-text clipboard content.".into(),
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
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "clipboard_set".into(),
                description: "Write plain text to the synced clipboard so it becomes immediately available on the remote device.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "text"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "text": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "clipboard_send_files".into(),
                description: "Send one or more local files to the remote device via the clipboard/drag-drop file channel (works on both owned devices and Remote Assistance sessions when clipboard file copy is enabled on the peer).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "paths"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "paths": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "Local absolute file paths to send"
                        },
                        "screen_id": { "type": "integer", "description": "Optional target screen_id for drop point" },
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.5, "description": "Normalized drop X coordinate (used when falling back to official file drop)" },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.5, "description": "Normalized drop Y coordinate" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
    ]
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "input_mouse_move" => {
            let device_id = req_str(args, "device_id")?;
            let x = opt_f64(args, "x").ok_or_else(|| anyhow!("缺少 x 坐标"))?;
            let y = opt_f64(args, "y").ok_or_else(|| anyhow!("缺少 y 坐标"))?;
            let coord_mode = opt_str(args, "coord_mode").unwrap_or("normalized");
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            let (sid, nx, ny) = resolve_screen_coords(&control, screen_id, x, y, coord_mode)?;
            sess.input_ledger
                .mouse_move_abs(device_id, &control, sid, nx, ny)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "screen_id": sid, "x": nx, "y": ny
            }))))
        }
        "input_mouse_click" => {
            let device_id = req_str(args, "device_id")?;
            let x = opt_f64(args, "x").ok_or_else(|| anyhow!("缺少 x 坐标"))?;
            let y = opt_f64(args, "y").ok_or_else(|| anyhow!("缺少 y 坐标"))?;
            let coord_mode = opt_str(args, "coord_mode").unwrap_or("normalized");
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let button = parse_mouse_button(opt_str(args, "button").unwrap_or("left"))?;
            let count = opt_u64(args, "count").unwrap_or(1).clamp(1, 3) as u8;

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            let (sid, nx, ny) = resolve_screen_coords(&control, screen_id, x, y, coord_mode)?;
            sess.input_ledger
                .click(device_id, &control, sid, nx, ny, button, count)
                .await?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "screen_id": sid, "x": nx, "y": ny, "count": count
            }))))
        }
        "input_mouse_drag" => {
            let device_id = req_str(args, "device_id")?;
            let fx = opt_f64(args, "from_x").ok_or_else(|| anyhow!("缺少 from_x"))?;
            let fy = opt_f64(args, "from_y").ok_or_else(|| anyhow!("缺少 from_y"))?;
            let tx = opt_f64(args, "to_x").ok_or_else(|| anyhow!("缺少 to_x"))?;
            let ty = opt_f64(args, "to_y").ok_or_else(|| anyhow!("缺少 to_y"))?;
            let coord_mode = opt_str(args, "coord_mode").unwrap_or("normalized");
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let button = parse_mouse_button(opt_str(args, "button").unwrap_or("left"))?;
            let steps = opt_u64(args, "steps").unwrap_or(16).clamp(2, 60) as u8;
            let duration_ms = opt_u64(args, "duration_ms").unwrap_or(280);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            let (sid, nfx, nfy) = resolve_screen_coords(&control, screen_id, fx, fy, coord_mode)?;
            let (_, ntx, nty) = resolve_screen_coords(&control, Some(sid), tx, ty, coord_mode)?;
            sess.input_ledger
                .drag(
                    device_id,
                    &control,
                    sid,
                    (nfx, nfy),
                    (ntx, nty),
                    button,
                    steps,
                    duration_ms,
                )
                .await?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "screen_id": sid, "from": [nfx, nfy], "to": [ntx, nty]
            }))))
        }
        "input_mouse_scroll" => {
            let device_id = req_str(args, "device_id")?;
            let delta = opt_i64(args, "delta").ok_or_else(|| anyhow!("缺少 delta"))? as i32;
            let horizontal = opt_bool(args, "horizontal").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            if let (Some(x), Some(y)) = (opt_f64(args, "x"), opt_f64(args, "y")) {
                let coord_mode = opt_str(args, "coord_mode").unwrap_or("normalized");
                let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
                let (sid, nx, ny) = resolve_screen_coords(&control, screen_id, x, y, coord_mode)?;
                sess.input_ledger
                    .mouse_move_abs(device_id, &control, sid, nx, ny)?;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            sess.input_ledger
                .mouse_wheel(device_id, &control, delta, horizontal)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "delta": delta, "horizontal": horizontal
            }))))
        }
        "input_mouse_relative" => {
            let device_id = req_str(args, "device_id")?;
            let dx = opt_i64(args, "dx").ok_or_else(|| anyhow!("缺少 dx"))? as i32;
            let dy = opt_i64(args, "dy").ok_or_else(|| anyhow!("缺少 dy"))? as i32;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            sess.input_ledger
                .mouse_move_rel(device_id, &control, dx, dy)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "dx": dx, "dy": dy
            }))))
        }
        "input_key_press" => {
            let device_id = req_str(args, "device_id")?;
            let key_names = args
                .get("keys")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("缺少 keys 数组"))?;
            let mut vks = Vec::with_capacity(key_names.len());
            for item in key_names {
                let k = item
                    .as_str()
                    .ok_or_else(|| anyhow!("keys 数组元素必须为字符串"))?;
                vks.push(parse_key_name(k)?);
            }
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            sess.input_ledger
                .press_combo(device_id, &control, &vks)
                .await?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "vks": vks
            }))))
        }
        "input_key_state" => {
            let device_id = req_str(args, "device_id")?;
            let key = req_str(args, "key")?;
            let down = opt_bool(args, "down").ok_or_else(|| anyhow!("缺少 down 参数"))?;
            let vk = parse_key_name(key)?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            sess.input_ledger.key_edge(device_id, &control, vk, down)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "key": key, "vk": vk, "down": down
            }))))
        }
        "input_type_text" => {
            let device_id = req_str(args, "device_id")?;
            let text = req_str(args, "text")?;
            let prefer_clipboard = opt_bool(args, "prefer_clipboard").unwrap_or(false);
            let press_enter = opt_bool(args, "press_enter").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();

            // When clipboard paste is needed on an OpenUUYC peer, write directly to the remote
            // clipboard via OUMCP01 so the local controller's Windows clipboard stays untouched!
            let needs_clipboard = prefer_clipboard || !text.is_ascii() || text.len() > 64;
            let method = if needs_clipboard
                && let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && caps.clipboard_allowed
                && sess
                    .peer_ext()
                    .call(
                        crate::mcp::peer_ext::McpPeerRequest::ClipboardSet {
                            text: text.to_owned(),
                        },
                        Duration::from_secs(8),
                        &ctx.cancel,
                    )
                    .await
                    .is_ok()
            {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let paste_combo: &[u16] = if sess.platform == 2 {
                    &[0x5B, 0x56]
                } else {
                    &[0xA2, 0x56]
                };
                sess.input_ledger
                    .press_combo(device_id, &control, paste_combo)
                    .await?;
                "openuuyc_native_clipboard_paste"
            } else {
                sess.input_ledger
                    .type_text(device_id, &control, text, prefer_clipboard, sess.platform)
                    .await?
            };
            if press_enter {
                tokio::time::sleep(Duration::from_millis(25)).await;
                sess.input_ledger
                    .press_combo(device_id, &control, &[0x0D])
                    .await?;
            }
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "method": method, "chars": text.chars().count(), "press_enter": press_enter
            }))))
        }
        "input_touch" => {
            let device_id = req_str(args, "device_id")?;
            let gesture = req_str(args, "gesture")?;
            let x = opt_f64(args, "x").ok_or_else(|| anyhow!("缺少 x"))? as f32;
            let y = opt_f64(args, "y").ok_or_else(|| anyhow!("缺少 y"))? as f32;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            let make_pt = |px: f32, py: f32| TouchPoint {
                id: 1,
                x: px.clamp(0.0, 1.0),
                y: py.clamp(0.0, 1.0),
                radius_x: 4.0,
                radius_y: 4.0,
                angle: 0.0,
                pressure: 0.8,
            };
            match gesture {
                "tap" => {
                    sess.input_ledger
                        .touch(device_id, &control, 1, vec![make_pt(x, y)])?;
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    sess.input_ledger
                        .touch(device_id, &control, 3, vec![make_pt(x, y)])?;
                }
                "swipe" => {
                    let tx = opt_f64(args, "to_x").ok_or_else(|| anyhow!("swipe 需要 to_x"))? as f32;
                    let ty = opt_f64(args, "to_y").ok_or_else(|| anyhow!("swipe 需要 to_y"))? as f32;
                    let duration_ms = opt_u64(args, "duration_ms").unwrap_or(220).clamp(30, 3000);
                    let steps = 12usize;
                    sess.input_ledger
                        .touch(device_id, &control, 1, vec![make_pt(x, y)])?;
                    for i in 1..=steps {
                        tokio::time::sleep(Duration::from_millis(duration_ms / steps as u64)).await;
                        let t = i as f32 / steps as f32;
                        let px = x + (tx - x) * t;
                        let py = y + (ty - y) * t;
                        sess.input_ledger
                            .touch(device_id, &control, 2, vec![make_pt(px, py)])?;
                    }
                    sess.input_ledger
                        .touch(device_id, &control, 3, vec![make_pt(tx, ty)])?;
                }
                other => bail!("未知触摸手势 `{other}`"),
            }
            Ok(Some(CallToolResult::json(json!({
                "ok": true, "gesture": gesture
            }))))
        }
        "input_release_all" => {
            let device_id = req_str(args, "device_id")?;
            if let Some(sess) = ctx.engine.get_session(device_id).await {
                sess.input_ledger.release_all(&sess.stream_control());
            }
            Ok(Some(CallToolResult::json(json!({ "ok": true }))))
        }
        "clipboard_get" => {
            let device_id = req_str(args, "device_id")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            if let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && caps.clipboard_allowed
            {
                match sess
                    .peer_ext()
                    .call(
                        crate::mcp::peer_ext::McpPeerRequest::ClipboardGet,
                        Duration::from_secs(10),
                        &ctx.cancel,
                    )
                    .await
                {
                    Ok(crate::mcp::peer_ext::McpPeerResponse::ClipboardText { text, length }) => {
                        return Ok(Some(CallToolResult::json(json!({
                            "text": text,
                            "length": length,
                            "source": "openuuyc_native_clipboard",
                            "local_clipboard_untouched": true,
                        }))));
                    }
                    Err(err) if err.to_string().contains("CLIPBOARD_FAILED") || err.to_string().contains("CLIPBOARD_DISABLED") => {
                        return Err(err);
                    }
                    Err(err) => {
                        tracing::debug!(%err, "OUMCP01 native clipboard_get unavailable, falling back to official sync");
                    }
                    _ => {}
                }
            }
            let control = sess.stream_control();
            ensure!(
                control.snapshot().clipboard_supported,
                "对端不支持剪贴板同步"
            );
            sess.input_ledger
                .ensure_control_active(device_id, &control, false)?;
            let _ = control.set_clipboard_enabled(true);
            tokio::time::sleep(Duration::from_millis(120)).await;
            let text = get_local_clipboard_text()?;
            Ok(Some(CallToolResult::json(json!({
                "text": text,
                "length": text.chars().count(),
            }))))
        }
        "clipboard_set" => {
            let device_id = req_str(args, "device_id")?;
            let text = req_str(args, "text")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            if let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && caps.clipboard_allowed
            {
                match sess
                    .peer_ext()
                    .call(
                        crate::mcp::peer_ext::McpPeerRequest::ClipboardSet {
                            text: text.to_owned(),
                        },
                        Duration::from_secs(10),
                        &ctx.cancel,
                    )
                    .await
                {
                    Ok(crate::mcp::peer_ext::McpPeerResponse::Ok { .. }) => {
                        return Ok(Some(CallToolResult::json(json!({
                            "ok": true,
                            "length": text.chars().count(),
                            "source": "openuuyc_native_clipboard",
                            "local_clipboard_untouched": true,
                        }))));
                    }
                    Err(err) if err.to_string().contains("CLIPBOARD_FAILED") || err.to_string().contains("CLIPBOARD_DISABLED") => {
                        return Err(err);
                    }
                    Err(err) => {
                        tracing::debug!(%err, "OUMCP01 native clipboard_set unavailable, falling back to official sync");
                    }
                    _ => {}
                }
            }
            let control = sess.stream_control();
            ensure!(
                control.snapshot().clipboard_supported,
                "对端不支持剪贴板同步"
            );
            sess.input_ledger
                .ensure_control_active(device_id, &control, false)?;
            let _ = control.set_clipboard_enabled(true);
            set_local_clipboard_text(text)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "length": text.chars().count(),
            }))))
        }
        "clipboard_send_files" => {
            let device_id = req_str(args, "device_id")?;
            let raw_paths = args
                .get("paths")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("缺少 paths 文件路径数组"))?;
            ensure!(!raw_paths.is_empty(), "paths 不能为空");
            let mut paths = Vec::with_capacity(raw_paths.len());
            for item in raw_paths {
                let p = item
                    .as_str()
                    .ok_or_else(|| anyhow!("paths 元素必须为字符串"))?;
                let pb = std::path::PathBuf::from(p);
                ensure!(pb.exists(), "本地文件不存在：{p}");
                paths.push(pb);
            }

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            sess.input_ledger
                .ensure_control_active(device_id, &control, false)?;
            let _ = control.set_clipboard_enabled(true);
            control.set_clipboard_files(true);
            tokio::time::sleep(Duration::from_millis(120)).await;

            ensure!(
                control.official_file_drop_available(),
                "对端当前未开放剪贴板文件复制/拖放（请确认对端已开启剪贴板与文件复制开关）"
            );

            let x = opt_f64(args, "x").unwrap_or(0.5).clamp(0.0, 1.0);
            let y = opt_f64(args, "y").unwrap_or(0.5).clamp(0.0, 1.0);
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let (sid, nx, ny) = resolve_screen_coords(&control, screen_id, x, y, "normalized")?;
            let drop_point = crate::protocol::drag_drop::Point {
                screen: sid,
                x: nx,
                y: ny,
            };
            let _submission = control.drop_files(paths.clone(), drop_point)?;
            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "submitted_count": paths.len(),
                "screen_id": sid,
                "drop_point": [nx, ny],
                "message": "已通过文件拖放/剪贴板通道向对端提交文件",
            }))))
        }
        _ => Ok(None),
    }
}
