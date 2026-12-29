//! Domain 1: Account, devices, Wake-on-LAN / shutdown / reboot, and remote assistance.

use super::{RegisteredTool, opt_bool, opt_str, opt_u64, req_str};
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::account::power::PowerAction;
use crate::mcp::engine::{McpEngine, ToolContext};
use crate::mcp::policy::{PermissionProfile, PolicyConfig};
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "account_status".into(),
                description: "Get current OpenUUYC login state, local device ID, active MCP mode (GUI bridge vs standalone), and host service summary.".into(),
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
                name: "device_list".into(),
                description: "List all devices bound to the current account with their device_id, alias, online status, platform (Windows/macOS/Linux), controllability, WoL support, and active participants.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "only_online": { "type": "boolean", "description": "Filter to currently online devices only" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only_open_world()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "device_get".into(),
                description: "Get detailed info and negotiated feature policy for a specific bound device by device_id.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id"],
                    "properties": {
                        "device_id": { "type": "string", "description": "Verified device ID from device_list" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only_open_world()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "device_rename".into(),
                description: "Rename an owned device alias.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "alias"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "alias": { "type": "string", "description": "New display alias for the device" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "device_power".into(),
                description: "Send a remote power command: 'wake' (Wake-on-LAN, operator profile) or 'shutdown' / 'reboot' (requires admin profile). Optionally waits until the device comes online after wake.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "action"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["wake", "shutdown", "reboot"] },
                        "wait_online_secs": { "type": "integer", "minimum": 0, "maximum": 300, "description": "For 'wake': seconds to wait for device to appear online" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::destructive()),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "assist_saved_list".into(),
                description: "List recent and favorite remote assistance targets saved in the account.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only_open_world()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "assist_check".into(),
                description: "Check a 9-digit remote assistance connect_id and verify whether it is online and accepts remote control.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["connect_id"],
                    "properties": {
                        "connect_id": { "type": "string", "description": "9-digit remote assistance ID" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only_open_world()),
            },
            required_profile: PermissionProfile::Readonly,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "assist_connect".into(),
                description: "Connect to another person's computer via Remote Assistance using a 9-digit connect_id (+ optional connect_code) OR an official `uuremote://` invite_url. Supports confirmation-popup waiting with progress updates. Returns a device_id that works directly with screen_capture, input_*, clipboard_*, clipboard_send_files, annotate_draw, display_set_mode, and remote_system_action (remote terminal and standalone file manager are restricted by remote-assistance protocol boundaries).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "connect_id": { "type": "string", "description": "9-digit remote assistance ID (spaces allowed)" },
                        "connect_code": { "type": "string", "description": "Optional verification code (auto-reuses saved code if omitted, or waits for peer popup confirmation)" },
                        "invite_url": { "type": "string", "description": "Optional official uuremote://external/assistance?... invite link (alternative to connect_id/connect_code)" },
                        "show_gui": { "type": "boolean", "default": false, "description": "When attached to Control Center GUI, open the live supervision viewer window automatically" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
    ]
}

pub async fn account_status_json(engine: &McpEngine) -> Result<Value> {
    let logged_in = engine.has_account();
    let (account_name, local_device_id) = match engine.authenticated_client() {
        Ok(client) => (Some(client.account_name()), Some(client.device_id())),
        Err(_) => (None, None),
    };
    let host_summary = engine.host_handle().map(|h| {
        let s = h.status();
        json!({
            "allowed": h.allowed(),
            "ready": s.ready,
            "connected": s.connected,
            "session_active": s.session_active,
            "assistance": s.assistance,
            "privacy_mode": s.privacy_mode,
        })
    });
    let settings = crate::mcp::policy::load_local_settings();
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "logged_in": logged_in,
        "account_name": account_name,
        "local_device_id": local_device_id,
        "gui_hosted": engine.is_gui_hosted(),
        "gui_bridge_enabled": settings.gui_bridge_enabled,
        "active_mcp_sessions": engine.list_sessions().await.len(),
        "host": host_summary,
    }))
}

