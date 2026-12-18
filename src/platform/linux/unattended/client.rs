//! 属主控制中心这一侧：读服务状态、开关登录界面被控、上线前请服务让出在线、
//! 安装与卸载服务。
use super::{Channel, Reply, Request, Status};
use anyhow::{Context, Result, bail, ensure};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 服务登记的属主是不是当前用户。
pub(crate) fn installed_for_me() -> bool {
    // SAFETY: 只读当前进程的 uid。
    super::owner().ok().flatten() == Some(unsafe { libc::getuid() })
}

/// 设置页看到的样子。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Installation {
    /// 系统里没有安装包装的服务单元（便携运行）。
    Unsupported(String),
    NotInstalled,
    /// 装给了另一个用户。
    OtherOwner(u32),
    /// 装给了自己；`Err` 是服务没在运行或答不上来的原因。
    Mine(Result<Status, String>),
}

pub(crate) fn installation() -> Installation {
    if let Some(reason) = super::install::unsupported() {
        return Installation::Unsupported(reason);
    }
    match super::owner() {
        Ok(None) => Installation::NotInstalled,
        // SAFETY: 只读当前进程的 uid。
        Ok(Some(owner)) if owner != unsafe { libc::getuid() } => Installation::OtherOwner(owner),
        Ok(Some(_)) => Installation::Mine(status().map_err(|error| format!("{error:#}"))),
        Err(error) => Installation::Unsupported(format!("{error:#}")),
    }
}

fn call(request: &Request) -> Result<Reply> {
    ensure!(installed_for_me(), "登录界面被控服务不属于当前用户");
    Channel::connect(Duration::from_secs(10))?.call(request)
}

pub(crate) fn status() -> Result<Status> {
    match call(&Request::Status)? {
        Reply::Status(status) => Ok(status),
        other => bail!("服务的答复无效：{other:?}"),
    }
}

/// 把当前账号同步给服务；没登录时让服务清掉副本。
pub(crate) fn sync() -> Result<()> {
    let records = crate::account::auth::unattended::collect()?;
    match call(&Request::Sync(records))? {
        Reply::Done => Ok(()),
        other => bail!("服务的答复无效：{other:?}"),
    }
}

/// 开关登录界面被控；开之前先同步一次，服务立刻就有账号可用。
pub(crate) fn configure(login_screen: bool) -> Result<()> {
    if login_screen {
        sync()?;
    }
    match call(&Request::Configure { login_screen })? {
        Reply::Done => Ok(()),
        other => bail!("服务的答复无效：{other:?}"),
    }
}

/// 被控设置保存后，服务手里那份也跟着更新（开着这项功能时）。在后台线程里做。
pub(crate) fn settings_saved() {
    if !installed_for_me() {
        return;
    }
    std::thread::spawn(|| {
        if status().is_ok_and(|status| status.login_screen)
            && let Err(error) = sync()
        {
            tracing::warn!(error = %format!("{error:#}"), "被控设置没能同步给登录界面被控服务");
        }
    });
}

/// 控制中心占着在线。丢弃时先把最新的账号（或注销）同步给服务，再断开，
/// 服务随后可以接手登录界面。
pub(crate) struct Hold(Option<Channel>);

impl Drop for Hold {
    fn drop(&mut self) {
        let Some(mut channel) = self.0.take() else {
            return;
        };
        let records = match crate::account::auth::unattended::collect() {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "下线时没能读取账号，服务保留原来的副本");
                return;
            }
        };
        let _ = channel
            .reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)));
        match channel.call(&Request::Sync(records)) {
            Ok(_) => tracing::info!("已把在线交还登录界面被控服务"),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "下线时同步账号给服务失败")
            }
        }
    }
}

pub(crate) enum Step {
    /// 还在等服务让出在线，稍后再问。
    Pending,
    /// 可以上线了；`None` 表示服务没装给自己或者联系不上，照常上线。
    Ready(Option<Hold>),
}

/// 等服务答复期间的连接；`reserve_presence` 每 100 毫秒问一次，不能阻塞。
static PENDING: Mutex<Option<(Channel, Instant)>> = Mutex::new(None);
/// 服务让出在线最多等这么久（它要先让子进程下线），之后照常上线。
const HOLD_WAIT: Duration = Duration::from_secs(15);

