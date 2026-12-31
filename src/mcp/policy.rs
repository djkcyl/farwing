//! MCP permission profiles, device scope allow/deny filtering, local settings persistence,
//! and redacted structured audit logging.

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum PermissionProfile {
    /// Read-only inspection: devices, status, screen capture, read terminal, list files,
    /// list port forwards, read diagnostics, visual annotations.
    Readonly,
    /// Standard daily automation (default): terminal execution, file upload/download,
    /// port forwarding, keyboard/mouse/touch/clipboard, display & virtual screen management.
    #[default]
    Operator,
    /// High-privilege actions: remote file deletion, shutdown/reboot, forced session takeover,
    /// elevated remote terminal, privacy screen / monitor off, local host control mutations.
    Admin,
}

impl PermissionProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Readonly => "readonly",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    pub fn allows(self, required: Self) -> bool {
        self >= required
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PolicyConfig {
    pub profile: PermissionProfile,
    /// When non-empty, only these device IDs may be accessed.
    pub allow_devices: BTreeSet<String>,
    /// Explicitly forbidden device IDs (takes precedence over allow_devices).
    pub deny_devices: BTreeSet<String>,
    /// Idle timeout (seconds) before visual/interactive video leases automatically downgrade
    /// back to data-only to save remote GPU/bandwidth. 0 disables auto-downgrade.
    #[serde(default = "default_video_idle_secs")]
    pub video_idle_downgrade_secs: u64,
}

fn default_video_idle_secs() -> u64 {
    120
}

impl PolicyConfig {
    pub fn check_profile(&self, required: PermissionProfile, action: &str) -> Result<()> {
        if self.profile.allows(required) {
            Ok(())
        } else {
            bail!(
                "权限不足：操作 `{action}` 需要 `{}` 权限档位，当前为 `{}`（启动时请传入 `--profile {}`）",
                required.label(),
                self.profile.label(),
                required.label()
            )
        }
    }

    pub fn check_device(&self, device_id: &str) -> Result<()> {
        if self.deny_devices.contains(device_id) {
            bail!("设备 `{device_id}` 在 MCP 黑名单（--deny-device）中，已拒绝访问");
        }
        if !self.allow_devices.is_empty() && !self.allow_devices.contains(device_id) {
            bail!("设备 `{device_id}` 不在 MCP 白名单（--allow-device）中，已拒绝访问");
        }
        Ok(())
    }

    /// Combines a server-side policy with a bridge client's requested policy by taking the
    /// stricter intersection (minimum profile, union of denies, intersection of allows).
    pub fn intersect(&self, other: &Self) -> Self {
        let profile = self.profile.min(other.profile);
        let mut deny_devices = self.deny_devices.clone();
        deny_devices.extend(other.deny_devices.iter().cloned());
        let allow_devices = match (
            self.allow_devices.is_empty(),
            other.allow_devices.is_empty(),
        ) {
            (true, true) => BTreeSet::new(),
            (false, true) => self.allow_devices.clone(),
            (true, false) => other.allow_devices.clone(),
            (false, false) => self
                .allow_devices
                .intersection(&other.allow_devices)
                .cloned()
                .collect(),
        };
        let video_idle_downgrade_secs = match (
            self.video_idle_downgrade_secs,
            other.video_idle_downgrade_secs,
        ) {
            (0, x) | (x, 0) => x,
            (a, b) => a.min(b),
        };
        Self {
            profile,
            allow_devices,
            deny_devices,
            video_idle_downgrade_secs,
        }
    }
}

/// Persistent local GUI preferences for OpenUUYC MCP integration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalMcpSettings {
    /// Whether the Control Center exposes the same-user-SID named pipe bridge.
    pub gui_bridge_enabled: bool,
    /// Upper-bound permission profile applied to GUI bridge & built-in HTTP access.
    pub default_profile: PermissionProfile,
    /// Optional device ID allowlist (empty = allow all devices except denylist).
    pub allow_devices: BTreeSet<String>,
    /// Explicit device ID denylist (takes precedence over allowlist).
    pub deny_devices: BTreeSet<String>,
    /// Idle seconds before headless MCP video leases auto-downgrade to data_only (0 = disabled).
    pub video_idle_downgrade_secs: u64,
    /// Whether the Control Center also runs a loopback-only Streamable HTTP MCP server.
    pub http_enabled: bool,
    /// Loopback port for the built-in Streamable HTTP server (`127.0.0.1:<port>/mcp`).
    pub http_port: u16,
    /// Bearer token for the built-in Streamable HTTP server (auto-generated when empty).
    pub http_token: String,
}

