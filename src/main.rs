#![cfg_attr(windows, windows_subsystem = "windows")]
#![allow(
    non_snake_case,
    reason = "The executable uses the OpenUUYC product name."
)]

use std::path::PathBuf;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use openuuyc::account::api;
use openuuyc::account::client::AuthenticatedClient;
use openuuyc::account::login;
use openuuyc::application::app;
use openuuyc::diagnostics::logging;
use openuuyc::media;
use openuuyc::session::controller;

#[derive(Parser)]
#[command(
    name = "OpenUUYC",
    version,
    about = "OpenUUYC — 第三方 UU 远程协议兼容客户端"
)]
struct Cli {
    /// 系统按 `uuremote://` 协议注册拉起的协助链接
    #[arg(value_name = "URL", hide = true)]
    link: Option<String>,
    #[arg(long, hide = true)]
    bootstrap_version: bool,
    /// 日志过滤器，例如 info、debug、trace 或 openuuyc=trace
    #[arg(long, global = true)]
    log_level: Option<String>,
    /// 指定诊断日志文件（默认写入用户日志目录并自动轮转）
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    #[cfg(windows)]
    #[command(hide = true)]
    WolConfigure {
        #[arg(long)]
        interface: String,
        #[arg(long)]
        mac: String,
    },
    /// 使用当前程序包更新已安装版本
    #[cfg(windows)]
    Update {
        /// 不显示更新窗口；需要管理员权限时仍请求 Windows UAC
        #[arg(long)]
        silent: bool,
        /// 禁止请求提权，权限不足时返回 740（用于无人值守脚本）
        #[arg(long, requires = "silent")]
        no_elevate: bool,
        /// 更新完成后自动重新打开控制中心界面
        #[arg(long, hide = true, requires = "silent")]
        relaunch_gui: bool,
        #[arg(long, hide = true, requires = "silent")]
        allow_downgrade: bool,
        #[arg(long, hide = true, requires = "silent")]
        preserve_pause: bool,
        #[arg(long, hide = true, requires = "silent")]
        elevated_worker: bool,
        #[arg(long, hide = true, requires = "silent")]
        owner: Option<String>,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    ApplyServiceUpdate {
        #[arg(long)]
        owner: String,
        #[arg(long)]
        stage: String,
        #[arg(long)]
        wait_pid: Option<u32>,
        #[arg(long)]
        resume: bool,
        #[arg(long)]
        relaunch_session: Option<u32>,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    Notification { uri: String },
    /// 打开卸载窗口，选择是否保留驱动和本机数据
    #[cfg(windows)]
    Uninstall {
        #[arg(long, hide = true)]
        parent: Option<u32>,
        #[arg(long, hide = true)]
        elevated_worker: bool,
        #[command(flatten)]
        removal: openuuyc::application::RemovalOptions,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    Service,
    #[cfg(windows)]
    #[command(hide = true)]
    HostResident {
        #[arg(long)]
        parent: u32,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    InputAgent {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        parent: u32,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    CaptureAgent {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        parent: u32,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    TerminalDaemon {
        #[arg(long)]
        elevated: bool,
    },
    #[cfg(windows)]
    #[command(hide = true)]
    Component {
        #[arg(value_enum)]
        component: openuuyc::application::ComponentKind,
        #[arg(value_enum)]
        operation: openuuyc::application::ComponentOperation,
        #[arg(long)]
        allow_sas: bool,
        #[arg(long)]
        owner: Option<String>,
        #[command(flatten)]
        removal: openuuyc::application::RemovalOptions,
    },
    /// 登录界面被控服务（由 systemd 与控制中心调用）
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// 登录界面向被控服务申请授权（由 GDM 登录界面启动）
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    GreeterGrant,
    #[command(hide = true)]
    DisplayRecovery { token: String },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    PrivacyRecovery,
    #[command(hide = true)]
    ProbeEncoders {
        #[arg(long)]
        adapter: u64,
        #[arg(long)]
        vendor: u32,
        #[arg(long)]
        gpu_compatibility: bool,
        #[arg(long)]
        software: bool,
    },
    #[command(hide = true)]
    PluginVideoHost,

    #[command(hide = true)]
    PluginHost { manifest: PathBuf },
    /// 打开完整图形设备中心
    Gui {
        #[arg(long)]
        background: bool,
        #[arg(long, hide = true)]
        service_launched: bool,
        /// 初始码流帧率：auto、144、90、60 或 30
        #[arg(long)]
        fps: Option<media::FrameRateChoice>,
        /// 格式：auto、prefer-av1/prefer-hevc/prefer-h264；h264/h265/av1 为仅使用
        #[arg(long)]
        codec: Option<media::CodecPreference>,
        /// 是否优先使用平台原生硬件解码器
        #[arg(long, action = clap::ArgAction::Set)]
        hardware_decode: Option<bool>,
        /// 传输策略：auto、p2p 或 relay
        #[arg(long)]
        transport: Option<media::TransportChoice>,
    },
    /// 恢复保存的登录态，或进行二维码登录
    Login,
    /// 以适合脚本处理的文本格式列出设备
    Devices,
    /// 启动 OpenUUYC 原生 Model Context Protocol (MCP) 服务端
    Mcp {
        /// MCP 传输方式：stdio（默认，标准输入输出）或 http（仅回环 Streamable HTTP）
        #[arg(long, value_enum, default_value_t = openuuyc::mcp::McpTransport::Stdio)]
        transport: openuuyc::mcp::McpTransport,
        /// Streamable HTTP 监听地址（强制仅允许 127.0.0.1 / [::1]）
        #[arg(long)]
        http_bind: Option<std::net::SocketAddr>,
        /// Streamable HTTP 鉴权 Bearer Token（省略则每次启动随机生成并输出到 stderr）
        #[arg(long)]
        http_token: Option<String>,
        /// 运行模式：auto（默认，优先协同已运行控制中心）、attach、standalone、gui-host
        #[arg(long, value_enum, default_value_t = openuuyc::mcp::McpRunMode::Auto)]
        mode: openuuyc::mcp::McpRunMode,
        /// 权限档位：readonly / operator（默认） / admin
        #[arg(long, value_enum, default_value_t = openuuyc::mcp::policy::PermissionProfile::Operator)]
        profile: openuuyc::mcp::policy::PermissionProfile,
        /// 仅允许访问指定的设备 ID（可多次指定）
        #[arg(long = "allow-device")]
        allow_devices: Vec<String>,
        /// 禁止访问指定的设备 ID（可多次指定，优先级高于白名单）
        #[arg(long = "deny-device")]
        deny_devices: Vec<String>,
        /// 无头视频空闲多少秒后自动降级回 data_only 释放远端编码器（0 表示禁用）
        #[arg(long, default_value_t = 120)]
        video_idle_secs: u64,
        /// 输出内置通用 Agent Skill（SKILL.md）内容到标准输出后退出
        #[arg(long)]
        print_skill: bool,
    },
    /// 打开指定设备的观看窗口，关闭窗口或按 Ctrl+C 退出
    Connect {
        /// 设备的完整名称（必须唯一且完全匹配）
        #[arg(required_unless_present = "device_id", conflicts_with = "device_id")]
        device: Option<String>,
        /// 按已核实的设备 ID 选择目标，避免重复或变化的别名选错设备
        #[arg(long)]
        device_id: Option<String>,
        /// 静音启动，只影响本地播放
        #[arg(long)]
        mute: bool,
        /// 仅接收远端声音，不显示或控制画面
        #[arg(long)]
        audio_only: bool,
        /// 码流帧率：auto、144、90、60 或 30
        #[arg(long)]
        fps: Option<media::FrameRateChoice>,
        /// 格式：auto、prefer-av1/prefer-hevc/prefer-h264；h264/h265/av1 为仅使用
        #[arg(long)]
        codec: Option<media::CodecPreference>,
        /// 是否优先使用平台原生硬件解码器
        #[arg(long, action = clap::ArgAction::Set)]
        hardware_decode: Option<bool>,
        /// 传输策略：auto、p2p 或 relay
        #[arg(long)]
        transport: Option<media::TransportChoice>,
        /// 设备被残留会话占用时强制接管（断开现有连接）
        #[arg(long)]
        force_takeover: bool,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand, Clone, Copy)]
enum ServiceAction {
    /// 运行服务（systemd 单元）
    Run,
    /// 服务的子进程：在登录界面上被控
    Host,
    /// 以 root 安装并启用，属主是发起的用户
    Install,
    /// 以 root 停用并卸载
    Uninstall,
    /// 属主：查看服务状态
    Status,
    /// 属主：开启登录界面被控（先同步当前账号）
    Enable,
    /// 属主：关闭登录界面被控
    Disable,
}

#[cfg(target_os = "linux")]
fn unattended_role(command: &Commands) -> Option<openuuyc::application::UnattendedRole> {
    use openuuyc::application::UnattendedRole;
    match command {
        Commands::Service { action } => Some(match action {
            ServiceAction::Run => UnattendedRole::Run,
            ServiceAction::Host => UnattendedRole::Host,
            ServiceAction::Install => UnattendedRole::Install,
            ServiceAction::Uninstall => UnattendedRole::Uninstall,
            ServiceAction::Status => UnattendedRole::Status,
            ServiceAction::Enable => UnattendedRole::Configure(true),
            ServiceAction::Disable => UnattendedRole::Configure(false),
        }),
        Commands::GreeterGrant => Some(UnattendedRole::GreeterGrant),
        _ => None,
    }
}

/// panic 也写进日志文件。默认钩子只打到 stderr，而桌面会话里 stderr 进
/// journal，常被别的程序刷屏限流吞掉，进程突然消失就查不到原因。默认钩子
/// 照样运行，终端里看到的输出不变。
fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<非文本 panic>");
        let thread = std::thread::current();
        tracing::error!(
            target: "openuuyc",
            thread = thread.name().unwrap_or("<unnamed>"),
            location = %info
                .location()
                .map_or_else(|| "<unknown>".to_owned(), ToString::to_string),
            message,
            backtrace = %std::backtrace::Backtrace::force_capture(),
            "thread panicked"
        );
        default_hook(info);
    }));
}

fn harden_dll_search_path() {
    #[cfg(windows)]
    {
        use windows::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
        };
        unsafe {
            let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        }
    }
}
fn main() -> Result<()> {
    harden_dll_search_path();
    openuuyc::application::bootstrap::initialize()?;
    let parsed = parse_cli();

    if !parsed
        .as_ref()
        .is_ok_and(|cli| cli.command.as_ref().is_some_and(internal_role))
    {
        attach_parent_console();
    }
    let cli = parsed.unwrap_or_else(|error| error.exit());
    if cli.bootstrap_version {
        println!("1");
        return Ok(());
    }
    let link = cli.link.clone();
    let command = cli.command.unwrap_or(Commands::Gui {
        background: false,
        service_launched: false,
        fps: None,
        codec: None,
        hardware_decode: None,
        transport: None,
    });

    #[cfg(windows)]
    if let Commands::Notification { uri } = &command {
        return app::notification_activation(uri);
    }
    #[cfg(target_os = "linux")]
    if matches!(&command, Commands::PrivacyRecovery) {
        return openuuyc::application::privacy_recovery();
    }
    if let Commands::ProbeEncoders {
        adapter,
        vendor,
        gpu_compatibility,
        software,
    } = &command
    {
        return openuuyc::application::probe_encoders(
            *adapter,
            *vendor,
            *gpu_compatibility,
            *software,
        );
    }
    if matches!(command, Commands::Gui { .. }) && openuuyc::application::route_installed_gui()? {
        openuuyc::application::bootstrap::handoff();
        return Ok(());
    }
    let _instance = if matches!(command, Commands::Gui { .. }) {
        let activation = match (link.as_deref(), &command) {
            // 链接是用户点出来的，哪怕这次是后台启动也得把窗口叫出来。
            (Some(uri), _) => app::instance::Activation::Link(uri),
            (
                None,
                Commands::Gui {
                    background: true, ..
                },
            ) => app::instance::Activation::Quiet,
            (None, _) => app::instance::Activation::Show,
        };
        match app::instance::acquire(activation)? {
            app::instance::Acquired::Primary(instance) => Some(instance),
            app::instance::Acquired::Existing => {
                openuuyc::application::bootstrap::handoff();
                return Ok(());
            }
            app::instance::Acquired::ElevatedPresent => {
                openuuyc::application::bootstrap::handoff();
                if matches!(activation, app::instance::Activation::Quiet) {
                    let _logging =
                        logging::init(cli.log_level.as_deref(), cli.log_file.as_deref())?;
                    app::instance::run_elevated_companion_user_backend();
                }
                return Ok(());
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    let uninstalling = matches!(command, Commands::Uninstall { .. });
    #[cfg(target_os = "linux")]
    let uninstalling = {
        let role = unattended_role(&command);
        if let Some(role) = role {
            role.begin();
        }
        role.is_some_and(|role| !role.logs())
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let uninstalling = false;
    let _logging = if uninstalling {
        None
    } else {
        Some(logging::init(
            cli.log_level.as_deref(),
            cli.log_file.as_deref(),
        )?)
    };
    tracing::info!(
        target: "openuuyc",
        version = env!("CARGO_PKG_VERSION"),
        build = option_env!("OPENUUYC_BUILD_CODE").unwrap_or(""),
        "application started"
    );
    log_panics();

    #[cfg(windows)]
    if let Commands::Update {
        silent,
        no_elevate,
        relaunch_gui,
        allow_downgrade,
        preserve_pause,
        elevated_worker,
        owner,
    } = command
    {
        if !silent {
            return openuuyc::application::update_application(
                false, false, false, false, false, false, None,
            )
            .map(|_| ());
        }
        let result = openuuyc::application::update_application(
            silent,
            no_elevate,
            relaunch_gui,
            allow_downgrade,
            preserve_pause,
            elevated_worker,
            owner,
        );
        let code = match result {
            Ok(false) => {
                println!("更新完成");
                0
            }
            Ok(true) => {
                println!("更新完成，需要重启 Windows；未自动重启");
                3010
            }
            Err(error) => {
                tracing::error!(error=%format!("{error:#}"), "application update failed");
                eprintln!("更新失败：{error:#}");
                openuuyc::application::update_error_code(&error)
            }
        };
        drop(_logging);
        std::process::exit(code);
    }

    #[cfg(windows)]
    if let Commands::ApplyServiceUpdate {
        owner,
        stage,
        wait_pid,
        resume,
        relaunch_session,
    } = command
    {
        let result = openuuyc::application::apply_service_update(
            owner,
            stage,
            wait_pid,
            resume,
            relaunch_session,
        );
        let code = match result {
            Ok(false) => 0,
            Ok(true) => 3010,
            Err(error) => {
                tracing::error!(error=%format!("{error:#}"), "service auto-update failed");
                openuuyc::application::update_error_code(&error)
            }
        };
        drop(_logging);
        std::process::exit(code);
    }

    #[cfg(windows)]
    if let Commands::Component {
        component,
        operation,
        allow_sas,
        owner,
        removal,
    } = command
    {
        let result = openuuyc::application::component_operation(
            component,
            operation,
            allow_sas,
            owner.as_deref(),
            removal,
        );
        let reboot = match result {
            Ok(reboot) => reboot,
            Err(error) => {
                drop(_logging);
                if let Some(code) = openuuyc::application::component_error_code(&error) {
                    std::process::exit(code);
                }
                return Err(error);
            }
        };
        drop(_logging);
        if removal.remove_data && !reboot {
            openuuyc::application::purge_machine_data()?;
        }
        if reboot {
            std::process::exit(3010);
        }
        return Ok(());
    }
    let result = match command {
        #[cfg(windows)]
        Commands::WolConfigure { interface, mac } => {
            openuuyc::application::configure_wol(interface, mac)
        }
        #[cfg(windows)]
        Commands::Update { .. } => unreachable!(),
        #[cfg(windows)]
        Commands::ApplyServiceUpdate { .. } => unreachable!(),
        #[cfg(windows)]
        Commands::Uninstall {
            parent,
            elevated_worker,
            removal,
        } => {
            if elevated_worker {
                let result = openuuyc::application::uninstall_application(parent, true, removal);
                let code = match result {
                    Ok(false) => 0,
                    Ok(true) => 3010,
                    Err(error) => {
                        tracing::error!(error=%format!("{error:#}"), "elevated application uninstall failed");
                        openuuyc::application::update_error_code(&error)
                    }
                };
                drop(_logging);
                std::process::exit(code);
            }
            openuuyc::application::uninstall_application(parent, false, removal).map(|_| ())
        }
        #[cfg(windows)]
        Commands::Component { .. } => unreachable!(),
        #[cfg(windows)]
        Commands::Service => openuuyc::application::host_service(),
        #[cfg(windows)]
        Commands::HostResident { parent } => openuuyc::application::host_resident(parent),
        #[cfg(windows)]
        Commands::InputAgent { pipe, parent } => openuuyc::application::input_agent(&pipe, parent),
        #[cfg(windows)]
        Commands::CaptureAgent { pipe, parent } => {
            openuuyc::application::capture_agent(&pipe, parent)
        }
        #[cfg(windows)]
        Commands::TerminalDaemon { elevated } => openuuyc::application::terminal_daemon(elevated),
        #[cfg(target_os = "linux")]
        Commands::Service { .. } | Commands::GreeterGrant => {
            openuuyc::application::unattended(unattended_role(&command).expect("unattended role"))
        }
        Commands::DisplayRecovery { token } => openuuyc::application::display_recovery(&token),
        #[cfg(target_os = "linux")]
        Commands::PrivacyRecovery => openuuyc::application::privacy_recovery(),
        Commands::ProbeEncoders { .. } => {
            unreachable!("encoder probe worker is handled before application startup")
        }
        Commands::PluginVideoHost => openuuyc::plugins::video::host(),
        #[cfg(windows)]
        Commands::Notification { .. } => {
            unreachable!("notification activation is handled before application startup")
        }

        Commands::PluginHost { manifest } => openuuyc::plugins::host(&manifest),
        Commands::Gui {
            background,
            service_launched,
            fps,
            codec,
            hardware_decode,
            transport,
        } => {
            let (mut options, startup_warning) = match media::preferences::load() {
                Ok(options) => (options, None),
                Err(error) => (
                    Default::default(),
                    Some(format!("读取编解码设置失败，暂用默认设置：{error:#}")),
                ),
            };
            if let Some(fps) = fps {
                options.frame_rate = fps;
            }
            if let Some(codec) = codec {
                options.codec = codec;
            }
            if let Some(hardware) = hardware_decode {
                options.decoder.mode =
                    media::selection::DecoderPreference::from_hardware(hardware).mode;
            }
            if let Some(transport) = transport {
                options.transport = transport;
            }
            app::run(app::GuiOptions {
                background,
                resume_resident: !service_launched,
                media: options,
                startup_warning,
                link,
            })
        }
        Commands::Login => {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(login::interactive_login())?;
            Ok(())
        }
        Commands::Devices => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(print_devices()),
        Commands::Mcp {
            transport,
            http_bind,
            http_token,
            mode,
            profile,
            allow_devices,
            deny_devices,
            video_idle_secs,
            print_skill,
        } => {
            if print_skill {
                use std::io::Write;
                let mut out = std::io::stdout().lock();
                out.write_all(openuuyc::mcp::config_gen::SKILL_MARKDOWN.as_bytes())?;
                out.flush()?;
                return Ok(());
            }
            openuuyc::mcp::run(openuuyc::mcp::McpCliOptions {
                transport,
                http_bind,
                http_token,
                mode,
                profile,
                allow_devices,
                deny_devices,
                video_idle_secs,
            })
        }
        Commands::Connect {
            device,
            device_id,
            mute,
            audio_only,
            fps,
            codec,
            hardware_decode,
            transport,
            force_takeover,
        } => {
            let mut options = media::preferences::load()?;
            options.audio_only = audio_only;
            options.muted = mute;
            if let Some(fps) = fps {
                options.frame_rate = fps;
            }
            if let Some(codec) = codec {
                options.codec = codec;
            }
            if let Some(hardware) = hardware_decode {
                options.decoder.mode =
                    media::selection::DecoderPreference::from_hardware(hardware).mode;
            }
            if let Some(transport) = transport {
                options.transport = transport;
            }
            openuuyc::build_io_runtime("openuuyc-connect")?.block_on(connect_device(
                device,
                options,
                device_id,
                force_takeover,
            ))
        }
    };
    match &result {
        Ok(()) => tracing::info!(target: "openuuyc", "application exited"),
        Err(error) => {
            tracing::error!(target: "openuuyc", error = %format_args!("{error:#}"), "application stopped with an error");
        }
    }
    drop(_instance);
    #[cfg(target_os = "linux")]
    if result.is_ok() {
        drop(_logging);
        openuuyc::application::relaunch_after_resume()?;
    }
    #[cfg(windows)]
    if result.is_ok() && openuuyc::application::take_installed_handoff() {
        openuuyc::application::launch_installed([std::ffi::OsString::from("gui")])?;
    }
    result
}

/// Roles the executable starts itself in, which report to their parent
/// rather than to a console of their own.
fn internal_role(command: &Commands) -> bool {
    match command {
        Commands::PluginHost { .. }
        | Commands::PluginVideoHost
        | Commands::DisplayRecovery { .. }
        | Commands::ProbeEncoders { .. }
        | Commands::Mcp {
            print_skill: false, ..
        } => true,
        #[cfg(target_os = "linux")]
        Commands::Service { .. } | Commands::GreeterGrant | Commands::PrivacyRecovery => true,
        #[cfg(windows)]
        Commands::Notification { .. }
        | Commands::Component { .. }
        | Commands::ApplyServiceUpdate { .. }
        | Commands::Service
        | Commands::HostResident { .. }
        | Commands::InputAgent { .. }
        | Commands::CaptureAgent { .. }
        | Commands::TerminalDaemon { .. } => true,
        _ => false,
    }
}

/// 协议注册把链接当作第一个参数交给程序，所以根上有一个位置参数。子命令名
/// 要优先当子命令，否则 `OpenUUYC gui` 会被读成一条链接。
fn parse_cli() -> std::result::Result<Cli, clap::Error> {
    use clap::{CommandFactory, FromArgMatches};
    let args: Vec<_> = std::env::args_os().collect();
    let has_link = args.iter().skip(1).any(|a| {
        a.to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("uuremote:")
    });
    // An OS protocol activation is a single argument, never a second command.
    // Clap diagnostics must not echo an invite or its verification code.
    if has_link && args.len() != 2 {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::InvalidValue,
            "协助链接启动参数无效",
        ));
    }
    let matches = Cli::command()
        .subcommand_precedence_over_arg(true)
        .try_get_matches_from(args)
        .map_err(|error| {
            if has_link {
                clap::Error::raw(clap::error::ErrorKind::InvalidValue, "协助链接启动参数无效")
            } else {
                error
            }
        })?;
    let cli = Cli::from_arg_matches(&matches)?;
    if let Some(link) = cli.link.as_deref()
        && !link.to_ascii_lowercase().starts_with("uuremote:")
    {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::InvalidSubcommand,
            format!("未知命令或无效协助链接：{link}\n使用 `OpenUUYC --help` 查看可用命令\n"),
        ));
    }
    Ok(cli)
}

fn attach_parent_console() {
    // Attach before printing clap output. Explorer has no parent console;
    // inherited STARTF_USESTDHANDLES pipes/files remain redirected on attach.
    // Never allocate a console just for launching the device center or viewer.
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
    // A Linux process is started from its terminal and keeps those streams.
}

async fn connect_device(
    device: Option<String>,
    options: media::ConnectionMediaOptions,
    device_id: Option<String>,
    force_takeover: bool,
) -> Result<()> {
    controller::run_saved_viewer_window(
        device.unwrap_or_else(|| device_id.clone().expect("clap requires a target")),
        options,
        device_id,
        force_takeover,
    )
    .await
}

async fn print_devices() -> Result<()> {
    let client = AuthenticatedClient::from_saved_session()?;
    let devices = client.list_devices().await;
    client.close().await;
    let devices = devices?;

    println!("当前虚拟设备：");
    print_device(None, &devices.current_device);
    println!("\n我的设备：");
    for (index, device) in devices.my_binded_devices.iter().enumerate() {
        print_device(Some(index + 1), device);
    }
    if devices.my_binded_devices.is_empty() {
        println!("  （无）");
    }
    Ok(())
}

fn print_device(index: Option<usize>, device: &api::DeviceInfo) {
    let prefix = index.map_or_else(|| "  ".to_owned(), |value| format!("  [{value}] "));
    println!(
        "{prefix}{} [{}] — {}，{}，可控 {}，会话参与者 {}",
        device.alias,
        device.device_id,
        device.status_label(),
        device.platform_label(),
        if device.controlled_support && device.controllable {
            "是"
        } else {
            "否"
        },
        device.participant_count()
    );
}
