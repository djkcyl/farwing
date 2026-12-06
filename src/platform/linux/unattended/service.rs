//! `OpenUUYC service run`：登录界面被控服务的主进程。
//!
//! 它不碰画面，也不联网：保管账号副本、回答属主控制中心与登录界面的报到、
//! 在「属主开了这项功能、手里有账号、seat0 上正显示一个已授权的 X11 登录界面、
//! 控制中心没有占着在线」这四条都成立时拉起 [`super::host`] 子进程，任何一条
//! 不成立就让它退出。
use super::{Channel, Reply, Request, Status, logind};
use anyhow::{Context, Result, bail, ensure};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const CONFIG: &str = "config.json";
/// 同时处理的连接数。属主一条在线占用、偶尔几条查询，登录界面一条报到。
const MAX_CONNECTIONS: usize = 16;
/// 子进程起不来或退出后，隔多久再试。
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// 子进程收到 SIGTERM 后给它多久下线。
const STOP_GRACE: Duration = Duration::from_secs(8);

#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Copy)]
struct Config {
    login_screen: bool,
}

/// 报到过、已授权的登录界面。
#[derive(Clone)]
struct Greeter {
    session: String,
    display: String,
}

#[derive(Default)]
struct Inner {
    config: Config,
    synced: bool,
    greeter: Option<Greeter>,
    holds: usize,
    hosting: bool,
    wayland_greeter: bool,
    connections: usize,
    stop: bool,
}

struct State {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl State {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn status(&self) -> Status {
        let inner = self.lock();
        Status {
            login_screen: inner.config.login_screen,
            synced: inner.synced,
            greeter: inner.greeter.is_some(),
            hosting: inner.hosting,
            held: inner.holds > 0,
            wayland_greeter: inner.wayland_greeter,
        }
    }
}

fn config_path() -> std::path::PathBuf {
    Path::new(super::STATE_DIR).join(CONFIG)
}

fn load_config() -> Config {
    std::fs::read(config_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_config(config: Config) -> Result<()> {
    let path = config_path();
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec(&config)?)?;
    std::fs::rename(&temporary, &path).context("无法保存登录界面被控设置")
}

/// 本服务的系统用户 uid。
pub(super) fn service_uid() -> Result<u32> {
    let name = std::ffi::CString::new(super::USER)?;
    // SAFETY: getpwnam 返回静态缓冲区里的记录，只读一个字段，且只在本线程读。
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    ensure!(!entry.is_null(), "系统里没有 {} 用户", super::USER);
    Ok(unsafe { (*entry).pw_uid })
}

/// 内核报给我们的对端身份。
pub(super) fn peer(stream: &UnixStream) -> Result<libc::ucred> {
    use std::os::fd::AsRawFd as _;
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: 长度与结构体一致，fd 是本进程持有的已连接套接字。
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &mut length,
        )
    };
    ensure!(result == 0 && credentials.pid > 0, "无法读取对端的身份");
    Ok(credentials)
}

pub(crate) fn run() -> Result<()> {
    // SAFETY: 只读当前进程的 uid。
    ensure!(
        unsafe { libc::geteuid() } == service_uid()?,
        "登录界面被控服务只能以 {} 用户运行（由 systemd 启动）",
        super::USER
    );
    let owner = super::owner()?.context("登录界面被控服务尚未安装")?;
    let state = Arc::new(State {
        inner: Mutex::new(Inner {
            config: load_config(),
            synced: crate::account::auth::unattended::present().unwrap_or(false),
            ..Default::default()
        }),
        changed: Condvar::new(),
    });
    install_signals()?;
    let socket = super::socket_path();
    match std::fs::remove_file(&socket) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("无法清理旧的服务套接字");
        }
        _ => (),
    }
    let listener = UnixListener::bind(&socket).context("无法创建服务套接字")?;
    // 登录界面（gdm）与属主都要连得上；能做什么由 SO_PEERCRED 决定。
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
    tracing::info!(
        owner,
        login_screen = state.status().login_screen,
        "登录界面被控服务已启动"
    );

    {
        let state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("unattended-accept".into())
            .spawn(move || accept(listener, state, owner))?;
    }
    let result = supervise(&state);
    // 让 accept 醒过来，看到 stop 后退出。
    let _ = UnixStream::connect(&socket);
    let _ = std::fs::remove_file(&socket);
    tracing::info!("登录界面被控服务已停止");
    result
}

