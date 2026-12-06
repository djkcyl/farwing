//! 向 systemd-logind 打听一个进程属于哪个会话、那个会话是不是 seat0 上正在
//! 显示的登录界面。这些属性任何用户都能读，不需要 polkit。
use anyhow::{Context, Result};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

const DESTINATION: &str = "org.freedesktop.login1";
const SESSION: &str = "org.freedesktop.login1.Session";

fn system() -> Result<Connection> {
    Connection::system().context("无法连接系统 D-Bus")
}

/// 一个 logind 会话里我们关心的那几项。
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Session {
    pub path: String,
    pub class: String,
    pub kind: String,
    pub seat: String,
    pub active: bool,
    pub remote: bool,
    pub uid: u32,
}

impl Session {
    /// seat0 上本地的登录界面，并且正在显示；不论 X11 还是 Wayland。
    pub fn is_shown_greeter(&self) -> bool {
        self.class == "greeter" && self.seat == "seat0" && self.active && !self.remote
    }

    /// seat0 上本地的 X11 登录界面，并且正在显示。
    pub fn is_local_greeter(&self) -> bool {
        self.is_shown_greeter() && self.kind == "x11"
    }
}

/// `pid` 所在的会话。
pub(super) fn session_of(pid: u32) -> Result<Session> {
    let connection = system()?;
    let manager = Proxy::new(
        &connection,
        DESTINATION,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let path: OwnedObjectPath = manager
        .call("GetSessionByPID", &(pid,))
        .context("对端进程不属于任何登录会话")?;
    read(&connection, path.as_str())
}

/// seat0 上正在前台的会话；没有时为 `None`。
pub(super) fn seat0_active() -> Result<Option<Session>> {
    let connection = system()?;
    let seat = Proxy::new(
        &connection,
        DESTINATION,
        "/org/freedesktop/login1/seat/seat0",
        "org.freedesktop.login1.Seat",
    )?;
    let (id, path): (String, OwnedObjectPath) = seat.get_property("ActiveSession")?;
    if id.is_empty() {
        return Ok(None);
    }
    read(&connection, path.as_str()).map(Some)
}

/// 按对象路径重读一个会话；会话已经结束时返回错误。
pub(super) fn session(path: &str) -> Result<Session> {
    read(&system()?, path)
}

fn read(connection: &Connection, path: &str) -> Result<Session> {
    let proxy = Proxy::new(connection, DESTINATION, path, SESSION)?;
    let (seat, _): (String, OwnedObjectPath) = proxy.get_property("Seat")?;
    let (uid, _): (u32, OwnedObjectPath) = proxy.get_property("User")?;
    Ok(Session {
        path: path.to_owned(),
        class: proxy.get_property("Class")?,
        kind: proxy.get_property("Type")?,
        seat,
        active: proxy.get_property("Active")?,
        remote: proxy.get_property("Remote")?,
        uid,
    })
}
