//! Ordinary-user installation entry. Only component mutations request elevation.
use crate::platform::windows::{
    components::{self, Kind, Operation, application as deployment},
    host_service,
};
use anyhow::{Context, Result, ensure};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    time::Duration,
};

pub(crate) fn route_gui() -> Result<bool> {
    cleanup_helpers();
    if !deployment::needs_handoff()? {
        return Ok(false);
    }
    let installed = deployment::image()?;
    if host_service::process::image_hash(&installed)?
        == host_service::process::image_hash(&std::env::current_exe()?)?
    {
        deployment::start_installed(std::env::args_os().skip(1))?;
    } else {
        run(false, std::env::args_os().skip(1).collect())?;
    }
    Ok(true)
}

#[derive(Debug)]
struct UpdateExit {
    code: i32,
    message: String,
}
impl std::fmt::Display for UpdateExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for UpdateExit {}
pub(crate) fn update_error_code(error: &anyhow::Error) -> i32 {
    error
        .downcast_ref::<UpdateExit>()
        .map(|e| e.code)
        .or_else(|| crate::application::component_error_code(error))
        .unwrap_or(1)
}

/// CLI update uses the same notification, quiescence and rollback transaction
/// as the GUI. No account restoration or UI startup happens on this entry path.
pub(crate) fn update(
    silent: bool,
    no_elevate: bool,
    relaunch_gui: bool,
    allow_downgrade: bool,
    preserve_pause: bool,
    elevated_worker: bool,
    owner: Option<String>,
) -> Result<bool> {
    if !silent {
        // The update command is a maintenance operation, not the launch target.
        // Never pass it on to the replacement process after successful install.
        run(false, vec!["gui".into()])?;
        return Ok(false);
    }
    let is_elevated = components::elevated()?;
    if elevated_worker {
        ensure!(is_elevated, "提权更新工作进程必须以管理员权限运行");
    }
    let installed = deployment::image()?;
    if !installed.is_file() {
        return Err(UpdateExit {
            code: 1605,
            message: "尚未安装 OpenUUYC；update 仅更新已有安装".into(),
        }
        .into());
    }
    deployment::verify_directory(installed.parent().context("安装路径无效")?)?;
    let current_sid = host_service::vault::sid(std::process::id())?;
    let expected_owner = owner.as_deref().unwrap_or(current_sid.as_str());
    ensure!(
        host_service::vault::owner()?.as_deref() == Some(expected_owner),
        "请由安装此程序的 Windows 用户执行更新"
    );
    let _installer = if elevated_worker {
        None
    } else {
        Some(
            super::instance::reserve_installer().map_err(|error| UpdateExit {
                code: 170,
                message: error.to_string(),
            })?,
        )
    };
    if host_service::process::image_hash(&installed)?
        == host_service::process::image_hash(&std::env::current_exe()?)?
    {
        if relaunch_gui {
            relaunch_installed_gui();
        }
        return Ok(false);
    }
    let installed_version = deployment::installed_version()?;
    let installed_ts = super::updates::package::read_pe_build_ts(&installed).unwrap_or(0);
    if !allow_downgrade {
        ensure!(
            !is_downgrade(Some(&installed_version), installed_ts),
            "已安装更新的版本；请打开更新窗口明确确认降级"
        );
    }

    if elevated_worker {
        // Parent process owns user-level post-steps (enroll/shortcuts/GUI launch).
        return maintain_running_elevated(None, preserve_pause, Some(expected_owner));
    }

    if !is_elevated {
        if !allow_downgrade && try_service_signed_update(relaunch_gui)? {
            return Ok(false);
        }
        if no_elevate {
            return Err(UpdateExit {
                code: 740,
                message:
                    "静默更新需要管理员权限；请在管理员终端运行，或移除 --no-elevate 以请求 UAC 授权"
                        .into(),
            }
            .into());
        }
        let reboot = pre_elevate_update(
            expected_owner,
            allow_downgrade,
            true, // CLI always preserves pause state
        )?;
        if relaunch_gui && !reboot {
            relaunch_installed_gui();
        }
        return Ok(reboot);
    }

    // Already elevated (e.g. legacy-service UAC fallback or admin terminal):
    let reboot = maintain_running_elevated(None, true, Some(expected_owner))?;
    finish_user_update_steps()?;
    if relaunch_gui && !reboot {
        relaunch_installed_gui();
    }
    Ok(reboot)
}

