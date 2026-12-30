//! Domain 6: Remote Screen Topology Inspection, Headless/GUI-Shared Capture, and Wait-for-Change.

use super::{RegisteredTool, opt_bool, opt_f64, opt_i64, opt_str, opt_u64, req_str};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use crate::mcp::video_tap::{
    CaptureOptions, ImageFormatChoice, encode_captured_frame, frame_diff_ratio,
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "screen_list".into(),
                description: "List all remote monitors (physical and virtual), their screen_id, logical & pixel resolution, refresh rate, DPI, primary flag, and virtual/super screen topology support.".into(),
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
                name: "screen_capture".into(),
                description: "Capture a fresh screenshot from the remote device (reusing the open GUI viewer if present, or decoding headlessly with zero window overhead). Returns an image plus exact screen_id/coordinate mapping metadata.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer", "description": "Optional target monitor screen_id from screen_list" },
                        "hwnd": { "type": "integer", "description": "Optional single-window HWND from ui_list_windows (OpenUUYC-to-OpenUUYC only; captures that window without starting video streaming)" },
                        "format": { "type": "string", "enum": ["jpeg", "png"], "default": "jpeg" },
                        "quality": { "type": "integer", "minimum": 10, "maximum": 100, "default": 85 },
                        "max_width": { "type": "integer", "minimum": 160, "maximum": 3840, "default": 1280 },
                        "max_height": { "type": "integer", "minimum": 120, "maximum": 2160 },
                        "region": {
                            "type": "object",
                            "description": "Optional crop rectangle in normalized [0..1] coordinates",
                            "properties": {
                                "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "width": { "type": "number", "minimum": 0.01, "maximum": 1.0 },
                                "height": { "type": "number", "minimum": 0.01, "maximum": 1.0 }
                            },
                            "required": ["x", "y", "width", "height"]
                        },
                        "grid_overlay": { "type": "boolean", "default": false, "description": "Overlay a 10x10 normalized coordinate grid (0.1..0.9) to improve pointing precision" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 30, "default": 8 }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "screen_wait_change".into(),
                description: "Wait until the remote screen (or a specific normalized region) visually changes beyond a threshold, then return the new screenshot. Eliminates blind sleeps during GUI automation.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "screen_id": { "type": "integer" },
                        "region": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "width": { "type": "number" },
                                "height": { "type": "number" }
                            },
                            "required": ["x", "y", "width", "height"]
                        },
                        "threshold": { "type": "number", "minimum": 0.001, "maximum": 0.5, "default": 0.012, "description": "Mean normalized pixel diff ratio to consider changed" },
                        "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 60, "default": 10 },
                        "format": { "type": "string", "enum": ["jpeg", "png"], "default": "jpeg" },
                        "max_width": { "type": "integer", "default": 1280 },
                        "grid_overlay": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
    ]
}

pub fn screens_json(sess: &Arc<McpDeviceSession>) -> Value {
    let sc = sess.stream_control().snapshot();
    let screens: Vec<Value> = sc
        .screens
        .iter()
        .map(|s| {
            let modes: Vec<Value> = s
                .display
                .modes
                .iter()
                .map(|m| {
                    json!({
                        "width": m.width,
                        "height": m.height,
                        "pixel_width": m.pixel_width,
                        "pixel_height": m.pixel_height,
                    })
                })
                .collect();
            json!({
                "screen_id": s.id,
                "name": s.name,
                "primary": s.primary,
                "video_track_index": s.video_track_index,
                "width": s.width,
                "height": s.height,
                "refresh_hz": s.refresh_hz,
                "current_dpi": s.display.current_dpi,
                "recommended_dpi": s.display.recommended_dpi,
                "available_dpis": s.display.dpis,
                "screen_type": s.display.screen_type,
                "is_virtual": s.display.screen_type == 1,
                "is_super_screen": s.display.screen_type == 2,
                "left": s.display.left,
                "top": s.display.top,
                "available_modes": modes,
            })
        })
        .collect();
    json!({
        "device_id": sess.device_id,
        "display_settings_supported": sc.display_settings_supported,
        "dpi_settings_supported": sc.dpi_settings_supported,
        "topology_support": {
            "create_virtual": sc.topology_support.create,
            "create_unavailable": sc.topology_support.create_unavailable,
            "enter_super_screen": sc.topology_support.enter,
            "exit_super_screen": sc.topology_support.exit,
            "super_screen_active": sc.topology_support.super_screen,
        },
        "screens": screens,
    })
}

