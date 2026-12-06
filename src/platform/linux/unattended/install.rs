//! `OpenUUYC service install|uninstall`：由控制中心经 pkexec 以 root 执行。
//!
//! 服务单元、sysusers 配置与登录界面自启动条目都由 deb/AUR 包安装，这里只做
//! 包管理器不该替用户决定的那几步：建系统用户、登记属主、启用服务；卸载时
//! 停用服务并删掉它保存的账号副本。便携运行（不在 /usr/bin）不支持：服务以
//! 另一个用户运行，读不到用户家目录里的程序。
use super::{OWNER_FILE, STATE_DIR, UNIT, USER};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use std::process::Command;

/// 包里程序的位置，服务单元与 pkexec 都按这个路径执行。
pub(crate) const EXECUTABLE: &str = "/usr/bin/OpenUUYC";
const PACKAGED_UNIT: &str = "/usr/lib/systemd/system/openuuyc-host.service";
const SYSUSERS: &str = "/usr/lib/sysusers.d/openuuyc-sysusers.conf";
const GREETER_ENTRY: &str = "/usr/share/gdm/greeter/autostart/openuuyc-greeter.desktop";

/// 这台机器上为什么装不了，能装时为 `None`。
pub(crate) fn unsupported() -> Option<String> {
    if !Path::new(PACKAGED_UNIT).exists() || !Path::new(EXECUTABLE).exists() {
        return Some("需要用 deb 或 AUR 包安装 OpenUUYC（便携运行不提供登录界面被控）".into());
    }
    if !Path::new(GREETER_ENTRY).exists() {
        return Some("目前只支持 GDM 登录界面".into());
    }
    None
}

/// pkexec 与 sudo 都会告诉我们是谁发起的；属主就是那个用户。
fn invoking_user() -> Result<u32> {
    let uid = std::env::var("PKEXEC_UID")
        .or_else(|_| std::env::var("SUDO_UID"))
        .context("请从控制中心安装（需要知道是哪个用户）")?;
    let uid: u32 = uid.trim().parse().context("发起安装的用户无效")?;
    ensure!(uid != 0, "登录界面被控服务不能属于 root");
    Ok(uid)
}

fn root() -> Result<()> {
    // SAFETY: 只读当前进程的 uid。
    ensure!(unsafe { libc::geteuid() } == 0, "需要管理员权限");
    Ok(())
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("无法执行 {program}"))?;
    ensure!(
        output.status.success(),
        "{program} {} 失败：{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn user_exists() -> bool {
    super::service::service_uid().is_ok()
}

pub(crate) fn install() -> Result<()> {
    root()?;
    if let Some(reason) = unsupported() {
        bail!(reason);
    }
    let owner = invoking_user()?;
    if !user_exists() {
        run("systemd-sysusers", &[SYSUSERS])?;
        ensure!(user_exists(), "没能创建系统用户 {USER}");
    }
    // 换了属主时，上一位属主的账号副本不能留给新属主的服务。
    if super::owner()
        .ok()
        .flatten()
        .is_some_and(|previous| previous != owner)
    {
        let _ = run("systemctl", &["stop", UNIT]);
        remove_state()?;
    }
    write_owner(owner)?;
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", UNIT])?;
    // 更新与修复都重启一次，用上新的程序与属主。
    run("systemctl", &["restart", UNIT])?;
    Ok(())
}

pub(crate) fn uninstall() -> Result<()> {
    root()?;
    let _ = run("systemctl", &["disable", "--now", UNIT]);
    match std::fs::remove_file(OWNER_FILE) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("无法删除服务属主记录");
        }
        _ => (),
    }
    remove_state()
}

fn remove_state() -> Result<()> {
    match std::fs::remove_dir_all(STATE_DIR) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).context("无法删除服务保存的账号副本")
        }
        _ => Ok(()),
    }
}

fn write_owner(uid: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = Path::new(OWNER_FILE);
    let directory = path.parent().context("属主记录路径无效")?;
    std::fs::create_dir_all(directory)?;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))?;
    let temporary = directory.join(".owner.tmp");
    std::fs::write(&temporary, format!("{uid}\n"))?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&temporary, path).context("无法写入服务属主记录")
}
