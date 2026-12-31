//! MCP tool registry across all 9 OpenUUYC capability domains.

pub mod account;
pub mod display_system;
pub mod files;
pub mod host_diag;
pub mod input;
pub mod native_ext;
pub mod port_forward;
pub mod screen;
pub mod session;
pub mod terminal;

use crate::mcp::engine::ToolContext;
use crate::mcp::policy::{PermissionProfile, PolicyConfig};
use crate::mcp::protocol::{CallToolResult, ToolDefinition};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Deserialize)]
pub struct RegisteredTool {
    #[serde(flatten)]
    pub definition: ToolDefinition,
    pub required_profile: PermissionProfile,
}

fn all_tools() -> &'static [RegisteredTool] {
    static TOOLS: OnceLock<Vec<RegisteredTool>> = OnceLock::new();
    TOOLS
        .get_or_init(|| {
            let raw = zstd::stream::decode_all(
                include_bytes!(concat!(env!("OUT_DIR"), "/mcp_schemas.zst")).as_slice(),
            )
            .expect("embedded MCP tool schemas must decompress");
            serde_json::from_slice(&raw).expect("embedded MCP tool schemas must be valid JSON")
        })
        .as_slice()
}

pub fn list_tools(policy: &PolicyConfig) -> Vec<ToolDefinition> {
    all_tools()
        .iter()
        .filter(|t| policy.profile.allows(t.required_profile))
        .map(|t| t.definition.clone())
        .collect()
}

pub async fn call_tool(ctx: &ToolContext<'_>, name: &str, args: Value) -> Result<CallToolResult> {
    // Enforce profile boundary before dispatching to any handler.
    let Some(meta) = all_tools().iter().find(|t| t.definition.name == name) else {
        bail!("未知 MCP 工具 `{name}`");
    };
    ctx.policy.check_profile(meta.required_profile, name)?;

    if let Some(res) = Box::pin(account::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(session::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(terminal::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(files::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(port_forward::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(screen::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(input::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(display_system::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(host_diag::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }
    if let Some(res) = Box::pin(native_ext::dispatch(ctx, name, &args)).await? {
        return Ok(res);
    }

    bail!("工具 `{name}` 未找到处理器")
}

/// Helper to read a required string parameter.
pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少必填字符串参数 `{key}`"))
}

pub(crate) fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(crate) fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

pub(crate) fn opt_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

pub(crate) fn opt_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

pub(crate) fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}