pub(crate) fn hold_step() -> Step {
    if !installed_for_me() {
        return Step::Ready(None);
    }
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending.is_none() {
        match begin_hold() {
            Ok(channel) => *pending = Some((channel, Instant::now())),
            Err(error) => {
                tracing::info!(error = %format!("{error:#}"), "登录界面被控服务不可用，照常上线");
                return Step::Ready(None);
            }
        }
    }
    let (channel, started) = pending.as_mut().expect("pending hold");
    match poll_reply(channel) {
        Ok(Some(Reply::Held)) => {
            let (channel, _) = pending.take().expect("pending hold");
            Step::Ready(Some(Hold(Some(channel))))
        }
        Ok(None) if started.elapsed() < HOLD_WAIT => Step::Pending,
        Ok(None) => {
            pending.take();
            tracing::warn!("登录界面被控服务迟迟没有让出在线，照常上线");
            Step::Ready(None)
        }
        Ok(Some(other)) => {
            pending.take();
            tracing::warn!(reply = ?other, "登录界面被控服务的答复无效，照常上线");
            Step::Ready(None)
        }
        Err(error) => {
            pending.take();
            tracing::warn!(error = %format!("{error:#}"), "登录界面被控服务没能让出在线，照常上线");
            Step::Ready(None)
        }
    }
}

fn begin_hold() -> Result<Channel> {
    let mut channel = Channel::connect(Duration::from_secs(3))?;
    // 先同步：属主改过被控设置或换了账号，登录界面下次用的就是新的。
    match crate::account::auth::unattended::collect() {
        Ok(records) => match channel.call(&Request::Sync(records)) {
            Ok(_) => (),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "同步账号给登录界面被控服务失败")
            }
        },
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "没能读取账号，登录界面被控服务保留原来的副本")
        }
    }
    channel.send(&Request::Hold)?;
    Ok(channel)
}

/// 答复整行到了才读，读之前用 peek 看一眼，所以不会半行读走。
fn poll_reply(channel: &mut Channel) -> Result<Option<Reply>> {
    use std::os::fd::AsRawFd as _;
    if !channel.reader.buffer().contains(&b'\n') {
        let mut buffer = [0u8; 4096];
        // SAFETY: 往本地缓冲区 peek，不消费数据。
        let peeked = unsafe {
            libc::recv(
                channel.reader.get_ref().as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if peeked < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error.into());
        }
        if peeked == 0 {
            bail!("登录界面被控服务断开了连接");
        }
        if !buffer[..peeked as usize].contains(&b'\n') {
            return Ok(None);
        }
    }
    match channel.receive::<Reply>()? {
        Some(Reply::Error(error)) => bail!(error),
        Some(reply) => Ok(Some(reply)),
        None => bail!("登录界面被控服务断开了连接"),
    }
}

/// 经 pkexec 以 root 安装并启动服务，属主是当前用户。
pub(crate) fn install() -> Result<()> {
    privileged("install")?;
    // 服务刚起来，等它的套接字就绪再同步。
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match sync() {
            Ok(()) => return Ok(()),
            Err(error) if Instant::now() >= deadline => {
                return Err(error.context("服务已安装，但同步账号失败"));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(300)),
        }
    }
}

/// 经 pkexec 以 root 停用并卸载服务，删掉服务保存的账号副本。
pub(crate) fn uninstall() -> Result<()> {
    privileged("uninstall")
}

fn privileged(action: &str) -> Result<()> {
    let output = std::process::Command::new("pkexec")
        .arg(super::install::EXECUTABLE)
        .args(["service", action])
        .output()
        .context("无法执行 pkexec，请确认已安装 polkit")?;
    match output.status.code() {
        Some(0) => Ok(()),
        // pkexec：用户取消或认证失败。
        Some(126) | Some(127) => bail!("没有获得管理员授权"),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.trim();
            bail!(
                "{}",
                if reason.is_empty() {
                    "以管理员身份执行失败".to_owned()
                } else {
                    reason.to_owned()
                }
            )
        }
    }
}
