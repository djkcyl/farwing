//! Generators for standard MCP client JSON snippets and one-click AI setup prompts.

use crate::mcp::policy::{LocalMcpSettings, PermissionProfile};
use crate::mcp::{McpRunMode, McpTransport};
use serde_json::json;

/// Canonical cross-client Agent Skill embedded directly into `OpenUUYC.exe`.
pub const SKILL_MARKDOWN: &str = include_str!("../../skills/openuuyc/SKILL.md");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnippetOptions {
    pub transport: McpTransport,
    pub mode: McpRunMode,
    pub profile: PermissionProfile,
    pub include_device_filters: bool,
}

impl Default for SnippetOptions {
    fn default() -> Self {
        Self {
            transport: McpTransport::Stdio,
            mode: McpRunMode::Auto,
            profile: PermissionProfile::Operator,
            include_device_filters: false,
        }
    }
}

/// Resolve the clean executable path of the running `OpenUUYC.exe` without Windows `\\?\` prefixes.
pub fn current_executable_path() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| dunce::canonicalize(&p).ok().or(Some(p)))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "OpenUUYC.exe".to_owned())
}

pub fn build_cli_args(opts: &SnippetOptions, settings: &LocalMcpSettings) -> Vec<String> {
    let mut args = vec!["mcp".to_owned()];
    match opts.mode {
        McpRunMode::Auto => {}
        McpRunMode::Attach => {
            args.push("--mode".into());
            args.push("attach".into());
        }
        McpRunMode::Standalone => {
            args.push("--mode".into());
            args.push("standalone".into());
        }
        McpRunMode::GuiHost => {
            args.push("--mode".into());
            args.push("gui-host".into());
        }
    }
    if opts.profile != PermissionProfile::Operator {
        args.push("--profile".into());
        args.push(opts.profile.label().into());
    }
    if settings.video_idle_downgrade_secs != 120 {
        args.push("--video-idle-secs".into());
        args.push(settings.video_idle_downgrade_secs.to_string());
    }
    if opts.include_device_filters {
        for id in &settings.allow_devices {
            args.push("--allow-device".into());
            args.push(id.clone());
        }
        for id in &settings.deny_devices {
            args.push("--deny-device".into());
            args.push(id.clone());
        }
    }
    args
}

/// Generates a standard `mcpServers` JSON snippet compatible with Claude Desktop,
/// Cursor, Windsurf, Antigravity, Cline, Cherry Studio, etc.
pub fn build_mcp_json(
    exe_path: &str,
    opts: &SnippetOptions,
    settings: &LocalMcpSettings,
) -> String {
    let value = match opts.transport {
        McpTransport::Stdio => {
            let args = build_cli_args(opts, settings);
            json!({
                "mcpServers": {
                    "openuuyc": {
                        "command": exe_path,
                        "args": args
                    }
                }
            })
        }
        McpTransport::Http => {
            let url = format!("http://127.0.0.1:{}/mcp", settings.http_port);
            let token = if settings.http_token.is_empty() {
                "<请先在 OpenUUYC 中启用本地 HTTP 服务并生成 Token>".to_owned()
            } else {
                settings.http_token.clone()
            };
            json!({
                "mcpServers": {
                    "openuuyc": {
                        "url": url,
                        "headers": {
                            "Authorization": format!("Bearer {token}")
                        }
                    }
                }
            })
        }
    };
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}

