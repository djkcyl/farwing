//! `OpenUUYC greeter-grant`：GDM 在登录界面里以 gdm 身份启动它
//! （`/usr/share/gdm/greeter/autostart/openuuyc-greeter.desktop`）。
//!
//! 它向服务报到；服务核实它是 seat0 上正在显示的 X11 登录界面、属主开了登录
//! 界面被控、手里有账号之后，它才把 `localuser:openuuyc` 加进这个 X 服务器的
//! 访问控制列表，然后退出。服务没装、没在运行或拒绝时什么也不做。它不碰凭据，
//! 不读 gdm 的 Xauthority 以外的任何东西：授权本来就是这个 X 服务器的属主才能做的事。
use super::{Channel, Reply, Request};
use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ConnectionExt as _, Family, HostMode};

fn address() -> Vec<u8> {
    let mut address = b"localuser\0".to_vec();
    address.extend_from_slice(super::USER.as_bytes());
    address
}

fn change(display: &str, mode: HostMode) -> Result<()> {
    let (connection, _) = x11rb::connect(Some(display)).context("连接登录界面的 X 服务器失败")?;
    connection
        .change_hosts(mode, Family::SERVER_INTERPRETED, &address())?
        .check()
        .context("更改 X 服务器访问控制失败")?;
    // 访问控制随 X 服务器存在：登录界面结束、它的 X 服务器退出，授权也就没了。
    connection.flush()?;
    Ok(())
}

/// 被控子进程退出时把服务用户从登录界面的访问控制列表里删掉。
pub(super) fn revoke(display: &str) -> Result<()> {
    change(display, HostMode::DELETE)
}

pub(crate) fn run() -> Result<()> {
    if super::owner()?.is_none() {
        return Ok(());
    }
    let display = std::env::var("DISPLAY").context("登录界面没有 DISPLAY")?;
    ensure!(display.starts_with(':'), "只授权本机的 X 显示");
    // 服务可能比登录界面晚一点起来（开机时两者几乎同时）。
    let mut channel = None;
    for _ in 0..40 {
        match Channel::connect(Duration::from_secs(10)) {
            Ok(connected) => {
                channel = Some(connected);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
    let Some(mut channel) = channel else {
        return Ok(());
    };
    match channel.call(&Request::Greeter {
        display: display.clone(),
    }) {
        Ok(Reply::Grant) => (),
        Ok(other) => bail!("服务的答复无效：{other:?}"),
        Err(error) => {
            // 没开这项功能是常态，不算错误。
            eprintln!("OpenUUYC：登录界面没有授权给被控服务：{error:#}");
            return Ok(());
        }
    }
    change(&display, HostMode::INSERT)?;
    match channel.call(&Request::Granted)? {
        Reply::Done => Ok(()),
        other => bail!("服务的答复无效：{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_grant_names_the_service_user() {
        assert_eq!(super::address(), b"localuser\0openuuyc");
    }
}