fn accept(listener: UnixListener, state: Arc<State>, owner: u32) {
    for stream in listener.incoming() {
        if state.lock().stop {
            return;
        }
        let Ok(stream) = stream else { continue };
        {
            let mut inner = state.lock();
            if inner.connections >= MAX_CONNECTIONS {
                continue;
            }
            inner.connections += 1;
        }
        let state = Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("unattended-connection".into())
            .spawn({
                let state = Arc::clone(&state);
                move || {
                    if let Err(error) = serve(stream, &state, owner) {
                        tracing::debug!(error = %format!("{error:#}"), "服务连接结束");
                    }
                    state.lock().connections -= 1;
                    state.changed.notify_all();
                }
            });
        if spawned.is_err() {
            state.lock().connections -= 1;
        }
    }
}

fn serve(stream: UnixStream, state: &State, owner: u32) -> Result<()> {
    let credentials = peer(&stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut channel = Channel::new(stream)?;
    if credentials.uid == owner {
        serve_owner(&mut channel, state)
    } else {
        serve_greeter(&mut channel, state, credentials)
    }
}

fn reply(channel: &mut Channel, result: Result<Reply>) -> Result<()> {
    channel.send(&result.unwrap_or_else(|error| Reply::Error(format!("{error:#}"))))
}

fn serve_owner(channel: &mut Channel, state: &State) -> Result<()> {
    while let Some(request) = channel.receive::<Request>()? {
        match request {
            Request::Sync(records) => {
                let result = sync(state, records);
                reply(channel, result.map(|_| Reply::Done))?;
            }
            Request::Configure { login_screen } => {
                let result = (|| {
                    let mut config = state.lock().config;
                    config.login_screen = login_screen;
                    save_config(config)?;
                    state.lock().config = config;
                    state.changed.notify_all();
                    tracing::info!(login_screen, "属主更改了登录界面被控");
                    Ok(Reply::Done)
                })();
                reply(channel, result)?;
            }
            Request::Status => reply(channel, Ok(Reply::Status(state.status())))?,
            Request::Hold => return hold(channel, state),
            Request::Greeter { .. } | Request::Granted => {
                reply(channel, Err(anyhow::anyhow!("属主不是登录界面")))?
            }
        }
    }
    Ok(())
}

fn sync(state: &State, records: Option<crate::account::auth::unattended::Records>) -> Result<()> {
    let clearing = records.is_none();
    crate::account::auth::unattended::store(records)?;
    let synced = crate::account::auth::unattended::present()?;
    state.lock().synced = synced;
    state.changed.notify_all();
    tracing::info!(clearing, synced, "属主同步了账号副本");
    Ok(())
}

/// 控制中心要上线：先让子进程下线，再答复；连接一直保持到控制中心下线，
/// 期间它还可以再同步一次账号（下线前的最新状态）。
fn hold(channel: &mut Channel, state: &State) -> Result<()> {
    state.lock().holds += 1;
    state.changed.notify_all();
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + STOP_GRACE + Duration::from_secs(4);
        let mut inner = state.lock();
        while inner.hosting && !inner.stop {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "登录界面上的被控没能及时下线");
            inner = state
                .changed
                .wait_timeout(inner, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(inner);
        channel.send(&Reply::Held)?;
        tracing::info!("控制中心接管在线");
        channel.reader.get_ref().set_read_timeout(None)?;
        while let Some(request) = channel.receive::<Request>()? {
            match request {
                Request::Sync(records) => {
                    let result = sync(state, records);
                    reply(channel, result.map(|_| Reply::Done))?;
                }
                _ => reply(channel, Err(anyhow::anyhow!("占用在线期间只能同步账号")))?,
            }
        }
        Ok(())
    })();
    state.lock().holds -= 1;
    state.changed.notify_all();
    tracing::info!("控制中心交还在线");
    result
}