impl Default for LocalMcpSettings {
    fn default() -> Self {
        Self {
            gui_bridge_enabled: true,
            default_profile: PermissionProfile::Operator,
            allow_devices: BTreeSet::new(),
            deny_devices: BTreeSet::new(),
            video_idle_downgrade_secs: default_video_idle_secs(),
            http_enabled: false,
            http_port: 17492,
            http_token: String::new(),
        }
    }
}

impl LocalMcpSettings {
    pub fn to_policy_config(&self) -> PolicyConfig {
        PolicyConfig {
            profile: self.default_profile,
            allow_devices: self.allow_devices.clone(),
            deny_devices: self.deny_devices.clone(),
            video_idle_downgrade_secs: self.video_idle_downgrade_secs,
        }
    }

    pub fn ensure_http_token(&mut self) -> bool {
        if self.http_token.trim().is_empty() {
            self.http_token = generate_http_token();
            true
        } else {
            false
        }
    }
}

pub fn generate_http_token() -> String {
    format!("ouy_{}", uuid::Uuid::new_v4().simple())
}

#[derive(Clone, Debug, Deserialize)]
pub struct AuditEntry {
    pub ts: String,
    #[serde(default)]
    pub client: String,
    pub tool: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub summary: String,
}

pub fn audit_log_path() -> Result<PathBuf> {
    Ok(settings_dir()?.join("logs").join("mcp-audit.jsonl"))
}

pub fn read_recent_audit_entries(limit: usize) -> Vec<AuditEntry> {
    let Ok(path) = audit_log_path() else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<AuditEntry> = content
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(limit)
        .filter_map(|line| serde_json::from_slice::<AuditEntry>(line.as_bytes()).ok())
        .collect();
    // Already newest-first
    entries.truncate(limit);
    entries
}

pub fn open_audit_directory() -> Result<()> {
    let path = audit_log_path()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).context("创建 MCP 审计日志目录失败")?;
        crate::diagnostics::logging::open_folder(dir)?;
    }
    Ok(())
}

fn settings_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .context("无法解析当前用户的本地应用数据目录")?;
    Ok(base.join("OpenUUYC"))
}

fn settings_path() -> Result<PathBuf> {
    Ok(settings_dir()?.join("mcp-settings.json"))
}

pub fn load_local_settings() -> LocalMcpSettings {
    let Ok(path) = settings_path() else {
        return LocalMcpSettings::default();
    };
    let Ok(bytes) = fs::read(path) else {
        return LocalMcpSettings::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save_local_settings(settings: &LocalMcpSettings) -> Result<()> {
    let dir = settings_dir()?;
    fs::create_dir_all(&dir).context("创建 MCP 设置目录失败")?;
    let path = dir.join("mcp-settings.json");
    let tmp = dir.join(format!(
        "mcp-settings.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let bytes = serde_json::to_vec_pretty(settings)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path).context("原子保存 MCP 设置失败")?;
    }
    Ok(())
}

/// Structured, secret-redacted local JSONL audit log for MCP tool calls.
pub struct AuditLogger {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "connect_code",
    "invite_url",
    "url",
    "link",
    "code",
    "token",
    "secret",
    "authorization",
    "bearer",
    "cookie",
    "text",
    "data",
    "stdin",
];

impl AuditLogger {
    pub fn open_default() -> Self {
        let path = settings_dir()
            .ok()
            .map(|dir| dir.join("logs").join("mcp-audit.jsonl"));
        if let Some(p) = &path
            && let Some(parent) = p.parent()
        {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn record(
        &self,
        client_label: &str,
        tool: &str,
        device_id: Option<&str>,
        args: &Value,
        ok: bool,
        elapsed_ms: u64,
        summary: &str,
    ) {
        let Some(path) = &self.path else {
            return;
        };
        let sanitized = sanitize_args(args);
        let entry = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "pid": std::process::id(),
            "client": client_label,
            "tool": tool,
            "device_id": device_id,
            "args": sanitized,
            "ok": ok,
            "elapsed_ms": elapsed_ms,
            "summary": truncate_str(summary, 512),
        });
        let Ok(line) = serde_json::to_string(&entry) else {
            return;
        };
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{line}");
        }
    }
}

pub fn sanitize_args(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_KEYS.iter().any(|s| {
                    lower == *s
                        || lower.contains("password")
                        || lower.contains("token")
                        || lower.contains("secret")
                }) {
                    let meta = match v {
                        Value::String(s) => format!("[REDACTED len={}]", s.len()),
                        _ => "[REDACTED]".to_owned(),
                    };
                    out.insert(k.clone(), Value::String(meta));
                } else {
                    out.insert(k.clone(), sanitize_args(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().take(32).map(sanitize_args).collect()),
        Value::String(s) if s.len() > 256 => {
            Value::String(format!("{}…[len={}]", truncate_str(s, 128), s.len()))
        }
        other => other.clone(),
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
