//! 登录界面被控：开机后停在登录界面、还没有人登录时，设备照样在线可控。
//!
//! 结构对照 Windows 的服务与 resident，以及 RustDesk 的 `--service`：
//!
//! - `service`：系统服务 `openuuyc-host.service`，以专用系统用户 `openuuyc` 运行，
//!   不是 root，加了 systemd 的加固项。它保管账号的一份副本（状态目录 0700），
//!   监听本地套接字，盯着 seat0 上的登录界面，按需拉起 `host` 子进程。
//! - `host`：同一个用户的子进程，带着登录界面的 `DISPLAY` 跑现有的被控代码
//!   （X11 截屏、XTest 输入、编码、联网）。账号只在这两个进程里。
//! - `greeter`：GDM 在登录界面里以 gdm 身份启动的小工具（greeter 自启动目录）。
//!   它向服务报到，服务核实它确实是 seat0 上的登录界面、并且属主开了这项功能后，
//!   它才把 `localuser:openuuyc` 加进登录界面 X 服务器的访问控制列表。它拿不到
//!   任何凭据。
//! - `client`：属主自己的控制中心。它在自己上线前把账号同步给服务，并请服务让出
//!   在线（`reserve_presence`）；注销时让服务清掉副本。
//! - `install`：root 经 pkexec 执行的安装与卸载。
//!
//! 属主自己的桌面会话仍由控制中心被控：音频、门户、剪贴板、终端都在用户会话里，
//! 服务以另一个用户身份够不着。服务只覆盖登录界面，登录界面上只提供看与操作，
//! 终端、文件、剪贴板、协助码、端口映射与远程电源一律关闭（见
//! `features::host::login_screen_settings`）。
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) mod client;
pub(crate) mod greeter;
pub(crate) mod host;
pub(crate) mod install;
mod logind;
pub(crate) mod service;

/// 服务的系统用户。
pub(crate) const USER: &str = "openuuyc";
/// 服务的状态目录（systemd `StateDirectory=openuuyc`，0700，属于 [`USER`]）。
pub(crate) const STATE_DIR: &str = "/var/lib/openuuyc";
/// 套接字所在目录（systemd `RuntimeDirectory=openuuyc`）。
const RUNTIME_DIR: &str = "/run/openuuyc";
/// 服务属于哪个用户：root 安装时写入，人人可读，只有 root 能改。
const OWNER_FILE: &str = "/etc/openuuyc/owner";
/// 系统单元名。
pub(crate) const UNIT: &str = "openuuyc-host.service";

fn socket_path() -> PathBuf {
    Path::new(RUNTIME_DIR).join("service.sock")
}

/// 服务登记的属主 uid；没有安装时为 `None`。
pub(crate) fn owner() -> Result<Option<u32>> {
    match std::fs::read_to_string(OWNER_FILE) {
        Ok(text) => parse_owner(&text).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("无法读取登录界面被控服务的属主"),
    }
}

fn parse_owner(text: &str) -> Result<u32> {
    let uid: u32 = text
        .trim()
        .parse()
        .context("登录界面被控服务的属主记录无效")?;
    ensure!(uid != 0, "登录界面被控服务不能属于 root");
    Ok(uid)
}

#[derive(Serialize, Deserialize)]
enum Request {
    /// 属主：替换服务保存的账号副本；`None` 表示属主已注销，清掉。
    Sync(Option<crate::account::auth::unattended::Records>),
    /// 属主：开关登录界面被控。
    Configure { login_screen: bool },
    /// 属主：读取状态。
    Status,
    /// 属主：控制中心要上线，服务让出在线；连接保持到控制中心下线。
    Hold,
    /// 登录界面：报到并请求授权，`display` 是它的 `DISPLAY`。
    Greeter { display: String },
    /// 登录界面：已经把授权加进 X 服务器。
    Granted,
}

#[derive(Serialize, Deserialize, Debug)]
enum Reply {
    Done,
    Held,
    Grant,
    Status(Status),
    Error(String),
}

/// 服务当前的状态，设置页显示用。
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub(crate) struct Status {
    pub login_screen: bool,
    /// 服务手里有可用的账号副本。
    pub synced: bool,
    /// 登录界面正在报到、可以被控。
    pub greeter: bool,
    /// 被控子进程正在运行。
    pub hosting: bool,
    /// 控制中心占着在线。
    pub held: bool,
    /// 服务最近一次在 seat0 上看到的登录界面是 Wayland：只支持 X11 登录界面，
    /// 这时登录界面上不会上线，要让用户把 GDM 改成 X11。
    #[serde(default)]
    pub wayland_greeter: bool,
}

/// 登录界面是 Wayland 时给用户看的说明。
pub(crate) const WAYLAND_GREETER: &str = "登录界面是 Wayland，目前只能在 X11 登录界面上被控：\
     在 /etc/gdm3/custom.conf（Arch 为 /etc/gdm/custom.conf）的 [daemon] 下设置 \
     WaylandEnable=false 后重启";

/// 一行一条 JSON，两端都按行读写。
struct Channel {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Channel {
    fn new(stream: UnixStream) -> Result<Self> {
        Ok(Self {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
        })
    }

    fn connect(timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(socket_path()).context("登录界面被控服务没有运行")?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Self::new(stream)
    }

    fn send<T: Serialize>(&mut self, value: &T) -> Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        Ok(())
    }

    /// 读一条；对端关闭时为 `None`。单条消息有上限，防止对端塞满内存。
    fn receive<T: for<'a> Deserialize<'a>>(&mut self) -> Result<Option<T>> {
        let mut line = Vec::new();
        let read = (&mut self.reader)
            .take(MAX_MESSAGE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(None);
        }
        ensure!(line.len() <= MAX_MESSAGE, "登录界面被控服务的消息过长");
        Ok(Some(
            serde_json::from_slice(&line).context("登录界面被控服务的消息无效")?,
        ))
    }

    fn call(&mut self, request: &Request) -> Result<Reply> {
        self.send(request)?;
        match self.receive::<Reply>()? {
            Some(Reply::Error(error)) => anyhow::bail!(error),
            Some(reply) => Ok(reply),
            None => anyhow::bail!("登录界面被控服务断开了连接"),
        }
    }
}

const MAX_MESSAGE: usize = 1 << 20;

use std::io::Read as _;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_record_is_a_non_root_uid() {
        assert_eq!(parse_owner("1000\n").unwrap(), 1000);
        assert!(parse_owner("0").is_err());
        assert!(parse_owner("a401").is_err());
        assert!(parse_owner("").is_err());
    }

    #[test]
    fn messages_round_trip_line_by_line() {
        let (left, right) = UnixStream::pair().unwrap();
        let mut left = Channel::new(left).unwrap();
        let mut right = Channel::new(right).unwrap();
        left.send(&Request::Configure { login_screen: true })
            .unwrap();
        left.send(&Request::Status).unwrap();
        assert!(matches!(
            right.receive::<Request>().unwrap(),
            Some(Request::Configure { login_screen: true })
        ));
        assert!(matches!(
            right.receive::<Request>().unwrap(),
            Some(Request::Status)
        ));
        drop(left);
        assert!(right.receive::<Request>().unwrap().is_none());
    }

    #[test]
    fn oversized_messages_are_refused() {
        let (left, right) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let mut left = left;
            let _ = left.write_all(&vec![b'a'; MAX_MESSAGE + 10]);
        });
        let mut right = Channel::new(right).unwrap();
        assert!(right.receive::<Request>().is_err());
        drop(right);
        let _ = writer.join();
    }
}
