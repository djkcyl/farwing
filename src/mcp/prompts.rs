//! Reusable high-level MCP Prompt workflows tailored to OpenUUYC's multi-channel capabilities.

use crate::mcp::protocol::{ContentBlock, PromptArgument, PromptDefinition, PromptMessage};
use anyhow::{Result, bail};
use serde_json::Value;

pub fn list_prompts() -> Vec<PromptDefinition> {
    vec![
        PromptDefinition {
            name: "remote-troubleshoot".into(),
            description: Some(
                "Structured remote troubleshooting workflow: inspect via terminal and sanitized diagnostics first, then capture screen and highlight findings with remote annotations.".into(),
            ),
            arguments: vec![
                PromptArgument {
                    name: "device_id".into(),
                    description: Some("Target remote device ID (from device_list)".into()),
                    required: true,
                },
                PromptArgument {
                    name: "symptom".into(),
                    description: Some("Observed issue or symptom to diagnose".into()),
                    required: true,
                },
            ],
        },
        PromptDefinition {
            name: "remote-headless-gui-task".into(),
            description: Some(
                "Non-intrusive GUI automation on a dedicated virtual display so the physical monitor and user stay undisturbed.".into(),
            ),
            arguments: vec![
                PromptArgument {
                    name: "device_id".into(),
                    description: Some("Target remote Windows device ID".into()),
                    required: true,
                },
                PromptArgument {
                    name: "goal".into(),
                    description: Some("GUI task to perform on the virtual display".into()),
                    required: true,
                },
            ],
        },
        PromptDefinition {
            name: "wake-and-deploy".into(),
            description: Some(
                "End-to-end Wake-on-LAN, artifact upload, remote terminal deployment, and port-forward health verification.".into(),
            ),
            arguments: vec![
                PromptArgument {
                    name: "device_id".into(),
                    description: Some("Offline or online target device ID".into()),
                    required: true,
                },
                PromptArgument {
                    name: "local_artifact".into(),
                    description: Some("Local file or folder path to upload".into()),
                    required: true,
                },
                PromptArgument {
                    name: "remote_dir".into(),
                    description: Some("Destination directory on the remote device".into()),
                    required: true,
                },
                PromptArgument {
                    name: "service_port".into(),
                    description: Some("Remote port to forward locally for verification".into()),
                    required: false,
                },
            ],
        },
        PromptDefinition {
            name: "remote-assist-repair".into(),
            description: Some(
                "Remote assistance troubleshooting workflow for helping another person's computer via 9-digit connect ID or invite URL, respecting assistance protocol boundaries and privacy.".into(),
            ),
            arguments: vec![
                PromptArgument {
                    name: "target".into(),
                    description: Some(
                        "9-digit remote assistance connect ID or uuremote://external/assistance?... invite URL".into(),
                    ),
                    required: true,
                },
                PromptArgument {
                    name: "problem".into(),
                    description: Some("Problem description reported by the person asking for help".into()),
                    required: true,
                },
            ],
        },
    ]
}

