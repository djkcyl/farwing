//! OpenUUYC native Model Context Protocol (MCP) server.
//!
//! Supports two runtime modes with identical business capabilities:
//! - GUI Bridge mode (`attach` / `auto` when Control Center is running): connects over
//!   a same-user-SID named pipe, shares `AuthenticatedClient` and `shared::Session`
//!   leases, captures directly from open GUI viewers with zero extra decoding, and
//!   provides live GUI supervision ("View Screen / Take Over / Resume / Abort").
//! - Standalone headless mode (`standalone` / `auto` fallback): runs completely
//!   headless using the saved credential store without touching the GUI mutex.

pub mod config_gen;
pub mod engine;
pub mod input_guard;
pub mod peer_ext;
pub mod policy;
pub mod prompts;
pub mod protocol;
pub mod resources;
pub mod tools;
pub mod transport;
pub mod video_tap;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum McpTransport {
    /// Standard newline-delimited JSON-RPC over stdin/stdout (default).
    #[default]
    Stdio,
    /// Loopback-only Streamable HTTP (`127.0.0.1` + Origin check + Bearer token).
    Http,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum McpRunMode {
    /// Attach to running Control Center GUI if available; otherwise run standalone headless.
    #[default]
    Auto,
    /// Strictly attach to an already-running Control Center GUI via same-user-SID pipe.
    Attach,
    /// Force standalone headless process without interacting with the GUI.
    Standalone,
    /// Ensure Control Center GUI is running in background tray, then attach to it.
    GuiHost,
}

pub struct McpCliOptions {
    pub transport: McpTransport,
    pub http_bind: Option<SocketAddr>,
    pub http_token: Option<String>,
    pub mode: McpRunMode,
    pub profile: policy::PermissionProfile,
    pub allow_devices: Vec<String>,
    pub deny_devices: Vec<String>,
    pub video_idle_secs: u64,
}

pub fn run(opts: McpCliOptions) -> Result<()> {
    let policy = policy::PolicyConfig {
        profile: opts.profile,
        allow_devices: opts.allow_devices.into_iter().collect::<BTreeSet<_>>(),
        deny_devices: opts.deny_devices.into_iter().collect::<BTreeSet<_>>(),
        video_idle_downgrade_secs: opts.video_idle_secs,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("openuuyc-mcp")
        .build()
        .context("创建 MCP Tokio 运行时失败")?;

    rt.block_on(async move {
        let shutdown = CancellationToken::new();
        let ctrl_c_stop = shutdown.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                ctrl_c_stop.cancel();
            }
        });

        let client_label = match opts.transport {
            McpTransport::Stdio => "stdio".to_owned(),
            McpTransport::Http => "http".to_owned(),
        };

        let (dispatcher, standalone_engine, bridge_client): (
            Arc<dyn engine::RequestDispatcher>,
            Option<Arc<engine::McpEngine>>,
            Option<Arc<transport::bridge::BridgeClientDispatcher>>,
        ) = match opts.mode {
            McpRunMode::Standalone => {
                let engine = engine::McpEngine::new_standalone(policy.clone())?;
                (Arc::clone(&engine) as _, Some(engine), None)
            }
            McpRunMode::Attach => {
                let bridge = transport::bridge::BridgeClientDispatcher::try_connect(
                    &client_label,
                    &policy,
                    transport::bridge::BridgeReconnectMode::AttachOnly,
                    Duration::from_millis(800),
                )?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "未检测到正在运行的 OpenUUYC 控制中心（或设置中已关闭本地 MCP 协同接入）。请先打开控制中心，或使用 `--mode auto` / `--mode standalone`。"
                    )
                })?;
                tracing::info!(
                    server_pid = bridge.server_pid(),
                    "attached to GUI Control Center MCP bridge (auto-reconnect enabled)"
                );
                let disp: Arc<dyn engine::RequestDispatcher> = Arc::new(Arc::clone(&bridge));
                (disp, None, Some(bridge))
            }
            McpRunMode::Auto => {
                let bridge = transport::bridge::BridgeClientDispatcher::new_auto(
                    &client_label,
                    &policy,
                )?;
                if bridge.is_bridge_connected() {
                    tracing::info!(
                        server_pid = bridge.server_pid(),
                        "MCP auto mode attached to running GUI Control Center (auto-reconnect enabled)"
                    );
                } else {
                    tracing::info!(
                        "MCP auto mode ready (will auto-attach when Control Center runs, otherwise standalone fallback)"
                    );
                }
                let disp: Arc<dyn engine::RequestDispatcher> = Arc::new(Arc::clone(&bridge));
                (disp, None, Some(bridge))
            }
            McpRunMode::GuiHost => {
                let bridge = if let Some(b) =
                    transport::bridge::BridgeClientDispatcher::try_connect(
                        &client_label,
                        &policy,
                        transport::bridge::BridgeReconnectMode::RelaunchGuiHost,
                        Duration::from_millis(300),
                    )? {
                    b
                } else {
                    launch_background_gui()?;
                    let deadline = std::time::Instant::now() + Duration::from_secs(12);
                    let mut connected = None;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Some(b)) =
                            transport::bridge::BridgeClientDispatcher::try_connect(
                                &client_label,
                                &policy,
                                transport::bridge::BridgeReconnectMode::RelaunchGuiHost,
                                Duration::from_millis(250),
                            )
                        {
                            connected = Some(b);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    connected.ok_or_else(|| {
                        anyhow::anyhow!("已拉起后台控制中心，但在 12 秒内未能连接 MCP 桥接管道")
                    })?
                };
                let disp: Arc<dyn engine::RequestDispatcher> = Arc::new(Arc::clone(&bridge));
                (disp, None, Some(bridge))
            }
        };

        let result = match opts.transport {
            McpTransport::Stdio => {
                transport::stdio::run_stdio(dispatcher, policy, client_label, shutdown.clone())
                    .await
            }
            McpTransport::Http => {
                let bind = opts
                    .http_bind
                    .unwrap_or_else(|| "127.0.0.1:17492".parse().unwrap());
                let bearer_token = opts
                    .http_token
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| format!("ouy_{}", uuid::Uuid::new_v4().simple()));
                transport::http::run_http(
                    dispatcher,
                    transport::http::HttpConfig {
                        bind,
                        bearer_token,
                        policy,
                    },
                    shutdown.clone(),
                )
                .await
            }
        };

        if let Some(bridge) = bridge_client {
            bridge.shutdown().await;
        }
        if let Some(engine) = standalone_engine {
            engine.shutdown().await;
        }
        result
    })
}

pub(crate) fn launch_background_gui() -> Result<()> {
    let exe = std::env::current_exe().context("解析当前可执行文件路径失败")?;
    let status = std::process::Command::new(exe)
        .args(["gui", "--background"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(err) = status {
        bail!("后台启动控制中心失败：{err}");
    }
    Ok(())
}
