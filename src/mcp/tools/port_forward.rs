//! Domain 5: TCP & Reliable UDP Port Forwarding over the authenticated device session.

use super::{RegisteredTool, opt_bool, opt_str, opt_u64, req_str};
use crate::features::port_mapping::{
    ProbeStatus, Protocol, Rule,
    service::{self as pm_svc, Command},
};
use crate::mcp::engine::{McpDeviceSession, SessionTier, ToolContext};
use crate::mcp::policy::PermissionProfile;
use crate::mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn definitions() -> Vec<RegisteredTool> {
    vec![
        RegisteredTool {
            definition: ToolDefinition {
                name: "port_forward_list".into(),
                description: "List all saved & active TCP/UDP port forwarding rules, listening status, active connections, and byte stats for a device.".into(),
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
                name: "port_forward_add".into(),
                description: "Add (or update) and enable a TCP or reliable-UDP port forwarding rule mapping local_addr:local_port to remote target:remote_port.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "name", "local_port", "remote_port"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "name": { "type": "string", "description": "Short descriptive rule name (1-32 chars)" },
                        "protocol": { "type": "string", "enum": ["tcp", "udp"], "default": "tcp" },
                        "local_addr": { "type": "string", "default": "127.0.0.1" },
                        "local_port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                        "target": { "type": "string", "default": "127.0.0.1", "description": "Remote target IP (usually 127.0.0.1 or a host on the remote LAN)" },
                        "remote_port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                        "enabled": { "type": "boolean", "default": true }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(false)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "port_forward_toggle".into(),
                description: "Enable or disable a specific port forwarding rule by rule_id (or toggle the whole forwarding service).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "enabled"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "rule_id": { "type": "integer", "description": "Omit to toggle the device-wide port forwarding service" },
                        "enabled": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "port_forward_remove".into(),
                description: "Delete a port forwarding rule by rule_id.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "rule_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "rule_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::mutating(true)),
            },
            required_profile: PermissionProfile::Operator,
        },
        RegisteredTool {
            definition: ToolDefinition {
                name: "port_forward_probe".into(),
                description: "Probe reachability and latency of an enabled port forwarding rule.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["device_id", "rule_id"],
                    "properties": {
                        "device_id": { "type": "string" },
                        "rule_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }),
                annotations: Some(ToolAnnotations::read_only()),
            },
            required_profile: PermissionProfile::Readonly,
        },
    ]
}

async fn ensure_ports_handle(
    ctx: &ToolContext<'_>,
    sess: &Arc<McpDeviceSession>,
    enable_service: bool,
) -> Result<pm_svc::Handle> {
    ensure!(
        !sess.is_assistance,
        "当前会话为远程协助连接，协议与安全边界不开放端口转发"
    );
    let existing = sess
        .ports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let handle = if let Some(h) = existing {
        h
    } else {
        let client = ctx.engine.authenticated_client()?;
        let device = ctx.engine.resolve_device(&sess.device_id).await?;
        let h = pm_svc::start(client, device, ctx.engine.media_options());
        let mut slot = sess.ports.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.as_ref() {
            prev.clone()
        } else {
            *slot = Some(h.clone());
            h
        }
    };

    if enable_service {
        handle.set_enabled(true);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            ensure!(!ctx.cancel.is_cancelled(), "端口转发连接已取消");
            let snap = handle.snapshot();
            if snap.connected {
                break;
            }
            if let Some(err) = snap.error
                && !snap.busy
            {
                bail!("端口转发服务连接失败：{err}");
            }
            if Instant::now() >= deadline {
                bail!("等待端口转发通道就绪超时");
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => bail!("端口转发连接已取消"),
                _ = tokio::time::sleep(Duration::from_millis(80)) => {}
            }
        }
    } else {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    Ok(handle)
}

pub fn port_forwards_snapshot_json(sess: &Arc<McpDeviceSession>) -> Value {
    let Some(handle) = sess.ports.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return json!({ "enabled": false, "connected": false, "rules": [] });
    };
    snapshot_to_json(&handle.snapshot())
}

fn snapshot_to_json(snap: &pm_svc::Snapshot) -> Value {
    let rules: Vec<Value> = snap
        .rules
        .iter()
        .map(|(r, s)| {
            let probe = match &s.probe {
                ProbeStatus::Unknown => json!({ "status": "unknown" }),
                ProbeStatus::Reachable { millis, http } => {
                    json!({ "status": "reachable", "rtt_ms": millis, "http": http })
                }
                ProbeStatus::Unreachable(msg) => {
                    json!({ "status": "unreachable", "error": msg })
                }
            };
            json!({
                "rule_id": r.id,
                "name": r.name,
                "protocol": r.protocol.label(),
                "local": format!("{}:{}", r.local_addr, r.local_port),
                "remote": format!("{}:{}", r.target, r.remote_port),
                "enabled": r.enabled,
                "listening": s.listening,
                "connections": s.connections,
                "total_sent": s.total_sent,
                "total_received": s.total_received,
                "error": s.error,
                "probe": probe,
            })
        })
        .collect();
    json!({
        "enabled": snap.enabled,
        "connected": snap.connected,
        "error": snap.error,
        "rules": rules,
    })
}