pub fn get_prompt(name: &str, args: &Value) -> Result<(String, Vec<PromptMessage>)> {
    let get = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    match name {
        "remote-troubleshoot" => {
            let device_id = get("device_id");
            let symptom = get("symptom");
            let text = format!(
                "请使用 OpenUUYC MCP 对远端设备 `{device_id}` 排查以下问题：{symptom}\n\n\
                 执行原则：\n\
                 1. 先调用 `session_open(device_id=\"{device_id}\", tier=\"data_only\")` 建立零视频开销连接。\n\
                 2. 优先使用 `terminal_exec` 收集系统状态、进程、端口、日志与错误栈；如有需要，调用 `diag_export_remote` 拉取脱敏诊断包。\n\
                 3. 仅当问题与图形界面相关时，再调用 `screen_capture`（可开启 `grid_overlay: true`）查看画面。\n\
                 4. 如需向远端真人指出问题位置，可使用 `annotate_draw` 画框或激光笔标记，排查结束后清理批注。"
            );
            Ok((
                "Remote troubleshooting workflow".into(),
                vec![PromptMessage {
                    role: "user".into(),
                    content: ContentBlock::Text { text },
                }],
            ))
        }
        "remote-headless-gui-task" => {
            let device_id = get("device_id");
            let goal = get("goal");
            let text = format!(
                "请在远端设备 `{device_id}` 上以不干扰物理屏幕的方式完成以下 GUI 任务：{goal}\n\n\
                 执行步骤：\n\
                 1. 调用 `session_open` 并调用 `screen_list` 检查是否支持虚拟屏（`topology_support.create`）。\n\
                 2. 若支持虚拟屏，调用 `display_virtual_create(width=1920, height=1080)` 创建独立虚拟屏，并记录新屏幕的 `screen_id`。\n\
                 3. 所有 `screen_capture` 与 `input_*` 操作严格限定在该虚拟屏 `screen_id` 上执行；操作后使用 `screen_wait_change` 确认界面生效。\n\
                 4. 任务完成后调用 `input_release_all`，并调用 `display_virtual_remove` 回收临时虚拟屏。"
            );
            Ok((
                "Non-intrusive virtual display GUI workflow".into(),
                vec![PromptMessage {
                    role: "user".into(),
                    content: ContentBlock::Text { text },
                }],
            ))
        }
        "wake-and-deploy" => {
            let device_id = get("device_id");
            let artifact = get("local_artifact");
            let remote_dir = get("remote_dir");
            let port = get("service_port");
            let port_step = if port.is_empty() {
                "5. 通过 `terminal_exec` 验证服务健康状态。".to_owned()
            } else {
                format!(
                    "5. 调用 `port_forward_add` 将远端端口 `{port}` 映射到本地 `127.0.0.1`，完成验活后按需移除规则。"
                )
            };
            let text = format!(
                "请在远端设备 `{device_id}` 执行从开机到部署验证的完整流水线：\n\
                 1. 调用 `device_get(device_id=\"{device_id}\")` 检查是否在线；若离线且支持 WoL，调用 `device_power(action=\"wake\", wait_online_secs=90)` 唤醒并等待上线。\n\
                 2. 调用 `session_open(device_id=\"{device_id}\", tier=\"data_only\")`。\n\
                 3. 调用 `fs_upload` 将本地 `{artifact}` 上传到远端 `{remote_dir}`。\n\
                 4. 调用 `terminal_exec` 在远端完成解压/安装/重启服务。\n\
                 {port_step}"
            );
            Ok((
                "Wake-on-LAN and deployment pipeline".into(),
                vec![PromptMessage {
                    role: "user".into(),
                    content: ContentBlock::Text { text },
                }],
            ))
        }
        "remote-assist-repair" => {
            let target = get("target");
            let problem = get("problem");
            let connect_hint = if target.trim_start().starts_with("uuremote://") {
                format!("`assist_connect(invite_url=\"{target}\", show_gui=true)`")
            } else {
                format!(
                    "`assist_connect(connect_id=\"{target}\", show_gui=true)`（如对方提供了验证码则附带 `connect_code`）"
                )
            };
            let text = format!(
                "请使用 OpenUUYC MCP 远程协助功能协助对方排查并解决以下问题：{problem}\n\n\
                 执行步骤与安全规范：\n\
                 1. 调用 {connect_hint} 建立远程协助连接（等待对方确认或使用验证码），记录返回的 `device_id`。\n\
                 2. 远程协助模式下不可使用后台 `terminal_*`、`fs_*`、`port_forward_*`、`display_virtual_create` 或隐私屏。请以视觉观察（`screen_capture(grid_overlay=true)`）和桌面交互（`input_*`、`remote_system_action`、`clipboard_*`）为主。\n\
                 3. 如需运行命令排查，可通过 `input_key_press(['Win','r'])` 或 `remote_system_action(action='task_manager')` 打开对方桌面终端，再通过 `input_type_text` + `screen_capture` 交互排查。\n\
                 4. 如需向对方发送修复工具/脚本/配置文件，使用 `clipboard_send_files`（需对方已开启剪贴板文件复制）。\n\
                 5. 遇到密码框、UAC 提权提示或对端敏感窗口保护提示时，切勿试图绕过或索取敏感凭据；请用 `annotate_draw` 框选位置并明确提示对方亲自操作。\n\
                 6. 排查完成后，调用 `annotate_draw(action='off')` 与 `input_release_all` 清理状态，并向用户汇报结果后按需调用 `session_close`。"
            );
            Ok((
                "Remote assistance troubleshooting workflow".into(),
                vec![PromptMessage {
                    role: "user".into(),
                    content: ContentBlock::Text { text },
                }],
            ))
        }
        other => bail!("未知 Prompt 模板 `{other}`"),
    }
}
