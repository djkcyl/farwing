//! `uuyc://` MCP resources and resource templates for live state inspection.

use crate::mcp::engine::McpEngine;
use crate::mcp::policy::PolicyConfig;
use crate::mcp::protocol::{ResourceContent, ResourceDefinition, ResourceTemplateDefinition};
use anyhow::{Result, bail};
use serde_json::json;

pub async fn list_resources(engine: &McpEngine) -> Vec<ResourceDefinition> {
    let mut list = vec![
        ResourceDefinition {
            uri: "uuyc://account/status".into(),
            name: "Account & Host Status".into(),
            description: Some("Current login status, local device ID, host service & MCP bridge state".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "uuyc://devices".into(),
            name: "Account Devices".into(),
            description: Some("All bound devices with online status, platform, and controllability".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "uuyc://sessions".into(),
            name: "Active MCP Sessions".into(),
            description: Some("Currently open MCP remote sessions, tiers, and GUI supervision status".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceDefinition {
            uri: "uuyc://skill".into(),
            name: "OpenUUYC Agent Skill (SKILL.md)".into(),
            description: Some("Canonical cross-client SKILL.md playbook for OpenUUYC MCP workflows, channel priority, and safety rules".into()),
            mime_type: Some("text/markdown".into()),
        },
    ];

    for sess in engine.list_sessions().await {
        list.push(ResourceDefinition {
            uri: format!("uuyc://sessions/{}/metrics", sess.device_id),
            name: format!("{} Metrics", sess.alias),
            description: Some("Real-time RTT, FPS, codec, bitrate, and connection route".into()),
            mime_type: Some("application/json".into()),
        });
        list.push(ResourceDefinition {
            uri: format!("uuyc://sessions/{}/screens", sess.device_id),
            name: format!("{} Screens", sess.alias),
            description: Some(
                "Remote monitor topology, resolutions, DPI, and virtual/super screen capabilities"
                    .into(),
            ),
            mime_type: Some("application/json".into()),
        });
    }
    list
}

pub fn list_resource_templates() -> Vec<ResourceTemplateDefinition> {
    vec![
        ResourceTemplateDefinition {
            uri_template: "uuyc://devices/{device_id}".into(),
            name: "Device Info".into(),
            description: Some("Detailed status and feature policy of a single device".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplateDefinition {
            uri_template: "uuyc://sessions/{device_id}/metrics".into(),
            name: "Session Metrics".into(),
            description: Some("Real-time transport & media metrics for an active session".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplateDefinition {
            uri_template: "uuyc://sessions/{device_id}/screens".into(),
            name: "Session Screens".into(),
            description: Some(
                "Monitor layout and display capabilities for an active session".into(),
            ),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplateDefinition {
            uri_template: "uuyc://sessions/{device_id}/terminal/{tab_id}".into(),
            name: "Terminal Screen".into(),
            description: Some(
                "Clean rendered plain-text screen of an open remote terminal tab".into(),
            ),
            mime_type: Some("text/plain".into()),
        },
        ResourceTemplateDefinition {
            uri_template: "uuyc://sessions/{device_id}/transfers".into(),
            name: "File Transfers".into(),
            description: Some("File transfer queue and byte progress for an active session".into()),
            mime_type: Some("application/json".into()),
        },
        ResourceTemplateDefinition {
            uri_template: "uuyc://sessions/{device_id}/port-forwards".into(),
            name: "Port Forwards".into(),
            description: Some("Active TCP/UDP port forwarding rules and traffic stats".into()),
            mime_type: Some("application/json".into()),
        },
    ]
}

pub async fn read_resource(
    engine: &McpEngine,
    policy: &PolicyConfig,
    uri: &str,
) -> Result<ResourceContent> {
    let path = uri
        .strip_prefix("uuyc://")
        .ok_or_else(|| anyhow::anyhow!("无效资源 URI `{uri}`（必须以 `uuyc://` 开头）"))?;

    if path == "account/status" {
        let data = crate::mcp::tools::account::account_status_json(engine).await?;
        return Ok(json_resource(uri, data));
    }

    if path == "devices" {
        let data = crate::mcp::tools::account::device_list_json(engine, policy).await?;
        return Ok(json_resource(uri, data));
    }

    if let Some(device_id) = path.strip_prefix("devices/") {
        policy.check_device(device_id)?;
        let device = engine.resolve_device(device_id).await?;
        let client = engine.authenticated_client()?;
        let data = crate::mcp::tools::account::device_to_json(&device, &client);
        return Ok(json_resource(uri, data));
    }

    if path == "sessions" {
        let sessions = engine.list_sessions().await;
        let items: Vec<_> = sessions
            .iter()
            .map(|s| crate::mcp::tools::session::session_summary_json(s))
            .collect();
        return Ok(json_resource(uri, json!({ "sessions": items })));
    }

    if path == "skill" {
        return Ok(ResourceContent {
            uri: uri.to_owned(),
            mime_type: Some("text/markdown".into()),
            text: Some(crate::mcp::config_gen::SKILL_MARKDOWN.to_owned()),
        });
    }

    if let Some(rest) = path.strip_prefix("sessions/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() < 2 {
            bail!("无效会话资源路径 `{uri}`");
        }
        let device_id = parts[0];
        policy.check_device(device_id)?;
        let sess = engine
            .get_session(device_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("设备 `{device_id}` 当前没有活跃的 MCP 会话"))?;

        match parts[1] {
            "metrics" => {
                let data = crate::mcp::tools::session::session_metrics_json(&sess);
                return Ok(json_resource(uri, data));
            }
            "screens" => {
                let data = crate::mcp::tools::screen::screens_json(&sess);
                return Ok(json_resource(uri, data));
            }
            "transfers" => {
                let data = crate::mcp::tools::files::transfers_snapshot_json(&sess);
                return Ok(json_resource(uri, data));
            }
            "port-forwards" => {
                let data = crate::mcp::tools::port_forward::port_forwards_snapshot_json(&sess);
                return Ok(json_resource(uri, data));
            }
            "terminal" if parts.len() == 3 => {
                let tab_id: u32 = parts[2]
                    .parse()
                    .map_err(|_| anyhow::anyhow!("无效终端会话编号 `{}`", parts[2]))?;
                let text = crate::mcp::tools::terminal::read_tab_plain_text(&sess, tab_id, false)?;
                return Ok(ResourceContent {
                    uri: uri.to_owned(),
                    mime_type: Some("text/plain; charset=utf-8".into()),
                    text: Some(text),
                });
            }
            _ => {}
        }
    }

    bail!("未找到资源 `{uri}`")
}

fn json_resource(uri: &str, value: serde_json::Value) -> ResourceContent {
    ResourceContent {
        uri: uri.to_owned(),
        mime_type: Some("application/json".into()),
        text: Some(serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())),
    }
}