/// Detached LocalSystem worker invoked only by `OpenUUYCInputService` after
/// verifying the signed package and extracting this native image into a
/// SYSTEM-only staging directory.
pub(crate) fn apply_service_update(
    owner: String,
    stage: String,
    wait_pid: Option<u32>,
    resume: bool,
    relaunch_session: Option<u32>,
) -> Result<bool> {
    ensure!(
        host_service::vault::sid(std::process::id())? == "S-1-5-18",
        "apply-service-update 仅允许在 SYSTEM 服务上下文运行"
    );
    ensure!(
        stage.len() == 32 && stage.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效的更新暂存标识"
    );
    let expected_exe = host_service::process::update_staging_root()?
        .join(format!("update-{stage}"))
        .join("OpenUUYC.exe");
    ensure!(
        dunce::canonicalize(std::env::current_exe()?)? == dunce::canonicalize(&expected_exe)?,
        "更新工作进程路径不匹配"
    );
    ensure!(
        host_service::vault::owner()?.as_deref() == Some(owner.as_str()),
        "服务安装者身份不匹配"
    );

    // Wait for the old user-session GUI to exit gracefully after Reply::Done.
    if let Some(pid) = wait_pid {
        use windows::Win32::System::Threading::*;
        if let Ok(handle) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            let handle = host_service::pipe::Handle(handle);
            let _ = unsafe { WaitForSingleObject(handle.0, 30_000) };
        }
    }

    let result = (|| -> Result<bool> {
        if host_service::install::running()? {
            let _ = host_service::resident::call(host_service::resident::Request::Pause);
        }
        let reboot = components::execute(
            Kind::Suite,
            Operation::Install,
            false,
            Some(owner.as_str()),
            Default::default(),
        )?;
        if resume {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match host_service::resident::call(host_service::resident::Request::Resume) {
                    Ok(_) => break,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "post-update service resume failed");
                        break;
                    }
                }
            }
        }
        Ok(reboot)
    })();

    match result {
        Ok(reboot) => {
            if let Some(session) = relaunch_session {
                if let Err(error) =
                    host_service::process::launch_installed_gui_for_owner(session, &owner)
                {
                    tracing::warn!(%error, session, "failed to relaunch installed GUI after service update");
                }
            }
            Ok(reboot)
        }
        Err(error) => {
            let _ = host_service::resident::call(host_service::resident::Request::CancelUpdate);
            if resume && host_service::install::running().unwrap_or(false) {
                let _ = host_service::resident::call(host_service::resident::Request::Resume);
            }
            if let Some(session) = relaunch_session {
                let _ = host_service::process::launch_installed_gui_for_owner(session, &owner);
            }
            Err(error)
        }
    }
}
fn is_downgrade(installed_version: Option<&str>, installed_ts: u64) -> bool {
    let Some(installed) = installed_version else {
        return false;
    };
    matches!(
        super::updates::package::compare_version_and_build(
            env!("CARGO_PKG_VERSION"),
            super::updates::package::current_build_ts(),
            installed,
            installed_ts,
        ),
        Ok(std::cmp::Ordering::Less)
    )
}
pub(crate) fn uninstall(
    parent: Option<u32>,
    elevated_worker: bool,
    removal: components::RemovalOptions,
) -> Result<bool> {
    if elevated_worker {
        ensure!(
            components::elevated()?,
            "提权卸载工作进程必须以管理员权限运行"
        );
        let reboot = maintain_running_elevated(Some(removal), true, None)?;
        if removal.remove_data && !reboot {
            deployment::purge_machine_data()?;
        }
        return Ok(reboot);
    }
    if let Some(parent) = parent {
        use windows::Win32::{Foundation::*, System::Threading::*};
        ensure!(parent != std::process::id(), "无效卸载交接");
        match unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                parent,
            )
        } {
            Ok(handle) => {
                let handle = host_service::pipe::Handle(handle);
                let identity = (|| -> Result<()> {
                    host_service::process::verify_image(parent)?;
                    ensure!(
                        host_service::vault::sid(parent)?
                            == host_service::vault::sid(std::process::id())?,
                        "卸载交接用户不匹配"
                    );
                    Ok(())
                })();
                if unsafe { WaitForSingleObject(handle.0, 0) } != WAIT_OBJECT_0 {
                    identity?;
                }
                ensure!(
                    unsafe { WaitForSingleObject(handle.0, 30_000) } == WAIT_OBJECT_0,
                    "等待原程序退出超时"
                );
            }
            Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => (),
            Err(error) => return Err(error.into()),
        }
    } else if crate::application::bootstrap::cached()
        || std::env::current_exe()?.parent() == Some(deployment::active_directory()?.as_path())
    {
        use std::os::windows::process::CommandExt;
        let directory = helpers()?;
        components::files::reject_reparse(directory.parent().context("卸载工作目录无效")?)?;
        components::files::reject_reparse(&directory)?;
        std::fs::create_dir_all(&directory)?;
        let helper = directory.join(format!("uninstall-{}.exe", uuid::Uuid::new_v4().simple()));
        std::fs::copy(std::env::current_exe()?, &helper)?;
        std::process::Command::new(&helper)
            .args(["uninstall", "--parent", &std::process::id().to_string()])
            .creation_flags(0x08000000)
            .spawn()
            .context("启动卸载程序失败")?;
        return Ok(false);
    }
    run(true, Vec::new())?;
    Ok(false)
}
pub(crate) fn report_error(error: &anyhow::Error) {
    use windows::{
        Win32::UI::WindowsAndMessaging::*,
        core::{PCWSTR, w},
    };
    let text: Vec<u16> = format!("{error:#}").encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("OpenUUYC"),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}
