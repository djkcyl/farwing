//! Applies a locally verified signed release package in installed (zero-UAC SYSTEM
//! service, with pre-elevated UAC bridge for older/stopped services) or portable
//! (zero-UAC atomic self-replace) mode.
use super::package;
use crate::platform::windows::{components, host_service};
use anyhow::{Context, Result, bail, ensure};
use std::{
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApplyOutcome {
    /// Detached SYSTEM updater or portable replacer is running; the GUI should
    /// mark update exit and close cleanly now.
    ExitForUpdate,
    /// Pre-elevated UAC installer was launched before closing the session; it
    /// will request ExitForUpdate once ready.
    ElevatedInstallerLaunched,
}

pub(super) fn apply_verified_package(package_path: &Path) -> Result<ApplyOutcome> {
    let envelope =
        package::verify_signed_package(package_path, Some(env!("CARGO_PKG_VERSION")))?;
    let file_name = package_path
        .file_name()
        .and_then(|s| s.to_str())
        .context("更新包文件名无效")?
        .to_owned();
    ensure!(
        package::is_valid_update_filename(&file_name),
        "更新包文件名不符合规范"
    );

    let installed_image = components::application::image()?;
    if installed_image.is_file() {
        components::application::verify_directory(
            installed_image.parent().context("安装路径无效")?,
        )?;
        let current_sid = host_service::vault::sid(std::process::id())?;
        if let Some(owner) = host_service::vault::owner()? {
            ensure!(
                owner == current_sid,
                "此电脑上的 OpenUUYC 服务由另一 Windows 用户安装，请切换至安装用户后更新"
            );
        }
        if host_service::install::running().unwrap_or(false) {
            match host_service::resident::call(
                host_service::resident::Request::ApplySignedUpdate {
                    file_name,
                    relaunch_gui: true,
                },
            ) {
                Ok(host_service::resident::Reply::Done) => {
                    tracing::info!(
                        version = %envelope.version,
                        "zero-UAC signed service update accepted by host service"
                    );
                    return Ok(ApplyOutcome::ExitForUpdate);
                }
                Ok(_) => bail!("被控服务返回了无效的更新响应"),
                Err(error) if is_legacy_service_unsupported(&error) => {
                    tracing::info!(
                        error = %format!("{error:#}"),
                        "running service predates zero-UAC signed update; falling back to pre-elevated UAC"
                    );
                    launch_pre_elevated_updater(package_path)?;
                    return Ok(ApplyOutcome::ElevatedInstallerLaunched);
                }
                Err(error) => return Err(error),
            }
        }
        launch_pre_elevated_updater(package_path)?;
        return Ok(ApplyOutcome::ElevatedInstallerLaunched);
    }

    apply_portable(package_path)?;
    Ok(ApplyOutcome::ExitForUpdate)
}

pub(crate) fn is_legacy_service_unsupported(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("unknown variant")
        || text.contains("ApplySignedUpdate")
        || text.contains("unexpected end of file")
        || text.contains("管道")
        || text.contains("broken pipe")
}

/// Launches the signed package with `runas` BEFORE pausing/disconnecting any
/// active remote session, so even a remote user controlling this PC via
/// UIAccess can confirm the single UAC prompt when upgrading from a legacy service.
fn launch_pre_elevated_updater(package_path: &Path) -> Result<()> {
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
        },
        core::{PCWSTR, w},
    };
    let canonical = dunce::canonicalize(package_path)?;
    let exe: Vec<u16> = canonical
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let args: Vec<u16> = "update --silent --relaunch-gui"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.context("未能启动管理员更新程序（可能已取消 UAC 授权）")?;
    if !info.hProcess.is_invalid() {
        let handle = info.hProcess;
        let _ = unsafe { WaitForSingleObject(handle, INFINITE) };
        let mut exit_code = 0u32;
        let _ = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        let _ = unsafe { CloseHandle(handle) };
        bail!("管理员更新程序提前退出（退出码 {exit_code}），未能完成更新");
    }
    Ok(())
}

fn portable_target_path() -> Result<PathBuf> {
    if let Some(origin) = crate::application::bootstrap::resource_origin() {
        return Ok(origin);
    }
    Ok(std::env::current_exe()?)
}

fn apply_portable(package_path: &Path) -> Result<()> {
    let target = portable_target_path()?;
    ensure!(
        target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe")),
        "无法定位当前便携版可执行文件"
    );
    let parent = target.parent().context("便携版所在目录无效")?;
    components::files::reject_reparse(parent)?;
    components::files::reject_reparse(&target)?;
    ensure!(target.is_file(), "当前便携版程序文件已不存在");

    // Probe directory writability before closing the GUI so read-only locations fail cleanly.
    let probe = parent.join(format!(
        ".openuuyc-probe-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
        }
        Err(error) => {
            bail!(
                "当前便携版所在目录无写入权限（{error}）；已下载的新版本位于 {}，请手动替换。",
                package_path.display()
            );
        }
    }

    std::process::Command::new(package_path)
        .arg("--replace-portable")
        .arg(&target)
        .arg("--parent")
        .arg(std::process::id().to_string())
        .creation_flags(0x08000000)
        .spawn()
        .context("启动便携版自替换程序失败")?;
    Ok(())
}
