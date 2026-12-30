//! Domain 10: OpenUUYC <-> OpenUUYC native `OUMCP01` tools:
//! - Windows UI Automation (window listing/focus, structured control tree, semantic invoke)
//! - Lightweight remote UTF-8 file read/write/search/stat RPC
//! - Zero-shell structured system snapshot & OpenUUYC host health / remote upgrade

use super::{RegisteredTool, opt_bool, opt_i64, opt_str, opt_u64, req_str};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::peer_ext::protocol::CropRegion;
use crate::mcp::peer_ext::{McpPeerRequest, McpPeerResponse};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_list_windows".into(),
                description: "List visible top-level windows on an OpenUUYC Windows peer (HWND, title, process, PID, screen_id, pixel & normalized bounds, foreground/minimized/maximized). Respects Sensitive Window Protection. Requires both sides to run OpenUUYC.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "include_minimized": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_focus_window".into(),
                description: "Focus, restore, minimize, maximize, or close a remote window by HWND on an OpenUUYC Windows peer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "hwnd", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "hwnd": { "type": "integer", "description": "Window HWND from ui_list_windows" },
                        "action": { "type": "string", "enum": ["focus", "restore", "minimize", "maximize", "close"] }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_inspect_tree".into(),
                description: "Inspect the Windows UI Automation (UIA) structured control tree of the foreground or specified HWND window on an OpenUUYC peer. Automatically wakes Chromium/Electron accessibility trees and folds unnamed layout wrapper Panes/Groups so deep DOM apps stay compact. Returns element_id, control_type, name, automation_id, value (passwords redacted), supported patterns, and exact normalized coordinates.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "hwnd": { "type": "integer", "description": "Optional target HWND; defaults to foreground window" },
                        "max_depth": { "type": "integer", "minimum": 1, "maximum": 16, "default": 8 },
                        "max_nodes": { "type": "integer", "minimum": 10, "maximum": 400, "default": 160 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_find_elements".into(),
                description: "Fast UIA descendant search (`FindAllBuildCache`) across the entire target window on an OpenUUYC Windows peer. Penetrates deep Chromium/Electron/WinUI wrapper shells in one call, filtering by text query, control_type, or interactive_only, and returns clickable element_ids (`f1`, `f2`, ...), supported patterns, and exact screen-normalized coordinates.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "hwnd": { "type": "integer", "description": "Optional target HWND; defaults to foreground window" },
                        "query": { "type": "string", "description": "Case-insensitive substring match against Name, Value, or AutomationId" },
                        "control_type": { "type": "string", "description": "Optional control type filter such as Button, Edit, ListItem, TabItem, MenuItem, CheckBox, Hyperlink" },
                        "interactive_only": { "type": "boolean", "default": false, "description": "Only return interactive controls or elements exposing action patterns" },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 300, "default": 80 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_ocr".into(),
                description: "Run Windows 10/11 native OCR (`Windows.Media.Ocr`) directly on the remote OpenUUYC peer for a window (hwnd) or screen/region, returning structured text lines and exact screen-normalized bounding boxes with ZERO screenshot image transfer. Ideal for custom-drawn/GPU/canvas apps (egui, games, Electron canvases) where UIA has no controls. Respects Sensitive Window Protection.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "hwnd": { "type": "integer", "description": "Optional target window HWND; captures full screen if omitted" },
                        "screen_id": { "type": "integer", "description": "Optional screen_id when hwnd is omitted" },
                        "region": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "width": { "type": "number", "minimum": 0.01, "maximum": 1.0 },
                                "height": { "type": "number", "minimum": 0.01, "maximum": 1.0 }
                            },
                            "required": ["x", "y", "width", "height"]
                        },
                        "query": { "type": "string", "description": "Optional case-insensitive substring filter; narrows norm_center to the matched words on the line" },
                        "language": { "type": "string", "description": "Optional BCP-47 OCR language tag (e.g. 'zh-Hans-CN', 'en-US'); defaults to remote user profile language" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_click_text".into(),
                description: "One-step structured locator + click on an OpenUUYC Windows peer: searches for visible text via UIA (`ui_find_elements`) first and automatically falls back to host-side Windows OCR (`ui_ocr`) for custom-drawn/Electron/canvas apps, then clicks (or invokes) the matched target without transferring any screenshot.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "text"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "text": { "type": "string", "description": "Visible label or substring to locate and click" },
                        "hwnd": { "type": "integer", "description": "Optional target window HWND (recommended for higher accuracy & speed)" },
                        "screen_id": { "type": "integer", "description": "Optional screen_id when hwnd is omitted" },
                        "region": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "width": { "type": "number", "minimum": 0.01, "maximum": 1.0 },
                                "height": { "type": "number", "minimum": 0.01, "maximum": 1.0 }
                            },
                            "required": ["x", "y", "width", "height"]
                        },
                        "control_type": { "type": "string", "description": "Optional UIA control_type filter (e.g. Button, ListItem, TabItem)" },
                        "index": { "type": "integer", "minimum": 0, "default": 0, "description": "0-based match index when multiple items match" },
                        "button": { "type": "string", "enum": ["left", "right"], "default": "left" },
                        "count": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1 },
                        "prefer_uia": { "type": "boolean", "default": true, "description": "Try UIA first before falling back to native OCR" },
                        "prefer_pattern": { "type": "boolean", "default": false, "description": "When true and matched via UIA with left single-click, invoke UIA default pattern instead of mouse clicking norm_center" },
                        "focus_window": { "type": "boolean", "default": true, "description": "Focus/restore hwnd before clicking" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "ui_invoke".into(),
                description: "Semantically invoke, select, toggle, expand, collapse, scroll, focus, or set text value on a UIA element returned by ui_find_elements or ui_inspect_tree on an OpenUUYC Windows peer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "element_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "element_id": { "type": "string", "description": "Element ID (e.g. 'f1' from ui_find_elements or 'e12' from ui_inspect_tree)" },
                        "action": { "type": "string", "enum": ["default", "invoke", "select", "toggle", "expand", "collapse", "scroll_into_view", "set_value", "focus"] },
                        "value": { "type": "string", "description": "Text value when action='set_value'" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_read_text".into(),
                description: "Directly read a UTF-8 text file (or line range / tail lines) on an OpenUUYC peer without downloading to local disk. Returns content, total lines/bytes, and SHA256. Requires file permission on the remote host.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "path"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1, "description": "1-based start line (ignored when tail_lines is set)" },
                        "max_lines": { "type": "integer", "minimum": 1, "maximum": 20000, "default": 500 },
                        "tail_lines": { "type": "integer", "minimum": 1, "maximum": 20000, "description": "Read the last N lines (ideal for log tailing)" },
                        "max_bytes": { "type": "integer", "minimum": 1024, "maximum": 4194304, "default": 524288 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_write_text".into(),
                description: "Atomically write or append UTF-8 text to a file on an OpenUUYC peer without local temp staging. Requires file permission on the remote host.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "path", "content"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "append": { "type": "boolean", "default": false },
                        "create_dirs": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_search".into(),
                description: "Search files by filename glob and/or regex line content directly on an OpenUUYC peer (skips .git/node_modules and binary files).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "root"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "root": { "type": "string", "description": "Root directory to search" },
                        "name_pattern": { "type": "string", "description": "Optional case-insensitive filename glob (e.g. '*.toml', '*log*')" },
                        "content_regex": { "type": "string", "description": "Optional Rust regex to match lines inside text files" },
                        "max_depth": { "type": "integer", "minimum": 1, "maximum": 16, "default": 6 },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "fs_stat".into(),
                description: "Get file/directory metadata (existence, size, readonly, mtime) and optional SHA256 checksum on an OpenUUYC peer.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "path"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "path": { "type": "string" },
                        "compute_sha256": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "remote_system_snapshot".into(),
                description: "Collect a fast, zero-shell structured system snapshot from an OpenUUYC Windows peer: hostname, uptime, CPU count, memory, disks, screens, optional process list, listening TCP ports, and OpenUUYC host/driver health.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "include_processes": { "type": "boolean", "default": true },
                        "include_ports": { "type": "boolean", "default": true }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "remote_openuuyc_info".into(),
                description: "Inspect the remote OpenUUYC peer's exact version, resident service status, virtual display driver status, GPU adapters, active permission flags, and negotiated OUMCP01 capabilities.".into(),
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
                name: "remote_openuuyc_upgrade".into(),
                description: "Trigger a remote upgrade request on a bound Windows device (requires admin profile; owned devices only).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "immediate": { "type": "boolean", "default": true, "description": "Install immediately (true) or prepare for later (false)" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Admin,
        },
    ]
}