pub fn device_to_json(device: &DeviceInfo, client: &AuthenticatedClient) -> Value {
    let policy = client
        .feature_catalog()
        .policy(device.platform, &device.version_name);
    use crate::account::feature_ability::Feature;
    json!({
        "device_id": device.device_id,
        "alias": device.alias,
        "status": device.status,
        "status_label": device.status_label(),
        "online": device.is_connected(),
        "platform": device.platform,
        "platform_label": device.platform_label(),
        "version_name": device.version_name,
        "controllable": device.controllable,
        "controlled_support": device.controlled_support,
        "support_wol": device.support_wol,
        "participant_count": device.participant_count(),
        "features": {
            "multi_screen": policy.supports(Feature::MultiScreen),
            "port_mapping": policy.supports(Feature::PortMapping),
            "privacy_screen": policy.supports(Feature::PrivacyScreen),
            "privacy_screen_enhanced": policy.supports(Feature::PrivacyScreenEnhanced),
            "annotation": policy.supports(Feature::Annotation),
            "shutdown": policy.supports(Feature::Shutdown),
            "reboot": policy.supports(Feature::Reboot),
        }
    })
}

pub async fn device_list_json(engine: &McpEngine, policy: &PolicyConfig) -> Result<Value> {
    let client = engine.authenticated_client()?;
    let list = client.list_devices().await?;
    let current = device_to_json(&list.current_device, &client);
    let devices: Vec<Value> = list
        .my_binded_devices
        .iter()
        .filter(|d| policy.check_device(&d.device_id).is_ok())
        .map(|d| device_to_json(d, &client))
        .collect();
    Ok(json!({
        "current_device": current,
        "devices": devices,
        "total": devices.len(),
    }))
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "account_status" => Ok(Some(CallToolResult::json(
            account_status_json(ctx.engine).await?,
        ))),
        "device_list" => {
            let only_online = opt_bool(args, "only_online").unwrap_or(false);
            let mut val = device_list_json(ctx.engine, ctx.policy).await?;
            if only_online
                && let Some(arr) = val.get_mut("devices").and_then(Value::as_array_mut)
            {
                arr.retain(|d| d.get("online").and_then(Value::as_bool) == Some(true));
                let len = arr.len();
                val["total"] = json!(len);
            }
            Ok(Some(CallToolResult::json(val)))
        }
        "device_get" => {
            let device_id = req_str(args, "device_id")?;
            let client = ctx.engine.authenticated_client()?;
            let device = ctx.engine.resolve_device(device_id).await?;
            Ok(Some(CallToolResult::json(device_to_json(&device, &client))))
        }
        "device_rename" => {
            let device_id = req_str(args, "device_id")?;
            let alias = req_str(args, "alias")?;
            let client = ctx.engine.authenticated_client()?;
            let (actual, message) = client.rename_owned_device(device_id, alias).await?;
            ctx.engine.notify_resource_updated("uuyc://devices");
            Ok(Some(CallToolResult::json(json!({
                "device_id": device_id,
                "alias": actual,
                "message": message,
            }))))
        }
        "device_power" => {
            let device_id = req_str(args, "device_id")?;
            let action_str = req_str(args, "action")?;
            let action = match action_str {
                "wake" => PowerAction::Wake,
                "shutdown" => {
                    ctx.policy
                        .check_profile(PermissionProfile::Admin, "device_power(shutdown)")?;
                    PowerAction::Shutdown
                }
                "reboot" => {
                    ctx.policy
                        .check_profile(PermissionProfile::Admin, "device_power(reboot)")?;
                    PowerAction::Reboot
                }
                other => bail!("无效电源操作 `{other}`，可选 wake / shutdown / reboot"),
            };

            let client = ctx.engine.authenticated_client()?;
            let device = ctx.engine.resolve_device(device_id).await?;
            ctx.report_progress(0.1, Some(1.0), format!("正在发送{}请求…", action.label()));
            let receipt = client
                .power_owned_device(&device, action, || {})
                .await?;
            let summary = receipt.summary(action);

            let mut came_online = false;
            let wait_secs = opt_u64(args, "wait_online_secs").unwrap_or(0);
            if action == PowerAction::Wake && wait_secs > 0 {
                let deadline = Instant::now() + Duration::from_secs(wait_secs.min(300));
                let mut step = 0u64;
                while Instant::now() < deadline {
                    ensure!(!ctx.cancel.is_cancelled(), "等待设备上线已取消");
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => bail!("等待设备上线已取消"),
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                    step += 3;
                    ctx.report_progress(
                        (0.1 + 0.85 * (step as f64 / wait_secs as f64)).min(0.95),
                        Some(1.0),
                        format!("等待 `{}` 上线中（已等待 {step}s / {wait_secs}s）…", device.alias),
                    );
                    if let Ok(d) = ctx.engine.resolve_device(device_id).await
                        && d.is_connected()
                    {
                        came_online = true;
                        break;
                    }
                }
            }

            ctx.engine.notify_resource_updated("uuyc://devices");
            Ok(Some(CallToolResult::json(json!({
                "device_id": device_id,
                "alias": device.alias,
                "action": action_str,
                "summary": summary,
                "current_device_in_same_network": receipt.current_device_in_same_network,
                "assist_count": receipt.assist_count,
                "router_wol": receipt.router_wol,
                "waited_online": wait_secs > 0,
                "online": came_online,
            }))))
        }
        "assist_saved_list" => {
            let client = ctx.engine.authenticated_client()?;
            let saved = client.assist_lists().await?;
            let map_entry = |e: &crate::account::assist::SavedDevice| {
                json!({
                    "connect_id": e.connect_id,
                    "publisher_device_id": e.publisher_device_id,
                    "remark": e.remark,
                    "title": e.title(),
                    "is_favorite": e.is_favorite,
                    "last_connected_at": e.last_connected_at,
                })
            };
            Ok(Some(CallToolResult::json(json!({
                "recent": saved.recent.iter().map(map_entry).collect::<Vec<_>>(),
                "favorites": saved.favorites.iter().map(map_entry).collect::<Vec<_>>(),
            }))))
        }
        "assist_check" => {
            let connect_id = req_str(args, "connect_id")?;
            let normalized = crate::account::assist::normalize_connect_id(connect_id)?;
            let client = ctx.engine.authenticated_client()?;
            let info = client.assist_mode(&normalized).await?;
            Ok(Some(CallToolResult::json(json!({
                "connect_id": normalized,
                "can_remote_control": info.can_remote_control,
                "control_mode": info.control_mode,
            }))))
        }
        "assist_connect" => {
            let request = if let Some(uri) = opt_str(args, "invite_url").filter(|s| !s.trim().is_empty()) {
                let parsed = crate::account::assist::AssistLink::parse(uri.trim())?;
                crate::account::assist::AssistRequest::new(&parsed.connect_id, parsed.code)?
            } else {
                let connect_id = req_str(args, "connect_id")?;
                let code = opt_str(args, "connect_code").unwrap_or("").to_owned();
                crate::account::assist::AssistRequest::new(connect_id, code)?
            };

            let progress_token = ctx.progress_token.clone();
            let progress_cb = std::sync::Arc::clone(&ctx.progress_cb);
            let reporter: crate::session::controller::ConnectionProgressReporter =
                std::sync::Arc::new(move |p| {
                    if let Some(tok) = &progress_token {
                        (progress_cb)(crate::mcp::protocol::JsonRpcNotification::progress(
                            tok.clone(),
                            (p.step as f64 / 13.0).clamp(0.0, 1.0),
                            Some(1.0),
                            Some(format!("{} — {}", p.title, p.detail)),
                        ));
                    }
                });

            let sess = ctx
                .engine
                .open_assist_session(request, Some(&reporter), &ctx.cancel)
                .await?;
            if opt_bool(args, "show_gui").unwrap_or(false) && ctx.engine.is_gui_hosted() {
                crate::mcp::input_guard::request_gui_show_viewer(&sess.device_id);
            }

            Ok(Some(CallToolResult::json(json!({
                "device_id": sess.device_id,
                "alias": sess.alias,
                "platform": sess.platform,
                "version_name": sess.version_name,
                "is_assistance": true,
                "assist_connect_id": sess.assist_connect_id,
                "supported_capabilities": [
                    "screen_list",
                    "screen_capture",
                    "screen_wait_change",
                    "input_mouse_*",
                    "input_key_*",
                    "input_type_text",
                    "input_touch",
                    "clipboard_get",
                    "clipboard_set",
                    "clipboard_send_files",
                    "annotate_draw",
                    "display_set_mode",
                    "remote_system_action",
                    "ui_show_viewer"
                ],
                "restricted_in_assistance": [
                    "terminal_* (use desktop terminal via input_key_press + screen_capture)",
                    "fs_* (use clipboard_send_files to transfer files)",
                    "port_forward_*",
                    "display_virtual_create",
                    "display_super_screen",
                    "remote_privacy_screen",
                    "device_power",
                    "diag_export_remote"
                ]
            }))))
        }
        _ => {
            let _ = opt_str(args, "_");
            Ok(None)
        }
    }
}