/// Generates a ready-to-send prompt that users can paste directly into any AI client
/// (Claude Code, Codex, Cursor, Antigravity, Cline, Windsurf, etc.) so the AI configures
/// and verifies OpenUUYC MCP automatically.
pub fn build_ai_setup_prompt(
    exe_path: &str,
    opts: &SnippetOptions,
    settings: &LocalMcpSettings,
) -> String {
    let json_snippet = build_mcp_json(exe_path, opts, settings);
    let profile_desc = match opts.profile {
        PermissionProfile::Readonly => {
            "readonly（只读模式：仅查询设备、截屏、读终端、列目录与批注）"
        }
        PermissionProfile::Operator => {
            "operator（标准操作员模式：远程终端、文件传输、端口转发、远程协助连接与发文件、截屏、键鼠触摸、虚拟屏与批注；不含删文件/关机重启/强抢会话/隐私屏）"
        }
        PermissionProfile::Admin => {
            "admin（完整管理员模式：包含全部 78 个工具，含双端 OpenUUYC 原生扩展、UIA/原生 OCR、远程协助、删文件、关机/重启、强制接管、提权终端与隐私屏）"
        }
    };

    let transport_block = match opts.transport {
        McpTransport::Stdio => {
            let args = build_cli_args(opts, settings);
            let mode_note = match opts.mode {
                McpRunMode::Auto => {
                    "auto（检测到控制中心运行时自动协同共享会话并支持 GUI 实时围观/接管，未运行时自动无头独立运行）"
                }
                McpRunMode::Attach => "attach（仅协同已运行的控制中心）",
                McpRunMode::Standalone => "standalone（纯无头独立进程）",
                McpRunMode::GuiHost => {
                    "gui-host（若控制中心未运行则自动后台拉起托盘宿主再协同接入）"
                }
            };
            format!(
                "- 传输方式：stdio（本地命令行 MCP）\n\
                 - 可执行文件：`{exe_path}`\n\
                 - 启动参数：`{}`\n\
                 - 运行模式：{mode_note}",
                serde_json::to_string(&args).unwrap_or_else(|_| r#"["mcp"]"#.into())
            )
        }
        McpTransport::Http => {
            let url = format!("http://127.0.0.1:{}/mcp", settings.http_port);
            let token_note = if settings.http_enabled {
                "控制中心内置本地 Streamable HTTP 服务已开启"
            } else {
                "请确认已在 OpenUUYC「MCP 服务」页开启内置本地 HTTP 服务"
            };
            format!(
                "- 传输方式：Streamable HTTP（仅本机回环 127.0.0.1）\n\
                 - Endpoint URL：`{url}`\n\
                 - 鉴权请求头：`Authorization: Bearer {}`\n\
                 - 说明：{token_note}",
                if settings.http_token.is_empty() {
                    "<请在 OpenUUYC 中生成 Token>"
                } else {
                    settings.http_token.as_str()
                }
            )
        }
    };

    format!(
        "请帮我把本地已安装的 OpenUUYC 远程控制 MCP 服务（服务器名：`openuuyc`）配置到当前 AI 客户端中，不要覆盖我已有的其他 MCP 配置。\n\n\
         ### 连接参数\n\
         {transport_block}\n\
         - 权限档位：{profile_desc}\n\n\
         ### 标准 mcpServers JSON 参考\n\
         ```json\n\
         {json_snippet}\n\
         ```\n\n\
         ### 请按以下步骤完成\n\
         1. 自动识别你当前所在的客户端/环境（例如 Claude Desktop、Claude Code、Cursor、Windsurf、Codex、Antigravity、Cline 等），找到对应的 MCP 配置文件或配置命令，将 `openuuyc` 合并写入（保留现有其他 MCP 条目；如为 TOML/YAML 格式如 Codex `config.toml`，请按对应格式转换）。\n\
         2. 写入完成后，告诉我修改的具体配置文件路径；如果当前客户端需要重载或重启才能生效，请明确提示我。\n\
         3. 如果新配置已可立即调用，请调用 `openuuyc` 的 `account_status` 和 `device_list` 验证连通性并向我汇报结果（只读检查，不要对远端设备做任何修改）。\n\
         4. 如果当前客户端支持通用 Agent Skills（如 Antigravity `~/.gemini/config/skills/`、Claude Code `~/.claude/skills/`、Codex `~/.codex/skills/`、Cursor `.cursor/skills/` 等），可运行 `\"{exe_path}\" mcp --print-skill`（或读取 MCP 资源 `uuyc://skill`），将输出保存为 `<skills_dir>/openuuyc/SKILL.md`，让 AI 自动遵循零视频优先、同名设备消歧与远程协助安全规范。\n\
         5. 后续使用 `openuuyc` 控制自有设备时，请优先使用零视频开销的结构化通道（`terminal_exec`、`fs_*`、`port_forward_*`），仅在操作图形界面时再调用 `screen_capture` 和 `input_*`；需要远程协助他人电脑时，可调用 `assist_connect`（9 位设备码或邀请链接）并通过画面、键鼠、批注与 `clipboard_send_files` 协助排查。"
    )
}