fn helpers() -> Result<PathBuf> {
    Ok(std::env::temp_dir().join("OpenUUYC-maintenance"))
}
fn cleanup_helpers() {
    let Ok(directory) = helpers() else { return };
    if components::files::reject_reparse(&directory).is_err() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix("uninstall-")
            .and_then(|s| s.strip_suffix(".exe"))
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && components::files::reject_reparse(&entry.path()).is_ok()
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
fn run(uninstall: bool, launch_arguments: Vec<std::ffi::OsString>) -> Result<()> {
    let _installer = super::instance::reserve_installer()?;
    if uninstall && deployment::active_directory()?.exists() {
        deployment::verify_directory(&deployment::active_directory()?)?;
    }
    let installed_version = deployment::installed_version().ok();
    let installed_build_ts = deployment::image()
        .ok()
        .and_then(|p| super::updates::package::read_pe_build_ts(&p).ok())
        .unwrap_or(0);
    crate::ui::run(
        crate::ui::WindowConfig {
            viewport: egui::ViewportBuilder::default()
                .with_title(if uninstall {
                    "卸载 OpenUUYC"
                } else {
                    "更新 OpenUUYC"
                })
                .with_icon(crate::ui::branding::icon(false))
                .with_inner_size(crate::ui::theme::MAINTENANCE_WINDOW_SIZE)
                .with_resizable(false)
                .with_maximize_button(false),
            centered: true,
            notification: false,
            floating: false,
            tray_on_start: false,
        },
        Box::new(move |ctx, _| {
            super::view::configure_visuals(ctx);
            Box::new(Maintenance {
                uninstall,
                launch_arguments,
                removal: Default::default(),
                pending: None,
                error: None,
                reboot_required: false,
                finished: false,
                installed_version,
                installed_build_ts,
            })
        }),
    )?;
    Ok(())
}
#[derive(Clone, Copy)]
enum MaintenanceOutcome {
    Completed { reboot: bool },
    HandedOffToService,
}
struct Maintenance {
    uninstall: bool,
    launch_arguments: Vec<std::ffi::OsString>,
    removal: components::RemovalOptions,
    pending: Option<Receiver<Result<MaintenanceOutcome, String>>>,
    error: Option<String>,
    reboot_required: bool,
    finished: bool,
    installed_version: Option<String>,
    installed_build_ts: u64,
}
impl crate::ui::App for Maintenance {
    fn uses_tray(&self) -> bool {
        false
    }
    fn on_close_requested(&mut self) -> bool {
        self.pending.is_none()
    }
    fn ui(&mut self, ui: &mut egui::Ui) {
        if self.pending.is_none()
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    match result {
                        Ok(MaintenanceOutcome::HandedOffToService) => {
                            // Detached SYSTEM service updater is replacing the files
                            // and will launch the new GUI once this installer exits.
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                            return;
                        }
                        Ok(MaintenanceOutcome::Completed { reboot: false }) => {
                            self.finished = true;
                            if !self.uninstall {
                                self.open_installed(ui.ctx());
                            }
                        }
                        Ok(MaintenanceOutcome::Completed { reboot: true }) => {
                            self.finished = true;
                            self.reboot_required = true;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.error = Some("操作任务中断".into());
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        use crate::ui::{controls, theme};
        let downgrade = is_downgrade(self.installed_version.as_deref(), self.installed_build_ts);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(theme::DIALOG_MARGIN),
            )
            .show(ui, |ui| {
                controls::dialog_header(
                    ui,
                    if self.uninstall {
                        "卸载 OpenUUYC"
                    } else {
                        "更新 OpenUUYC"
                    },
                    if self.finished {
                        if self.reboot_required {
                            controls::DialogIcon::Warning
                        } else {
                            controls::DialogIcon::Ready
                        }
                    } else if self.pending.is_some() {
                        controls::DialogIcon::Waiting
                    } else if self.uninstall {
                        controls::DialogIcon::Warning
                    } else {
                        controls::DialogIcon::Info
                    },
                    false,
                );
                if !self.uninstall {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("当前版本").color(theme::MUTED));
                        ui.label(
                            self.installed_version
                                .as_deref()
                                .map(|v| {
                                    openuuyc_bootstrap::release::format_version_display(
                                        v,
                                        self.installed_build_ts,
                                    )
                                })
                                .unwrap_or_else(|| "未知".into()),
                        );
                        ui.label(egui::RichText::new("→").color(theme::MUTED));
                        ui.label(egui::RichText::new("本次版本").color(theme::MUTED));
                        ui.label(
                            egui::RichText::new(
                                super::updates::package::current_version_display(),
                            )
                            .color(theme::ACCENT),
                        );
                    });
                    ui.add_space(12.);
                }
                ui.label(if self.finished {
                    if self.reboot_required {
                        "操作已完成，需要重启 Windows 后生效。"
                    } else if self.uninstall {
                        if self.removal.remove_data {
                            "卸载完成，本机数据已清除。"
                        } else {
                            "卸载完成，账号和用户设置已保留。"
                        }
                    } else {
                        "更新已完成。"
                    }
                } else if self.uninstall {
                    "将断开当前连接并退出 OpenUUYC，然后移除程序、后台服务、输入驱动、快捷方式及自启动。"
                } else if downgrade {
                    "本次版本低于已安装版本。确认后将请求管理员授权，结束当前连接并降级程序。"
                } else {
                    "更新将结束当前连接并关闭运行中的 OpenUUYC，完成后自动打开新版本。"
                });
                ui.add_space(12.);
                if !self.finished {
                    ui.add_enabled_ui(self.pending.is_none(), |ui| {
                        if self.uninstall {
                            ui.scope(|ui| {
                                ui.spacing_mut().interact_size.y = 24.0;
                                ui.checkbox(
                                    &mut self.removal.remove_display_driver,
                                    "同时卸载 OpenUUYC 虚拟显示驱动",
                                );
                                ui.checkbox(
                                    &mut self.removal.remove_audio_driver,
                                    "同时卸载 OpenUUYC 虚拟声卡",
                                );
                                ui.checkbox(
                                    &mut self.removal.remove_virtual_camera,
                                    "同时卸载 OpenUUYC 虚拟摄像头",
                                );
                                ui.checkbox(
                                    &mut self.removal.remove_data,
                                    "同时删除本机 OpenUUYC 数据",
                                );
                            });
                            if self.removal.remove_data {
                                ui.label(
                                    egui::RichText::new(
                                        "删除登录信息、设置、插件、缓存和日志，下次使用需重新登录。",
                                    )
                                    .color(theme::AMBER),
                                );
                            }
                        } else if ui.link("打开已安装版本").clicked() {
                            self.open_installed(ui.ctx());
                        }
                    });
                }
                ui.add_space(8.);
                let available = ui.available_height();
                let body_height = (available
                    - theme::CONTROL_HEIGHT
                    - theme::DIALOG_ACTION_GAP
                    - ui.spacing().item_spacing.y)
                    .max(0.);
                ui.allocate_ui(egui::vec2(ui.available_width(), body_height), |ui| {
                    ui.set_min_height(body_height);
                    if let Some(error) = &self.error {
                        egui::ScrollArea::vertical()
                            .max_height(body_height)
                            .show(ui, |ui| {
                                ui.colored_label(theme::RED, error);
                            });
                    } else if self.reboot_required {
                        ui.colored_label(
                            theme::AMBER,
                            "请保存工作并重启 Windows，以完成剩余组件清理或生效。",
                        );
                    } else if self.pending.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("正在处理…");
                        });
                    }
                });
                if self.finished {
                    if controls::dialog_actions(ui, Some(controls::DialogAction::new("关闭")), None)
                        .0
                    {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                } else {
                    let (yes, cancel) = ui
                        .add_enabled_ui(self.pending.is_none(), |ui| {
                            controls::dialog_actions(
                                ui,
                                Some(
                                    controls::DialogAction::new(if self.uninstall {
                                        "卸载程序"
                                    } else if downgrade {
                                        "降级并打开"
                                    } else {
                                        "更新并打开"
                                    })
                                    .danger(self.uninstall),
                                ),
                                Some("取消"),
                            )
                        })
                        .inner;
                    if yes {
                        self.start(ui.ctx().clone());
                    }
                    if cancel {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            });
        if self.pending.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Maintenance {
    fn open_installed(&mut self, ctx: &egui::Context) {
        // Start before destroying the foreground installer, otherwise Windows
        // restores another app first and the replacement opens behind it.
        match deployment::start_installed(self.launch_arguments.iter().cloned()) {
            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(error) => {
                self.finished = false;
                self.error = Some(format!("打开已安装版本失败：{error:#}"));
            }
        }
    }

    fn start(&mut self, ctx: egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.error = None;
        let uninstall = self.uninstall;
        let removal = self.removal;
        let allow_downgrade =
            is_downgrade(self.installed_version.as_deref(), self.installed_build_ts);
        std::thread::spawn(move || {
            let result = if !uninstall {
                run_interactive_update(allow_downgrade)
            } else {
                run_interactive_uninstall(removal)
                    .map(|reboot| MaintenanceOutcome::Completed { reboot })
            }
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}

fn relaunch_installed_gui() {
    if components::elevated().unwrap_or(false) {
        if let Err(error) = host_service::process::launch_installed_gui_unelevated() {
            tracing::warn!(%error, "unelevated GUI relaunch unavailable; falling back to direct launch");
            let _ = deployment::start_installed([std::ffi::OsString::from("gui")]);
        }
    } else {
        let _ = deployment::start_installed([std::ffi::OsString::from("gui")]);
    }
}

fn move_replace_file(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
        core::PCWSTR,
    };
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from_w.as_ptr()),
            PCWSTR(to_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    Ok(())
}

/// Attempts zero-UAC update via the running SYSTEM `OpenUUYCInputService` when
/// launched from an Ed25519-signed single-file package whose `(semver, build_ts)`
/// is strictly newer than the installed build.
fn try_service_signed_update(relaunch_gui: bool) -> Result<bool> {
    let Some(origin) = crate::application::bootstrap::resource_origin() else {
        return Ok(false);
    };
    if !origin.is_file() {
        return Ok(false);
    }
    let installed_image = deployment::image()?;
    if !installed_image.is_file() {
        return Ok(false);
    }
    deployment::verify_directory(installed_image.parent().context("安装路径无效")?)?;
    let current_sid = host_service::vault::sid(std::process::id())?;
    if host_service::vault::owner()?.as_deref() != Some(current_sid.as_str()) {
        return Ok(false);
    }
    if !host_service::install::running().unwrap_or(false) {
        return Ok(false);
    }
    let installed_version = deployment::installed_version()?;
    let installed_ts = super::updates::package::read_pe_build_ts(&installed_image).unwrap_or(0);
    let Ok(envelope) = super::updates::package::verify_signed_package_allow_same_semver(
        &origin,
        &installed_version,
    ) else {
        return Ok(false);
    };
    let candidate_ts = super::updates::package::current_build_ts();
    if !matches!(
        super::updates::package::compare_version_and_build(
            &envelope.version,
            candidate_ts,
            &installed_version,
            installed_ts,
        ),
        Ok(std::cmp::Ordering::Greater)
    ) {
        return Ok(false);
    }
    let own_hash = host_service::process::image_hash(&std::env::current_exe()?)?;
    if envelope.payload_sha256 != own_hash {
        return Ok(false);
    }

    let file_name = super::updates::package::package_filename(&envelope.version);
    let updates_dir = super::updates::package::updates_dir()?;
    std::fs::create_dir_all(&updates_dir)?;
    let staged = updates_dir.join(&file_name);
    let same_file = dunce::canonicalize(&origin)
        .ok()
        .zip(dunce::canonicalize(&staged).ok())
        .is_some_and(|(a, b)| a == b);
    if !same_file {
        let partial = updates_dir.join(format!(".stage-{}.partial", uuid::Uuid::new_v4().simple()));
        components::files::reject_reparse(&partial)?;
        components::files::reject_reparse(&staged)?;
        let copy_res = (|| -> Result<()> {
            std::fs::copy(&origin, &partial)?;
            move_replace_file(&partial, &staged)?;
            Ok(())
        })();
        if let Err(error) = copy_res {
            let _ = std::fs::remove_file(&partial);
            tracing::warn!(%error, "could not stage signed package for zero-UAC update; falling back to pre-elevated UAC");
            return Ok(false);
        }
    }

    match host_service::resident::call(host_service::resident::Request::ApplySignedUpdate {
        file_name,
        relaunch_gui,
    }) {
        Ok(host_service::resident::Reply::Done) => {
            tracing::info!(
                version = %envelope.version,
                build_ts = candidate_ts,
                relaunch_gui,
                "signed update accepted by SYSTEM service (zero-UAC)"
            );
            // Close any running old GUI gracefully before this process exits so
            // the detached SYSTEM updater can proceed cleanly once our PID exits.
            if let Ok(Some(running)) = super::instance::running_installed() {
                let _ = running.close(true);
                let started = std::time::Instant::now();
                while started.elapsed() < Duration::from_secs(5) {
                    if super::instance::reserve_after_exit()
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Ok(true)
        }
        Ok(_) => {
            tracing::warn!(
                "unexpected reply from ApplySignedUpdate; falling back to pre-elevated UAC"
            );
            Ok(false)
        }
        Err(error) => {
            let text = format!("{error:#}");
            let same_semver = semver::Version::parse(&envelope.version)
                .ok()
                .zip(semver::Version::parse(&installed_version).ok())
                .is_some_and(|(a, b)| a.cmp_precedence(&b) == std::cmp::Ordering::Equal);
            if super::updates::apply::is_legacy_service_unsupported(&error)
                || (same_semver && text.contains("不高于当前版本"))
            {
                tracing::info!(
                    error = %text,
                    "running service predates zero-UAC same-version signed update; falling back to pre-elevated UAC"
                );
                return Ok(false);
            }
            Err(error)
        }
    }
}

fn finish_user_update_steps() -> Result<()> {
    crate::account::auth::enroll_resident()?;
    host_service::startup::configure_installation(false)?;
    components::application::integrate_user()?;
    if let Err(error) = components::migration::finish_user() {
        tracing::warn!(%error, "update succeeded; legacy cleanup pending");
    }
    Ok(())
}

/// Requests UAC elevation BEFORE sending PrepareUpdate, closing the running GUI,
/// or pausing the background host service, so cancelling UAC causes zero disruption
/// and remote users never lose control before the UAC prompt appears.
fn pre_elevate_update(
    owner_sid: &str,
    allow_downgrade: bool,
    preserve_pause: bool,
) -> Result<bool> {
    let mut args = format!("update --silent --elevated-worker --owner {owner_sid}");
    if allow_downgrade {
        args.push_str(" --allow-downgrade");
    }
    if preserve_pause {
        args.push_str(" --preserve-pause");
    }
    let reboot = components::elevate(&args, Kind::Suite)?;
    finish_user_update_steps()?;
    Ok(reboot)
}

fn run_interactive_update(allow_downgrade: bool) -> Result<MaintenanceOutcome> {
    if !components::elevated()? {
        if !allow_downgrade && try_service_signed_update(true)? {
            return Ok(MaintenanceOutcome::HandedOffToService);
        }
        let installed = deployment::image()?;
        ensure!(installed.is_file(), "尚未安装 OpenUUYC");
        deployment::verify_directory(installed.parent().context("安装路径无效")?)?;
        let owner_sid = host_service::vault::sid(std::process::id())?;
        ensure!(
            host_service::vault::owner()?.as_deref() == Some(owner_sid.as_str()),
            "请由安装此程序的 Windows 用户执行更新"
        );
        let reboot = pre_elevate_update(&owner_sid, allow_downgrade, false)?;
        return Ok(MaintenanceOutcome::Completed { reboot });
    }
    let owner_sid = host_service::vault::sid(std::process::id())?;
    let reboot = maintain_running_elevated(None, false, Some(&owner_sid))?;
    finish_user_update_steps()?;
    Ok(MaintenanceOutcome::Completed { reboot })
}

fn run_interactive_uninstall(removal: components::RemovalOptions) -> Result<bool> {
    if let Some(owner) = host_service::vault::owner()? {
        ensure!(
            owner == host_service::vault::sid(std::process::id())?,
            "请由安装此程序的Windows用户卸载"
        );
        if !removal.remove_data {
            crate::account::auth::restore_portable()?;
        }
    }
    let notification_image = deployment::image()?;
    let reboot = if components::elevated()? {
        let reboot = maintain_running_elevated(Some(removal), true, None)?;
        if removal.remove_data && !reboot {
            deployment::purge_machine_data()?;
        }
        reboot
    } else {
        // Elevate BEFORE closing the old GUI or pausing the host service.
        let args = format!("uninstall --elevated-worker{}", removal.arguments());
        components::elevate(&args, Kind::Application)?
    };
    if !reboot {
        deployment::finish_user_uninstall(&notification_image, removal.remove_data)?;
    }
    Ok(reboot)
}

/// Runs strictly inside an already-elevated process (never triggers a second UAC).
/// Drains the GUI and host service, performs the Suite install or Application
/// uninstall transaction, and rolls back cleanly on mid-flight error.
fn maintain_running_elevated(
    removal: Option<components::RemovalOptions>,
    preserve_pause: bool,
    owner: Option<&str>,
) -> Result<bool> {
    ensure!(components::elevated()?, "维护执行阶段必须已具备管理员权限");
    let gate = super::instance::reserve_update().map_err(|error| UpdateExit {
        code: 170,
        message: error.to_string(),
    })?;
    let running = super::instance::running_installed()?;
    let mut had_window = running.is_some();
    let background = host_service::resident::managed() && host_service::install::running()?;
    let resume = background && !host_service::resident::paused()?;
    let should_resume = !preserve_pause || !background || resume;
    let mut preparing_update = false;
    let result = (|| -> Result<bool> {
        // Announce before the old GUI's normal exit path pauses the resident.
        // The protected deployment receipt distinguishes pre-notification builds
        // without sending an unknown IPC request to an older running service.
        if removal.is_none() && resume && host_service::install::supports_update_notice()? {
            preparing_update = true;
            prepare_resident_update(host_service::resident::call)?;
        }
        if let Some(running) = running {
            running.close(removal.is_none())?;
        }
        // Headless and pre-handoff builds can leave their resident online after
        // the UI exits. Pause it and wait for its agents before deployment.
        if background {
            host_service::resident::call(host_service::resident::Request::Pause)?;
        }
        let started = std::time::Instant::now();
        let _reservation = loop {
            match super::instance::reserve_after_exit()? {
                Some(guard) => break guard,
                None if started.elapsed() < Duration::from_secs(5) => {
                    if let Some(running) = super::instance::running_installed()? {
                        had_window = true;
                        running.close(removal.is_none())?;
                    }
                    std::thread::sleep(Duration::from_millis(50))
                }
                None => anyhow::bail!("运行版本仍在退出，尚未开始替换文件"),
            }
        };
        let reboot = match removal {
            Some(removal) => components::execute(
                Kind::Application,
                Operation::Uninstall,
                false,
                None,
                removal,
            )?,
            None => {
                let owner_sid = match owner {
                    Some(sid) => sid.to_owned(),
                    None => host_service::vault::sid(std::process::id())?,
                };
                let reboot = components::execute(
                    Kind::Suite,
                    Operation::Install,
                    false,
                    Some(&owner_sid),
                    Default::default(),
                )?;
                if should_resume {
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    loop {
                        match host_service::resident::call(host_service::resident::Request::Resume)
                        {
                            Ok(_) => break,
                            Err(_) if std::time::Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(150));
                            }
                            Err(error) => {
                                tracing::warn!(%error, "post-update service resume failed");
                                break;
                            }
                        }
                    }
                }
                reboot
            }
        };
        Ok(reboot)
    })();
    drop(gate);
    if let Err(error) = result {
        if preparing_update {
            let _ = host_service::resident::call(host_service::resident::Request::CancelUpdate);
        }
        // Pause can succeed before a later GUI/deployment step fails. Restore
        // the original online intent even when an existing GUI is still alive;
        // merely activating that GUI does not resume a paused resident.
        let service_remains = removal.is_none()
            || host_service::install::status()
                .map(|s| s.installed)
                .unwrap_or(true);
        let resumed = if resume && service_remains {
            host_service::resident::call(host_service::resident::Request::Resume).map(|_| ())
        } else {
            Ok(())
        };
        let image_remains = removal.is_none() || deployment::image().is_ok_and(|p| p.is_file());
        let reopened = if had_window && image_remains {
            if let Err(err) = host_service::process::launch_installed_gui_unelevated() {
                tracing::warn!(%err, "unelevated rollback GUI relaunch failed; falling back");
                deployment::start_installed(std::iter::empty::<std::ffi::OsString>())
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        let restored = match (resumed, reopened) {
            (Err(a), Err(b)) => Err(anyhow::anyhow!(
                "恢复被控失败：{a:#}；打开原版本失败：{b:#}"
            )),
            (Err(e), _) | (_, Err(e)) => Err(e),
            _ => Ok(()),
        };
        return match restored {
            Ok(()) => Err(error),
            Err(recovery) => Err(anyhow::anyhow!(
                "{error:#}；恢复原运行状态失败：{recovery:#}"
            )),
        };
    }
    result
}

fn prepare_resident_update(
    mut request: impl FnMut(host_service::resident::Request) -> Result<host_service::resident::Reply>,
) -> Result<()> {
    use host_service::resident::{Reply, Request};
    let error = match request(Request::PrepareUpdate) {
        Ok(Reply::Done) => return Ok(()),
        Ok(_) => anyhow::bail!("更新准备返回了无效响应"),
        Err(error) => error,
    };
    // The running service can still use the old mandatory-notice policy.
    // Its protected Pause closes admission and only returns Done after the
    // resident/agent owner has exited. Do not infer retirement from a transient
    // Connected flag, replay the notice, or bypass deployment's exit checks.
    tracing::warn!(error=%format!("{error:#}"), "update preparation could not notify remote; stopping old host");
    match request(Request::Pause) {
        Ok(Reply::Done) => Ok(()),
        Ok(_) => anyhow::bail!("结束旧被控后台返回无效响应，尚未开始更新"),
        Err(shutdown) => Err(anyhow::anyhow!(
            "更新通知未完成：{error:#}；结束旧被控后台失败，尚未开始更新：{shutdown:#}"
        )),
    }
}