fn parse_region(args: &Value) -> Option<(f64, f64, f64, f64)> {
    let r = args.get("region")?.as_object()?;
    let x = r.get("x")?.as_f64()?;
    let y = r.get("y")?.as_f64()?;
    let w = r.get("width")?.as_f64()?;
    let h = r.get("height")?.as_f64()?;
    Some((x, y, w, h))
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "screen_list" => {
            let device_id = req_str(args, "device_id")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            // Wait briefly for PB ScreenSources if just connected.
            let deadline = Instant::now() + Duration::from_secs(10);
            while sess.stream_control().snapshot().screens.is_empty() && Instant::now() < deadline {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("获取屏幕列表已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                }
            }
            Ok(Some(CallToolResult::json(screens_json(&sess))))
        }
        "screen_capture" => {
            let device_id = req_str(args, "device_id")?;
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let hwnd = opt_u64(args, "hwnd");
            let format_str = opt_str(args, "format").unwrap_or("jpeg");
            let format = ImageFormatChoice::parse(format_str)?;
            let quality = opt_u64(args, "quality").unwrap_or(85).clamp(10, 100) as u8;
            let max_width = opt_u64(args, "max_width").map(|v| v as u32).or(Some(1280));
            let max_height = opt_u64(args, "max_height").map(|v| v as u32);
            let region = parse_region(args);
            let grid_overlay = opt_bool(args, "grid_overlay").unwrap_or(false);
            let timeout = Duration::from_secs(opt_u64(args, "timeout_secs").unwrap_or(8).clamp(1, 30));

            // Open in DataOnly first so OpenUUYC-to-OpenUUYC native single-frame snapshots
            // complete with ZERO video RTP streaming and ZERO GPU encoder allocation!
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;

            let use_native_fast_path = hwnd.is_some()
                || !crate::mcp::video_tap::is_gui_viewer_registered(device_id);
            if use_native_fast_path
                && let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && (hwnd.is_some() || caps.features.iter().any(|f| f == "snapshot"))
            {
                let req = crate::mcp::peer_ext::McpPeerRequest::CaptureSnapshot {
                    screen_id,
                    hwnd,
                    region: region.map(|(x, y, width, height)| {
                        crate::mcp::peer_ext::protocol::CropRegion {
                            x,
                            y,
                            width,
                            height,
                        }
                    }),
                    max_width,
                    format: format_str.to_owned(),
                    quality,
                    grid_overlay,
                };
                match sess.peer_ext().call(req, timeout, &ctx.cancel).await {
                    Ok(crate::mcp::peer_ext::McpPeerResponse::Snapshot(snap)) => {
                        let meta = json!({
                            "device_id": device_id,
                            "screen_id": snap.screen_id,
                            "screen_name": snap.screen_name,
                            "hwnd": hwnd,
                            "frame_size": [snap.frame_width, snap.frame_height],
                            "image_size": [snap.output_width, snap.output_height],
                            "crop_origin": snap.crop_origin,
                            "crop_size": snap.crop_size,
                            "grid_overlay": grid_overlay,
                            "masked_regions": snap.masked_regions,
                            "capture_source": "openuuyc_native_snapshot",
                        });
                        return Ok(Some(CallToolResult::image_with_metadata(
                            snap.mime_type,
                            snap.base64_data,
                            meta,
                        )));
                    }
                    Err(err) if hwnd.is_some() => return Err(err),
                    Err(err) => {
                        tracing::debug!(%err, "OUMCP01 native snapshot unavailable, falling back to video capture");
                    }
                    _ => {}
                }
            }
            if hwnd.is_some() {
                bail!("按 HWND 截取单个窗口仅支持双端 OpenUUYC（OUMCP01）连接");
            }

            let frame = ctx
                .engine
                .capture_session_frame(&sess, screen_id, Some(Instant::now()), timeout, &ctx.cancel)
                .await?;

            let options = CaptureOptions {
                format,
                quality,
                max_width,
                max_height,
                region,
                grid_overlay,
                min_timestamp: None,
                timeout,
            };
            let encoded = encode_captured_frame(&frame, &options)?;
            let sc = sess.stream_control().snapshot();
            let active_screen = screen_id
                .and_then(|id| sc.screens.iter().find(|s| s.id == id))
                .or_else(|| sc.screens.iter().find(|s| s.primary))
                .or_else(|| sc.screens.first());
            let cursor = sess.stream_control().remote_cursor();

            let meta = json!({
                "device_id": device_id,
                "screen_id": active_screen.map(|s| s.id),
                "screen_name": active_screen.map(|s| s.name.clone()),
                "logical_size": active_screen.map(|s| [s.width, s.height]),
                "frame_size": [encoded.source_width, encoded.source_height],
                "image_size": [encoded.output_width, encoded.output_height],
                "crop_origin": [encoded.crop_origin.0, encoded.crop_origin.1],
                "crop_size": [encoded.crop_size.0, encoded.crop_size.1],
                "grid_overlay": grid_overlay,
                "capture_source": encoded.source,
                "cursor": cursor.map(|c| json!({
                    "visible": !sess.stream_control().remote_cursor_hidden(),
                    "screen_id": c.screen_id,
                    "sampled_position": c.sampled_position,
                })),
            });
            Ok(Some(CallToolResult::image_with_metadata(
                encoded.mime_type,
                encoded.base64_data,
                meta,
            )))
        }
        "screen_wait_change" => {
            let device_id = req_str(args, "device_id")?;
            let screen_id = opt_i64(args, "screen_id").map(|v| v as i32);
            let region = parse_region(args);
            let threshold = opt_f64(args, "threshold").unwrap_or(0.012).clamp(0.001, 0.5);
            let timeout_secs = opt_u64(args, "timeout_secs").unwrap_or(10).clamp(1, 60);
            let format_str = opt_str(args, "format").unwrap_or("jpeg");
            let format = ImageFormatChoice::parse(format_str)?;
            let max_width = opt_u64(args, "max_width").map(|v| v as u32).or(Some(1280));
            let grid_overlay = opt_bool(args, "grid_overlay").unwrap_or(false);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;

            // Host-side zero-bandwidth change detection on OpenUUYC peers when no GUI viewer is open.
            if !crate::mcp::video_tap::is_gui_viewer_registered(device_id)
                && let Some(caps) = sess.probe_peer_ext(false, &ctx.cancel).await
                && caps.features.iter().any(|f| f == "wait_screen_change")
            {
                let req = crate::mcp::peer_ext::McpPeerRequest::WaitScreenChange {
                    screen_id,
                    region: region.map(|(x, y, width, height)| {
                        crate::mcp::peer_ext::protocol::CropRegion {
                            x,
                            y,
                            width,
                            height,
                        }
                    }),
                    threshold,
                    timeout_ms: timeout_secs * 1000,
                    max_width,
                    format: format_str.to_owned(),
                    quality: 85,
                    grid_overlay,
                };
                if let Ok(crate::mcp::peer_ext::McpPeerResponse::Snapshot(snap)) = sess
                    .peer_ext()
                    .call(req, Duration::from_secs(timeout_secs + 5), &ctx.cancel)
                    .await
                {
                    let meta = json!({
                        "device_id": device_id,
                        "changed": snap.changed.unwrap_or(false),
                        "diff_ratio": snap.diff_ratio.unwrap_or(0.0),
                        "threshold": threshold,
                        "screen_id": snap.screen_id,
                        "frame_size": [snap.frame_width, snap.frame_height],
                        "image_size": [snap.output_width, snap.output_height],
                        "masked_regions": snap.masked_regions,
                        "capture_source": "openuuyc_native_wait_change",
                    });
                    return Ok(Some(CallToolResult::image_with_metadata(
                        snap.mime_type,
                        snap.base64_data,
                        meta,
                    )));
                }
            }

            let baseline = ctx
                .engine
                .capture_session_frame(&sess, screen_id, None, Duration::from_secs(6), &ctx.cancel)
                .await?;

            let deadline = Instant::now() + Duration::from_secs(timeout_secs);
            let mut latest = baseline.clone();
            let mut diff = 0.0_f64;
            let mut changed = false;

            while Instant::now() < deadline {
                ensure!(!ctx.cancel.is_cancelled(), "等待画面变化已取消");
                tokio::select! {
                    _ = ctx.cancel.cancelled() => bail!("等待画面变化已取消"),
                    _ = tokio::time::sleep(Duration::from_millis(220)) => {}
                }
                if let Ok(next) = ctx
                    .engine
                    .capture_session_frame(
                        &sess,
                        screen_id,
                        Some(latest.captured_at + Duration::from_millis(1)),
                        Duration::from_millis(800),
                        &ctx.cancel,
                    )
                    .await
                {
                    let ratio = frame_diff_ratio(&baseline, &next, region);
                    latest = next;
                    diff = ratio;
                    if ratio >= threshold {
                        changed = true;
                        break;
                    }
                }
            }

            let encoded = encode_captured_frame(
                &latest,
                &CaptureOptions {
                    format,
                    quality: 85,
                    max_width,
                    max_height: None,
                    region,
                    grid_overlay,
                    min_timestamp: None,
                    timeout: Duration::from_secs(5),
                },
            )?;

            let meta = json!({
                "device_id": device_id,
                "changed": changed,
                "diff_ratio": diff,
                "threshold": threshold,
                "frame_size": [encoded.source_width, encoded.source_height],
                "image_size": [encoded.output_width, encoded.output_height],
                "capture_source": encoded.source,
            });
            Ok(Some(CallToolResult::image_with_metadata(
                encoded.mime_type,
                encoded.base64_data,
                meta,
            )))
        }
        _ => Ok(None),
    }
}