fn serve_greeter(channel: &mut Channel, state: &State, credentials: libc::ucred) -> Result<()> {
    let Some(Request::Greeter { display }) = channel.receive::<Request>()? else {
        return reply(channel, Err(anyhow::anyhow!("只接受属主与登录界面的连接")));
    };
    let checked = (|| -> Result<Greeter> {
        let session = logind::session_of(credentials.pid as u32)?;
        ensure!(
            session.is_local_greeter() && session.uid == credentials.uid,
            "对端不是 seat0 上正在显示的 X11 登录界面"
        );
        ensure!(
            display_belongs(&display, credentials.uid)?,
            "DISPLAY 不属于这个登录界面"
        );
        let inner = state.lock();
        ensure!(inner.config.login_screen, "属主没有开启登录界面被控");
        ensure!(inner.synced, "服务还没有可用的账号");
        Ok(Greeter {
            session: session.path,
            display,
        })
    })();
    let greeter = match checked {
        Ok(greeter) => greeter,
        Err(error) => {
            tracing::info!(error = %format!("{error:#}"), uid = credentials.uid, "拒绝了登录界面的报到");
            return reply(channel, Err(error));
        }
    };
    channel.send(&Reply::Grant)?;
    match channel.receive::<Request>()? {
        Some(Request::Granted) => {
            tracing::info!(display = %greeter.display, session = %greeter.session, "登录界面已授权");
            state.lock().greeter = Some(greeter);
            state.changed.notify_all();
            channel.send(&Reply::Done)
        }
        _ => bail!("登录界面没有完成授权"),
    }
}

/// `DISPLAY` 形如 `:N`，而且 `/tmp/.X11-unix/XN` 这个套接字属于报到的那个用户。
fn display_belongs(display: &str, uid: u32) -> Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(number) = display.strip_prefix(':') else {
        return Ok(false);
    };
    if number.is_empty() || number.len() > 4 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(false);
    }
    let socket = Path::new("/tmp/.X11-unix").join(format!("X{number}"));
    Ok(std::fs::symlink_metadata(socket).is_ok_and(|metadata| metadata.uid() == uid))
}

fn supervise(state: &State) -> Result<()> {
    let mut child: Option<(Child, String)> = None;
    let mut next_start = Instant::now();
    let mut next_adopt = Instant::now();
    loop {
        let (stop, greeter, desired, enabled) = {
            let inner = state.lock();
            (
                inner.stop,
                inner.greeter.clone(),
                inner.config.login_screen && inner.synced && inner.holds == 0,
                inner.config.login_screen,
            )
        };
        if stop || STOP.load(std::sync::atomic::Ordering::Acquire) {
            tracing::info!("登录界面被控服务收到退出信号");
            state.lock().stop = true;
            break;
        }
        // 登录界面结束（有人登录了）或不在前台了，就作废它的授权。
        let greeter = greeter.filter(|greeter| {
            let current = logind::session(&greeter.session).is_ok_and(|s| s.is_local_greeter());
            if !current {
                tracing::info!(session = %greeter.session, "登录界面已不在前台");
                let mut inner = state.lock();
                if inner
                    .greeter
                    .as_ref()
                    .is_some_and(|g| g.session == greeter.session)
                {
                    inner.greeter = None;
                }
            }
            current
        });
        // 服务重启过（升级）时，前台的登录界面早就报到过了，不会再报到一次；
        // 授权还在（连得上它的 X）就直接接手。顺便记下前台登录界面是不是
        // Wayland，那种登录界面不会来报到，要告诉用户原因。
        let greeter = match greeter {
            Some(greeter) => Some(greeter),
            None if enabled && Instant::now() >= next_adopt => {
                next_adopt = Instant::now() + ADOPT_INTERVAL;
                let shown = logind::seat0_active()
                    .ok()
                    .flatten()
                    .filter(logind::Session::is_shown_greeter);
                if let Some(session) = &shown {
                    observe_greeter(state, session);
                }
                shown
                    .filter(|_| desired)
                    .and_then(adopt)
                    .inspect(|found| {
                        tracing::info!(display = %found.display, session = %found.session, "接手了已授权的登录界面");
                        state.lock().greeter = Some(found.clone());
                    })
            }
            None => None,
        };
        if let Some((process, _)) = child.as_mut()
            && let Ok(Some(status)) = process.try_wait()
        {
            tracing::warn!(%status, "登录界面被控子进程退出了");
            child = None;
            next_start = Instant::now() + RESTART_DELAY;
        }
        let wanted = greeter.clone().filter(|_| desired).map(|g| g.display);
        match (&child, &wanted) {
            (Some((_, running)), Some(display)) if running == display => (),
            (Some(_), _) => {
                if let Some((process, running)) = child.take() {
                    tracing::info!(display = %running, "让登录界面被控子进程下线");
                    stop_child(process);
                }
            }
            (None, Some(display)) if Instant::now() >= next_start => match spawn_child(display) {
                Ok(process) => {
                    let shown: &str = display;
                    tracing::info!(display = shown, pid = process.id(), "登录界面开始被控");
                    child = Some((process, display.clone()));
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "登录界面被控子进程没能启动");
                    next_start = Instant::now() + RESTART_DELAY;
                }
            },
            (None, _) => (),
        }
        // 属主关掉了这项功能：子进程已经下线，撤销登录界面给的授权，忘掉这个
        // 登录界面。控制中心暂时接管、服务重启时授权留着，回来还能接着被控。
        if !enabled
            && child.is_none()
            && let Some(greeter) = greeter
        {
            match super::greeter::revoke(&greeter.display) {
                Ok(()) => tracing::info!(display = %greeter.display, "已撤销登录界面给的授权"),
                Err(error) => {
                    tracing::debug!(error = %format!("{error:#}"), "撤销登录界面授权失败")
                }
            }
            let mut inner = state.lock();
            if inner
                .greeter
                .as_ref()
                .is_some_and(|g| g.session == greeter.session)
            {
                inner.greeter = None;
            }
        }
        let mut inner = state.lock();
        inner.hosting = child.is_some();
        state.changed.notify_all();
        let _ = state
            .changed
            .wait_timeout(inner, Duration::from_millis(500))
            .unwrap_or_else(|e| e.into_inner());
    }
    if let Some((process, _)) = child {
        stop_child(process);
    }
    state.lock().hosting = false;
    state.changed.notify_all();
    Ok(())
}

