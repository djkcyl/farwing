//! Product installation composes independent backends and records its ownership.
use super::{Kind, Operation, Status};
use crate::platform::windows::host_service::{self, vault};
use anyhow::{Context, Result, ensure};
#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    owner: String,
}
fn path() -> Result<std::path::PathBuf> {
    Ok(host_service::install::directory()?.join("suite.json"))
}
fn receipt() -> Result<Option<Receipt>> {
    match std::fs::read(path()?) {
        Ok(bytes) => {
            ensure!(bytes.len() < 4096, "服务安装记录无效");
            Ok(Some(serde_json::from_slice(&bytes)?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn save(value: &Receipt) -> Result<()> {
    std::fs::write(path()?, serde_json::to_vec(value)?)?;
    Ok(())
}
pub(crate) fn status() -> Result<Status> {
    let service = host_service::install::status()?;
    let installed = receipt()?.is_some();
    let complete = installed
        && vault::applies()?
        && service.ready
        && super::super::input::install::status()?.ready
        && super::super::display::install::status()?.ready;
    Ok(Status {
        label: if complete {
            "服务已安装".into()
        } else if installed {
            "服务需要完成安装或更新".into()
        } else {
            "未安装常驻服务".into()
        },
        installed,
        removable: installed,
        ready: complete,
    })
}
pub(crate) fn execute(
    operation: Operation,
    owner: Option<&str>,
    allow_sas: bool,
    removal: super::RemovalOptions,
) -> Result<bool> {
    match operation {
        Operation::Install => {
            let owner = owner.context("缺少安装用户")?;
            let record = receipt()?.unwrap_or_else(|| Receipt {
                owner: owner.into(),
            });
            ensure!(record.owner == owner, "此服务由另一 Windows 用户管理");
            host_service::install::preflight()?;
            super::super::display::install::preflight(Operation::Install)?;
            vault::create(owner)?;
            let mut reboot = host_service::install::install(allow_sas)?;
            let configured = (|| -> Result<bool> {
                save(&record)?;
                let input = super::super::input::install::status()?;
                if !input.ready {
                    reboot |= super::super::input::install::install()?;
                }
                let display = super::super::display::install::status()?;
                if !display.ready {
                    reboot |= super::super::display::install::install()?;
                }
                if super::super::virtual_audio::install::needs_package_update()? {
                    reboot |= super::super::virtual_audio::install::execute(Operation::Install)?;
                }
                if let Some(vcam_backend) =
                    super::super::output::vcam_install::needs_package_update()
                {
                    if let Err(err) = super::super::output::vcam_install::install(vcam_backend) {
                        tracing::warn!(%err, ?vcam_backend, "failed to auto-update virtual camera during suite install");
                    }
                }
                super::migration::begin()?;
                Ok(reboot)
            })();
            // The deployed service is already committed. A later component
            // error must not strand it stopped; the caller can resume its
            // previous account intent and report the specific component error.
            let started = host_service::install::start_installed();
            match (configured, started) {
                (Ok(reboot), Ok(())) => Ok(reboot),
                (Err(error), Ok(())) => Err(error),
                (Ok(_), Err(error)) => Err(error.context("启动已安装被控服务失败")),
                (Err(error), Err(recovery)) => {
                    Err(anyhow::anyhow!("{error:#}；恢复被控服务失败：{recovery:#}"))
                }
            }
        }
        Operation::Uninstall => {
            let record = receipt()?.context("没有本程序的服务安装记录")?;
            host_service::install::preflight()?;
            removal.preflight()?;
            // Close admission and agents before removing their driver resources.
            host_service::install::stop_for_maintenance()?;
            let removed = (|| -> Result<bool> {
                super::super::virtual_audio::Defaults::recover_defaults()
                    .context("卸载前恢复默认音频设备失败")?;
                let mut reboot = removal.remove_optional_drivers()?;
                reboot |= super::super::input::install::uninstall()?;
                reboot |= host_service::install::uninstall()?;
                Ok(reboot)
            })();
            let reboot = match removed {
                Ok(reboot) => reboot,
                Err(error) => {
                    if host_service::install::status().is_ok_and(|s| s.installed)
                        && let Err(recovery) = host_service::install::start_installed()
                    {
                        return Err(anyhow::anyhow!("{error:#}；恢复被控服务失败：{recovery:#}"));
                    }
                    return Err(error);
                }
            };
            // Only this fixed, explicitly owned vault is removed. Keep unrelated
            // user settings, other drivers and shared signing certificates.
            let root = vault::root()?;
            ensure!(vault::owner()? == Some(record.owner), "服务数据归属已改变");
            // Switch readers back to the already-restored portable store before
            // deleting any encrypted entry; never expose a half-empty account.
            let enabled = root.join("enabled");
            if enabled.exists() {
                std::fs::remove_file(enabled)?;
            }
            for entry in std::fs::read_dir(&root)? {
                let entry = entry?;
                let file = entry.path();
                super::files::reject_reparse(&file)?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if entry.file_type()?.is_file()
                    && (matches!(
                        name.as_ref(),
                        "enabled"
                            | "owner.sid"
                            | "identity.lock"
                            | "session.lock"
                            | "host-privacy-screen.json"
                            | "host-system-controls.json"
                    ) || (name.ends_with(".secret") && name.len() == 71)
                        || name
                            .strip_prefix("host-privacy-screen-")
                            .and_then(|s| s.strip_suffix(".json"))
                            .is_some_and(|h| {
                                h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
                            })
                        || name
                            .strip_prefix("host-system-controls-")
                            .and_then(|s| s.strip_suffix(".json"))
                            .is_some_and(|h| {
                                h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
                            }))
                {
                    std::fs::remove_file(file)?;
                }
            }
            let host_dir = root.join("host");
            if host_dir.exists() {
                super::files::reject_reparse(&host_dir)?;
                for entry in std::fs::read_dir(&host_dir)? {
                    let entry = entry?;
                    let file = entry.path();
                    super::files::reject_reparse(&file)?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if entry.file_type()?.is_file()
                        && name
                            .strip_suffix(".json")
                            .is_some_and(crate::features::host::state_store::is_valid_scope)
                    {
                        std::fs::remove_file(file)?;
                    }
                }
                if std::fs::read_dir(&host_dir)?.next().is_none() {
                    std::fs::remove_dir(&host_dir)?;
                }
            }
            std::fs::remove_file(path()?)?;
            if std::fs::read_dir(&root)?.next().is_none() {
                std::fs::remove_dir(root)?;
            }
            Ok(reboot)
        }
    }
}
pub(crate) fn request(
    operation: Operation,
    allow_sas: bool,
    removal: super::RemovalOptions,
    resume: bool,
) -> Result<bool> {
    // Capture installation identity before elevation writes the receipt.
    let first_install = operation == Operation::Install && receipt()?.is_none();
    if operation == Operation::Uninstall {
        crate::account::auth::restore_portable()?;
    }
    let owner = vault::sid(std::process::id())?;
    let args = format!(
        "component suite {}{}{}",
        if operation == Operation::Install {
            "install"
        } else {
            "uninstall"
        },
        if operation == Operation::Install {
            format!(" --owner {owner}")
        } else {
            String::new()
        },
        if operation == Operation::Install && allow_sas {
            " --allow-sas"
        } else {
            ""
        }
    );
    let args = format!("{args}{}", removal.arguments());
    let reboot = if super::elevated()? {
        // A pre-elevated automation process must never invoke a second consent UI.
        super::execute(
            Kind::Suite,
            operation,
            allow_sas,
            (operation == Operation::Install).then_some(owner.as_str()),
            removal,
        )?
    } else {
        super::elevate(&args, Kind::Suite)?
    };
    if operation == Operation::Install {
        crate::account::auth::enroll_resident()?;
        host_service::startup::configure_installation(first_install)?;
        super::application::integrate_user()?;
        if resume {
            let _ = host_service::resident::call(host_service::resident::Request::Resume)?;
        }
        if let Err(error) = super::migration::finish_user() {
            tracing::warn!(%error,"installation succeeded; legacy cleanup pending");
        }
    } else {
        host_service::startup::set(false)?;
    }
    Ok(reboot)
}
