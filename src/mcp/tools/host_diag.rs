//! Domain 9: Local Controlled-Host Status, Exact Session Disconnect,
//! Codec Diagnostics Matrix, and Local/Remote Sanitized Diagnostic Bundles.

use super::{RegisteredTool, opt_u64, req_str};
use crate::diagnostics::bundle;
use crate::diagnostics::remote::service as remote_diag;
use crate::mcp::engine::ToolContext;
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "host_status".into(),
                description: "Inspect this local machine's controlled-host status: whether remote access is enabled, resident service state, active incoming session (with exact session_id), privacy mode, encoder/capture state, and WoL status.".into(),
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
                name: "host_disconnect_incoming".into(),
                description: "Disconnect the currently active incoming remote session to this local host using its verified session_id (never modifies the persistent allow-controlled preference). Requires admin profile.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["session_id"],
                    "properties": {
                        "session_id": { "type": "string", "description": "Exact session_id from host_status" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Admin,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "diag_local_codecs".into(),
                description: "Inspect local hardware & software video codec capabilities (H.264 / H.265 / AV1 decode support and local D3D11 GPU adapters).".into(),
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
                name: "diag_export_local".into(),
                description: "Generate a sanitized, zstd-compressed local diagnostic ZIP bundle (up to 32 MiB, secrets & credentials automatically redacted) and return its file path.".into(),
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
                name: "diag_export_remote".into(),
                description: "Request and download a sanitized diagnostic ZIP bundle from a remote OpenUUYC Windows device (requires file permission on the remote host; uses a lightweight data-only lease).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "timeout_secs": { "type": "integer", "minimum": 10, "maximum": 180, "default": 60 }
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
        "host_status" => {
            let resident_managed =
                crate::platform::windows::host_service::resident::managed();
            let host = ctx.engine.host_handle();
            let data = if let Some(h) = host {
                let s = h.status();
                json!({
                    "resident_service_managed": resident_managed,
                    "allowed": h.allowed(),
                    "file_transfer_allowed": h.file_transfer_allowed(),
                    "port_mapping_allowed": h.port_mapping_allowed(),
                    "remote_terminal_allowed": h.terminal_allowed(),
                    "remote_terminal_admin_allowed": h.terminal_admin_allowed(),
                    "ready": s.ready,
                    "connected": s.connected,
                    "session_active": s.session_active,
                    "assistance": s.assistance,
                    "privacy_mode": s.privacy_mode,
                    "message": s.message,
                    "error": s.error,
                    "disconnect_session_id": s.disconnect_target(),
                    "connection": s.connection,
                    "input_backend": s.input_backend,
                    "capture": s.capture,
                    "wol": s.wol,
                })
            } else {
                json!({
                    "resident_service_managed": resident_managed,
                    "available": false,
                    "reason": "当前未登录账号，无活动被控句柄",
                })
            };
            Ok(Some(CallToolResult::json(data)))
        }
        "host_disconnect_incoming" => {
            let session_id = req_str(args, "session_id")?;
            let host = ctx
                .engine
                .host_handle()
                .ok_or_else(|| anyhow!("当前无活动被控句柄"))?;
            let current = host.status();
            ensure!(
                current.disconnect_target() == Some(session_id),
                "会话 ID `{session_id}` 与当前活动入站连接不匹配（当前={:?}），拒绝误断",
                current.disconnect_target()
            );
            ensure!(
                host.disconnect_session(session_id),
                "断开入站连接失败：会话 ID `{session_id}` 已失效"
            );
            Ok(Some(CallToolResult::json(json!({
                "disconnected": true,
                "session_id": session_id,
            }))))
        }
        "diag_local_codecs" => {
            let adapters: Vec<Value> =
                crate::platform::surface::D3D11SurfaceWriter::hardware_adapter_fingerprints()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(vendor, device, name, umd)| {
                        json!({
                            "vendor_id": format!("0x{vendor:04x}"),
                            "device_id": format!("0x{device:04x}"),
                            "name": name,
                            "umd_version": umd,
                        })
                    })
                    .collect();

            let mut sw_matrix = Vec::new();
            for codec in [
                crate::media::VideoCodec::H264,
                crate::media::VideoCodec::H265,
                crate::media::VideoCodec::Av1,
            ] {
                for chroma in [1u8, 3u8] {
                    for depth in [8u8, 10u8] {
                        let fmt = openuuyc_codec::Format {
                            codec,
                            chroma,
                            depth,
                        };
                        sw_matrix.push(json!({
                            "codec": format!("{codec:?}"),
                            "chroma": if chroma == 1 { "4:2:0" } else { "4:4:4" },
                            "bit_depth": depth,
                            "software_decode": fmt.can_decode(),
                            "software_encode": fmt.can_encode(),
                        }));
                    }
                }
            }
            let local_display = crate::media::detect_local_display().ok();
            Ok(Some(CallToolResult::json(json!({
                "adapters": adapters,
                "local_display": local_display.map(|d| json!({
                    "width": d.width,
                    "height": d.height,
                    "refresh_hz": d.refresh_hz,
                })),
                "software_codec_matrix": sw_matrix,
            }))))
        }
        "diag_export_local" => {
            ctx.report_progress(0.1, Some(1.0), "正在收集并脱敏本地诊断包…");
            let summary = json!({
                "source": "mcp_local_export",
                "version": env!("CARGO_PKG_VERSION"),
                "gui_hosted": ctx.engine.is_gui_hosted(),
            });
            let task = bundle::Task::start_headless(bundle::Input {
                summary,
                private_values: Vec::new(),
            })?;
            let exported = loop {
                if ctx.cancel.is_cancelled() {
                    task.cancel();
                    bail!("本地诊断包导出已取消");
                }
                let prog = task.progress();
                ctx.report_progress(
                    prog.fraction() as f64,
                    Some(1.0),
                    prog.stage,
                );
                match task.receiver.try_recv() {
                    Ok(Ok(done)) => break done,
                    Ok(Err(err)) => bail!("本地诊断包导出失败：{err}"),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        bail!("本地诊断包导出线程意外退出");
                    }
                }
            };
            Ok(Some(CallToolResult::json(json!({
                "path": exported.path.display().to_string(),
                "logs": exported.logs,
                "warnings": exported.warnings,
            }))))
        }
        "diag_export_remote" => {
            let device_id = req_str(args, "device_id")?;
            if ctx
                .engine
                .get_session(device_id)
                .await
                .is_some_and(|s| s.is_assistance)
            {
                bail!("当前会话为远程协助连接，远端诊断包导出仅支持自有账号设备");
            }
            let timeout_secs = opt_u64(args, "timeout_secs").unwrap_or(60).clamp(10, 180);
            let client = ctx.engine.authenticated_client()?;
            let device = ctx.engine.resolve_device(device_id).await?;
            let controller_id = client.device_id();

            remote_diag::start(client, device.clone(), ctx.engine.media_options());
            let deadline = Instant::now() + Duration::from_secs(timeout_secs);
            loop {
                if ctx.cancel.is_cancelled() {
                    remote_diag::cancel(&controller_id, device_id);
                    bail!("远端诊断包导出已取消");
                }
                if let Some(snap) = remote_diag::snapshot(&controller_id, device_id) {
                    ctx.report_progress(
                        snap.progress.fraction() as f64,
                        Some(1.0),
                        snap.progress.stage.clone(),
                    );
                    if !snap.busy {
                        if let Some(err) = snap.error {
                            bail!("远端诊断包导出失败：{err}");
                        }
                        if snap.cancelled {
                            bail!("远端诊断包导出已取消");
                        }
                        if let Some(path) = snap.path {
                            return Ok(Some(CallToolResult::json(json!({
                                "device_id": device_id,
                                "alias": device.alias,
                                "path": path.display().to_string(),
                                "warnings": snap.warnings,
                            }))));
                        }
                    }
                }
                if Instant::now() >= deadline {
                    remote_diag::cancel(&controller_id, device_id);
                    bail!("等待远端诊断包超时（{timeout_secs}s）");
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        _ => Ok(None),
    }
}