fn parse_crop_region(args: &Value) -> Option<CropRegion> {
    let r = args.get("region")?.as_object()?;
    Some(CropRegion {
        x: r.get("x")?.as_f64()?,
        y: r.get("y")?.as_f64()?,
        width: r.get("width")?.as_f64()?,
        height: r.get("height")?.as_f64()?,
    })
}

async fn require_peer_ext(
    ctx: &ToolContext<'_>,
    sess: &Arc<McpDeviceSession>,
    refresh: bool,
) -> Result<crate::mcp::peer_ext::HostCapabilities> {
    sess.probe_peer_ext(refresh, &ctx.cancel)
        .await
        .ok_or_else(|| {
            anyhow!(
                "对端设备 `{}` 不是支持 OUMCP01 扩展的 OpenUUYC 被控端（可能为官方 UU 客户端或旧版 OpenUUYC）",
                sess.alias
            )
        })
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "ui_list_windows" => {
            let device_id = req_str(args, "device_id")?;
            let include_minimized = opt_bool(args, "include_minimized").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiListWindows { include_minimized },
                    Duration::from_secs(15),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Windows {
                    windows,
                    foreground_hwnd,
                } => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "foreground_hwnd": foreground_hwnd,
                    "count": windows.len(),
                    "windows": windows,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "ui_focus_window" => {
            let device_id = req_str(args, "device_id")?;
            let hwnd = opt_u64(args, "hwnd").ok_or_else(|| anyhow!("缺少 hwnd"))?;
            let action = req_str(args, "action")?.to_owned();
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiFocusWindow { hwnd, action },
                    Duration::from_secs(10),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Ok { data } => Ok(Some(CallToolResult::json(data))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "ui_inspect_tree" => {
            let device_id = req_str(args, "device_id")?;
            let hwnd = opt_u64(args, "hwnd");
            let max_depth = opt_u64(args, "max_depth").unwrap_or(8).clamp(1, 16) as u32;
            let max_nodes = opt_u64(args, "max_nodes").unwrap_or(160).clamp(10, 400) as usize;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiInspectTree {
                        hwnd,
                        max_depth,
                        max_nodes,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::UiaTree {
                    hwnd,
                    title,
                    screen_id,
                    node_count,
                    truncated,
                    root,
                } => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "hwnd": hwnd,
                    "title": title,
                    "screen_id": screen_id,
                    "node_count": node_count,
                    "truncated": truncated,
                    "root": root,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "ui_find_elements" => {
            let device_id = req_str(args, "device_id")?;
            let hwnd = opt_u64(args, "hwnd");
            let query = opt_str(args, "query").map(str::to_owned);
            let control_type = opt_str(args, "control_type").map(str::to_owned);
            let interactive_only = opt_bool(args, "interactive_only").unwrap_or(false);
            let max_results = opt_u64(args, "max_results").unwrap_or(80).clamp(1, 300) as usize;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiFindElements {
                        hwnd,
                        query,
                        control_type,
                        interactive_only,
                        max_results,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::UiaElements {
                    hwnd,
                    title,
                    screen_id,
                    total_scanned,
                    truncated,
                    elements,
                } => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "hwnd": hwnd,
                    "title": title,
                    "screen_id": screen_id,
                    "total_scanned": total_scanned,
                    "count": elements.len(),
                    "truncated": truncated,
                    "elements": elements,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "ui_ocr" => {
            let device_id = req_str(args, "device_id")?;
            let hwnd = opt_u64(args, "hwnd");
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let region = parse_crop_region(args);
            let query = opt_str(args, "query").map(str::to_owned);
            let language = opt_str(args, "language").map(str::to_owned);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiOcr {
                        hwnd,
                        screen_id,
                        region,
                        query,
                        language,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Ocr(res) => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "hwnd": res.hwnd,
                    "screen_id": res.screen_id,
                    "language": res.language,
                    "total_lines": res.total_lines,
                    "matched_lines": res.matched_lines,
                    "masked_regions": res.masked_regions,
                    "lines": res.lines,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "ui_click_text" => {
            let device_id = req_str(args, "device_id")?;
            let text = req_str(args, "text")?.to_owned();
            let hwnd = opt_u64(args, "hwnd");
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let region = parse_crop_region(args);
            let control_type = opt_str(args, "control_type").map(str::to_owned);
            let index = opt_u64(args, "index").unwrap_or(0) as usize;
            let button = opt_str(args, "button").unwrap_or("left");
            let button_code: u32 = match button {
                "left" => 0x110,
                "right" => 0x111,
                other => bail!("无效 button `{other}`（支持 left/right）"),
            };
            let count = opt_u64(args, "count").unwrap_or(1).clamp(1, 2) as u32;
            let prefer_uia = opt_bool(args, "prefer_uia").unwrap_or(true);
            let prefer_pattern = opt_bool(args, "prefer_pattern").unwrap_or(false);
            let focus_window = opt_bool(args, "focus_window").unwrap_or(true);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;

            if let Some(h) = hwnd
                && focus_window
            {
                let _ = sess
                    .peer_ext()
                    .call(
                        McpPeerRequest::UiFocusWindow {
                            hwnd: h,
                            action: "focus".into(),
                        },
                        Duration::from_secs(8),
                        &ctx.cancel,
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(80)).await;
            }

            let mut target: Option<(&'static str, String, i32, f64, f64, usize)> = None;

            if prefer_uia
                && let Ok(McpPeerResponse::UiaElements { elements, .. }) = sess
                    .peer_ext()
                    .call(
                        McpPeerRequest::UiFindElements {
                            hwnd,
                            query: Some(text.clone()),
                            control_type,
                            interactive_only: false,
                            max_results: 40,
                        },
                        Duration::from_secs(15),
                        &ctx.cancel,
                    )
                    .await
                && let Some(el) = elements.get(index)
            {
                if prefer_pattern
                    && button == "left"
                    && count == 1
                    && !el.patterns.is_empty()
                    && let Ok(McpPeerResponse::Ok { data }) = sess
                        .peer_ext()
                        .call(
                            McpPeerRequest::UiInvoke {
                                element_id: el.element_id.clone(),
                                action: "default".into(),
                                value: None,
                            },
                            Duration::from_secs(10),
                            &ctx.cancel,
                        )
                        .await
                {
                    return Ok(Some(CallToolResult::json(json!({
                        "ok": true,
                        "device_id": device_id,
                        "matched_via": "uia_pattern",
                        "matched_text": el.name,
                        "control_type": el.control_type,
                        "element_id": el.element_id,
                        "total_matches": elements.len(),
                        "invoke": data,
                    }))));
                }
                let matched_text = if el.name.is_empty() {
                    el.value.clone().unwrap_or_else(|| el.automation_id.clone())
                } else {
                    el.name.clone()
                };
                target = Some((
                    "uia_click",
                    matched_text,
                    el.screen_id,
                    el.norm_center[0],
                    el.norm_center[1],
                    elements.len(),
                ));
            }

            if target.is_none() {
                let ocr_resp = sess
                    .peer_ext()
                    .call(
                        McpPeerRequest::UiOcr {
                            hwnd,
                            screen_id,
                            region,
                            query: Some(text.clone()),
                            language: None,
                        },
                        Duration::from_secs(20),
                        &ctx.cancel,
                    )
                    .await?;
                if let McpPeerResponse::Ocr(ocr) = ocr_resp {
                    let Some(line) = ocr.lines.get(index) else {
                        bail!(
                            "UIA 与原生 OCR 均未找到包含 `{text}` 的可见文本（OCR 共识别 {} 行，匹配 {} 行）",
                            ocr.total_lines,
                            ocr.matched_lines
                        );
                    };
                    target = Some((
                        "ocr_click",
                        line.text.clone(),
                        ocr.screen_id,
                        line.norm_center[0],
                        line.norm_center[1],
                        ocr.lines.len(),
                    ));
                }
            }

            let (matched_via, matched_text, sid, nx, ny, total_matches) =
                target.ok_or_else(|| anyhow!("未找到匹配文本 `{text}`"))?;

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::Interactive, false)
                    .await?;
            let control = sess.stream_control();
            sess.input_ledger
                .mouse_move_abs(device_id, &control, sid, nx, ny)?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            for i in 0..count {
                sess.input_ledger
                    .mouse_button(device_id, &control, button_code, true)?;
                tokio::time::sleep(Duration::from_millis(28)).await;
                sess.input_ledger
                    .mouse_button(device_id, &control, button_code, false)?;
                if i + 1 < count {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                }
            }
            Ok(Some(CallToolResult::json(json!({
                "ok": true,
                "device_id": device_id,
                "matched_via": matched_via,
                "matched_text": matched_text,
                "screen_id": sid,
                "x": nx,
                "y": ny,
                "button": button,
                "count": count,
                "total_matches": total_matches,
            }))))
        }
        "ui_invoke" => {
            let device_id = req_str(args, "device_id")?;
            let element_id = req_str(args, "element_id")?.to_owned();
            let action = req_str(args, "action")?.to_owned();
            let value = opt_str(args, "value").map(str::to_owned);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::UiInvoke {
                        element_id,
                        action,
                        value,
                    },
                    Duration::from_secs(15),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Ok { data } => Ok(Some(CallToolResult::json(data))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "fs_read_text" => {
            let device_id = req_str(args, "device_id")?;
            let path = req_str(args, "path")?.to_owned();
            let start_line = opt_u64(args, "start_line").map(|v| v as usize);
            let max_lines = opt_u64(args, "max_lines").map(|v| v as usize);
            let tail_lines = opt_u64(args, "tail_lines").map(|v| v as usize);
            let max_bytes = opt_u64(args, "max_bytes").map(|v| v as usize);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::FsReadText {
                        path,
                        start_line,
                        max_lines,
                        tail_lines,
                        max_bytes,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::FileRead(res) => Ok(Some(CallToolResult::json(json!(res)))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "fs_write_text" => {
            let device_id = req_str(args, "device_id")?;
            let path = req_str(args, "path")?.to_owned();
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("缺少 content 字符串参数"))?
                .to_owned();
            let append = opt_bool(args, "append").unwrap_or(false);
            let create_dirs = opt_bool(args, "create_dirs").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::FsWriteText {
                        path,
                        content,
                        append,
                        create_dirs,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Ok { data } => Ok(Some(CallToolResult::json(data))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "fs_search" => {
            let device_id = req_str(args, "device_id")?;
            let root = req_str(args, "root")?.to_owned();
            let name_pattern = opt_str(args, "name_pattern").map(str::to_owned);
            let content_regex = opt_str(args, "content_regex").map(str::to_owned);
            let max_depth = opt_u64(args, "max_depth").unwrap_or(6) as usize;
            let max_results = opt_u64(args, "max_results").unwrap_or(100) as usize;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::FsSearch {
                        root,
                        name_pattern,
                        content_regex,
                        max_depth,
                        max_results,
                    },
                    Duration::from_secs(25),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::FileSearch {
                    root,
                    matches,
                    truncated,
                } => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "root": root,
                    "count": matches.len(),
                    "truncated": truncated,
                    "matches": matches,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "fs_stat" => {
            let device_id = req_str(args, "device_id")?;
            let path = req_str(args, "path")?.to_owned();
            let compute_sha256 = opt_bool(args, "compute_sha256").unwrap_or(false);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::FsStat {
                        path,
                        compute_sha256,
                    },
                    Duration::from_secs(20),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::FileStat(res) => Ok(Some(CallToolResult::json(json!(res)))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "remote_system_snapshot" => {
            let device_id = req_str(args, "device_id")?;
            let include_processes = opt_bool(args, "include_processes").unwrap_or(true);
            let include_ports = opt_bool(args, "include_ports").unwrap_or(true);
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            require_peer_ext(ctx, &sess, false).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::SystemSnapshot {
                        include_processes,
                        include_ports,
                    },
                    Duration::from_secs(15),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Json { data } => Ok(Some(CallToolResult::json(data))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "remote_openuuyc_info" => {
            let device_id = req_str(args, "device_id")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let caps = require_peer_ext(ctx, &sess, true).await?;
            let resp = sess
                .peer_ext()
                .call(
                    McpPeerRequest::OpenuuycHostInfo,
                    Duration::from_secs(10),
                    &ctx.cancel,
                )
                .await?;
            match resp {
                McpPeerResponse::Json { data } => Ok(Some(CallToolResult::json(json!({
                    "device_id": device_id,
                    "alias": sess.alias,
                    "capabilities": caps,
                    "host_info": data,
                })))),
                other => bail!("意外响应：{other:?}"),
            }
        }
        "remote_openuuyc_upgrade" => {
            let device_id = req_str(args, "device_id")?;
            let immediate = opt_bool(args, "immediate").unwrap_or(true);
            if ctx
                .engine
                .get_session(device_id)
                .await
                .is_some_and(|s| s.is_assistance)
            {
                bail!("远程协助会话不允许触发远端升级");
            }
            let client = ctx.engine.authenticated_client()?;
            let device = ctx.engine.resolve_device(device_id).await?;
            client.update_owned_device(&device.device_id, immediate).await?;
            Ok(Some(CallToolResult::json(json!({
                "device_id": device.device_id,
                "alias": device.alias,
                "immediate": immediate,
                "requested": true,
                "message": "已向远端设备下发升级请求",
            }))))
        }
        _ => Ok(None),
    }
}
