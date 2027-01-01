#![windows_subsystem = "windows"]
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
    #[command(hide = true)]
    WolConfigure {
        #[arg(long)]
        interface: String,
        #[arg(long)]
        mac: String,
    },
    /// 使用当前程序包更新已安装版本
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
    #[command(hide = true)]
    Notification { uri: String },
    /// 打开卸载窗口，选择是否保留驱动和本机数据
    Uninstall {
        #[arg(long, hide = true)]
        parent: Option<u32>,
        #[arg(long, hide = true)]
        elevated_worker: bool,
        #[command(flatten)]
        removal: openuuyc::application::RemovalOptions,
    },
    #[command(hide = true)]
    Service,
    #[command(hide = true)]
    HostResident {
        #[arg(long)]
        parent: u32,
    },
    #[command(hide = true)]
    InputAgent {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        parent: u32,
    },
    #[command(hide = true)]
    CaptureAgent {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        parent: u32,
    },
    #[command(hide = true)]
    TerminalDaemon {
        #[arg(long)]
        elevated: bool,
    },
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
    #[command(hide = true)]
    DisplayRecovery { token: String },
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
    },
}

fn harden_dll_search_path() {
    use windows::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
    };
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

fn main() -> Result<()> {
    harden_dll_search_path();
    openuuyc::application::bootstrap::initialize()?;
    let parsed = parse_cli();

    if !parsed.as_ref().is_ok_and(|cli| {
        matches!(
            &cli.command,
            Some(
                Commands::PluginHost { .. }
                    | Commands::Notification { .. }
                    | Commands::PluginVideoHost
                    | Commands::DisplayRecovery { .. }
                    | Commands::ProbeEncoders { .. }
                    | Commands::Component { .. }
                    | Commands::ApplyServiceUpdate { .. }
                    | Commands::Service
                    | Commands::HostResident { .. }
                    | Commands::InputAgent { .. }
                    | Commands::CaptureAgent { .. }
                    | Commands::TerminalDaemon { .. }
                    | Commands::Mcp {
                        print_skill: false,
                        ..
                    }
            )
        )
    }) {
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

    if let Commands::Notification { uri } = &command {
        return app::notification_activation(uri);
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
    let _logging = if matches!(command, Commands::Uninstall { .. }) {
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
        Commands::WolConfigure { interface, mac } => {
            openuuyc::application::configure_wol(interface, mac)
        }
        Commands::Update { .. } => unreachable!(),
        Commands::ApplyServiceUpdate { .. } => unreachable!(),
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
        Commands::Component { .. } => unreachable!(),
        Commands::Service => openuuyc::application::host_service(),
        Commands::HostResident { parent } => openuuyc::application::host_resident(parent),
        Commands::InputAgent { pipe, parent } => openuuyc::application::input_agent(&pipe, parent),
        Commands::CaptureAgent { pipe, parent } => {
            openuuyc::application::capture_agent(&pipe, parent)
        }
        Commands::TerminalDaemon { elevated } => openuuyc::application::terminal_daemon(elevated),
        Commands::DisplayRecovery { token } => openuuyc::application::display_recovery(&token),
        Commands::ProbeEncoders { .. } => {
            unreachable!("encoder probe worker is handled before application startup")
        }
        Commands::PluginVideoHost => openuuyc::plugins::video::host(),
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
            openuuyc::build_io_runtime("openuuyc-connect")?
                .block_on(connect_device(device, options, device_id))
        }
    };
    if let Err(error) = &result {
        tracing::error!(target: "openuuyc", error = %format_args!("{error:#}"), "application stopped with an error");
    }
    drop(_instance);
    if result.is_ok() && openuuyc::application::take_installed_handoff() {
        openuuyc::application::launch_installed([std::ffi::OsString::from("gui")])?;
    }
    result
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
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

    // Attach before printing clap output. Explorer has no parent console;
    // inherited STARTF_USESTDHANDLES pipes/files remain redirected on attach.
    // Never allocate a console just for launching the device center or viewer.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

async fn connect_device(
    device: Option<String>,
    options: media::ConnectionMediaOptions,
    device_id: Option<String>,
) -> Result<()> {
    controller::run_saved_viewer_window(
        device.unwrap_or_else(|| device_id.clone().expect("clap requires a target")),
        options,
        device_id,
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