pub async fn dispatch(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
) -> Result<Option<CallToolResult>> {
    match name {
        "port_forward_list" => {
            let device_id = req_str(args, "device_id")?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_ports_handle(ctx, &sess, false).await?;
            Ok(Some(CallToolResult::json(snapshot_to_json(
                &handle.snapshot(),
            ))))
        }
        "port_forward_add" => {
            let device_id = req_str(args, "device_id")?;
            let rule_name = req_str(args, "name")?.to_owned();
            let proto = match opt_str(args, "protocol").unwrap_or("tcp") {
                "tcp" => Protocol::Tcp,
                "udp" => Protocol::Udp,
                other => bail!("不支持的协议 `{other}`，可选 tcp 或 udp"),
            };
            let local_addr: IpAddr = opt_str(args, "local_addr")
                .unwrap_or("127.0.0.1")
                .parse()
                .context("无效 local_addr IP 地址")?;
            let target: IpAddr = opt_str(args, "target")
                .unwrap_or("127.0.0.1")
                .parse()
                .context("无效 target IP 地址")?;
            let local_port = opt_u64(args, "local_port")
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| anyhow!("无效 local_port"))?;
            let remote_port = opt_u64(args, "remote_port")
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| anyhow!("无效 remote_port"))?;
            let enabled = opt_bool(args, "enabled").unwrap_or(true);

            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_ports_handle(ctx, &sess, enabled).await?;

            // Allocate next unused positive rule ID
            let existing = handle.snapshot();
            let next_id = existing
                .rules
                .iter()
                .map(|(r, _)| r.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            let rule = Rule {
                id: next_id,
                name: rule_name,
                local_addr,
                local_port,
                target,
                remote_port,
                enabled,
                protocol: proto,
            };
            rule.validate()?;
            handle.send(Command::Save(rule.clone()))?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/port-forwards"));
            Ok(Some(CallToolResult::json(json!({
                "rule_id": rule.id,
                "snapshot": snapshot_to_json(&handle.snapshot()),
            }))))
        }
        "port_forward_toggle" => {
            let device_id = req_str(args, "device_id")?;
            let enabled = opt_bool(args, "enabled").ok_or_else(|| anyhow!("缺少 enabled"))?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_ports_handle(ctx, &sess, enabled).await?;
            if let Some(rule_id) = opt_u64(args, "rule_id") {
                handle.send(Command::Enable(rule_id, enabled))?;
            } else {
                handle.set_enabled(enabled);
            }
            tokio::time::sleep(Duration::from_millis(180)).await;
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/port-forwards"));
            Ok(Some(CallToolResult::json(snapshot_to_json(
                &handle.snapshot(),
            ))))
        }
        "port_forward_remove" => {
            let device_id = req_str(args, "device_id")?;
            let rule_id = opt_u64(args, "rule_id").ok_or_else(|| anyhow!("缺少 rule_id"))?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_ports_handle(ctx, &sess, false).await?;
            handle.send(Command::Delete(rule_id))?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            ctx.engine
                .notify_resource_updated(format!("uuyc://sessions/{device_id}/port-forwards"));
            Ok(Some(CallToolResult::json(snapshot_to_json(
                &handle.snapshot(),
            ))))
        }
        "port_forward_probe" => {
            let device_id = req_str(args, "device_id")?;
            let rule_id = opt_u64(args, "rule_id").ok_or_else(|| anyhow!("缺少 rule_id"))?;
            let sess =
                super::session::open_via_context(ctx, device_id, SessionTier::DataOnly, false)
                    .await?;
            let handle = ensure_ports_handle(ctx, &sess, true).await?;
            handle.send(Command::Probe(rule_id))?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                tokio::time::sleep(Duration::from_millis(120)).await;
                let snap = handle.snapshot();
                if let Some((_, st)) = snap.rules.iter().find(|(r, _)| r.id == rule_id)
                    && !st.probing
                    && !matches!(st.probe, ProbeStatus::Unknown)
                {
                    return Ok(Some(CallToolResult::json(snapshot_to_json(&snap))));
                }
                if Instant::now() >= deadline {
                    return Ok(Some(CallToolResult::json(snapshot_to_json(&snap))));
                }
            }
        }
        _ => Ok(None),
    }
}