/// 多久找一次可以接手的登录界面。
const ADOPT_INTERVAL: Duration = Duration::from_secs(5);

/// 记下 seat0 前台登录界面的类型；变成 Wayland 时记一条警告。
fn observe_greeter(state: &State, session: &logind::Session) {
    let wayland = session.kind == "wayland";
    let mut inner = state.lock();
    if inner.wayland_greeter != wayland {
        inner.wayland_greeter = wayland;
        if wayland {
            tracing::warn!(session = %session.path, "{}", super::WAYLAND_GREETER);
        }
    }
}

/// seat0 前台是本地 X11 登录界面，而且它的某个 X 显示已经让本服务连得上。
fn adopt(session: logind::Session) -> Option<Greeter> {
    use std::os::unix::fs::MetadataExt as _;
    if !session.is_local_greeter() {
        return None;
    }
    let entries = std::fs::read_dir("/tmp/.X11-unix").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|name| name.strip_prefix('X')) else {
            continue;
        };
        let display = format!(":{number}");
        let owned = entry
            .path()
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.uid() == session.uid);
        if owned
            && display_belongs(&display, session.uid).unwrap_or(false)
            && x11rb::connect(Some(&display)).is_ok()
        {
            return Some(Greeter {
                session: session.path,
                display,
            });
        }
    }
    None
}

fn spawn_child(display: &str) -> Result<Child> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command
        .args(["service", "host"])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", super::STATE_DIR)
        .env(
            "LANG",
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
        )
        .env("DISPLAY", display)
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_SEAT", "seat0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // SAFETY: pre_exec 里只调用异步信号安全的 prctl。服务进程被杀时子进程跟着退出。
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("无法启动登录界面被控子进程")
}

fn stop_child(mut child: Child) {
    // SAFETY: 只给自己的子进程发信号。
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::warn!(pid = child.id(), "登录界面被控子进程没有按时退出，强制结束");
    let _ = child.kill();
    let _ = child.wait();
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::Release);
}

/// SIGTERM/SIGINT 只设一个标志，主循环最迟半秒后看到。
fn install_signals() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: 处理函数只写一个原子变量，是异步信号安全的。
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            ensure!(
                libc::sigaction(signal, &action, std::ptr::null_mut()) == 0,
                "无法安装信号处理"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::display_belongs;

    #[test]
    fn display_must_be_a_local_number() {
        for display in ["", ":", "0", ":a", ":0.0", "host:0", ":00000", ":../X0"] {
            assert!(!display_belongs(display, 0).unwrap(), "{display}");
        }
    }
}
