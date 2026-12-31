//! Domain 10: OpenUUYC <-> OpenUUYC native `OUMCP01` tools:
//! - Windows UI Automation (window listing/focus, structured control tree, semantic invoke)
//! - Lightweight remote UTF-8 file read/write/search/stat RPC
//! - Zero-shell structured system snapshot & OpenUUYC host health / remote upgrade

use super::{opt_bool, opt_i64, opt_str, opt_u64, req_str};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::peer_ext::protocol::CropRegion;
use crate::mcp::peer_ext::{McpPeerRequest, McpPeerResponse};
use crate::mcp::protocol::CallToolResult;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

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
            client
                .update_owned_device(&device.device_id, immediate)
                .await?;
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
