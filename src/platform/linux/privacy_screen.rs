//! Linux X11 privacy screen: RandR CRTC zero-gamma blackout, XFixes cursor
//! hiding, XInput2 physical-slave input blocking (while keeping XTest remote
//! injection active), `Ctrl+Alt+Shift+P` emergency exit + logind lock, and a
//! pipe-EOF crash-recovery watchdog so a `SIGKILL` or crash never strands the
//! local monitor in black.
//!
//! Wayland sessions (including XWayland) do not apply X11 CRTC gamma ramps to
//! physical outputs, so `check_os_support()` honestly returns `false` there.
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead as _, BufReader, Write as _},
    os::{
        fd::{AsRawFd as _, BorrowedFd, OwnedFd},
        unix::process::CommandExt as _,
    },
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection as _,
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        xfixes::ConnectionExt as _,
        xinput::{ConnectionExt as _, DeviceType, EventMask, GrabOwner, XIEventMask},
        xproto::{ConnectionExt as _, GrabMode, GrabStatus, Keysym, Window},
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const MAX_DECODED_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
const GAMMA_GUARD_INTERVAL: Duration = Duration::from_millis(150);

// X11 keysyms for emergency exit chord (Ctrl+Alt+Shift+P).
const XK_SHIFT_L: Keysym = 0xffe1;
const XK_SHIFT_R: Keysym = 0xffe2;
const XK_CONTROL_L: Keysym = 0xffe3;
const XK_CONTROL_R: Keysym = 0xffe4;
const XK_ALT_L: Keysym = 0xffe9;
const XK_ALT_R: Keysym = 0xffea;
const XK_P_UPPER: Keysym = 0x0050;
const XK_P_LOWER: Keysym = 0x0070;

// X11 core modifier bits (effective mask in XI2 KeyEvent).
const X11_SHIFT_MASK: u32 = 1 << 0;
const X11_CONTROL_MASK: u32 = 1 << 2;
const X11_MOD1_MASK: u32 = 1 << 3;

#[derive(Clone)]
pub(crate) struct DecodedImage {
    #[allow(dead_code)]
    pub width: u32,
    #[allow(dead_code)]
    pub height: u32,
    #[allow(dead_code)]
    pub bgra: Vec<u8>,
}

#[derive(Clone, Default)]
pub(crate) struct ScreensaverBitmaps {
    #[allow(dead_code)]
    pub primary: Option<Arc<DecodedImage>>,
    #[allow(dead_code)]
    pub vertical: Option<Arc<DecodedImage>>,
}

pub(crate) fn decode_screensaver_image(bytes: &[u8]) -> Result<DecodedImage> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("无法识别屏保图片格式")?;
    let (w, h) = reader.into_dimensions().context("无法读取屏保图片尺寸")?;
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_DECODED_IMAGE_PIXELS,
        "屏保图片尺寸超限 ({w}x{h})"
    );
    let dyn_img = image::load_from_memory(bytes).context("屏保图片解码失败")?;
    let rgba = dyn_img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = rgba.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(DecodedImage {
        width,
        height,
        bgra,
    })
}

fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE")
            .ok()
            .is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
}

/// Returns true on a pure Xorg session where RandR exposes at least one CRTC
/// with a programmable gamma ramp and XInput2 (`>= 2.0`) is available.
pub(crate) fn check_os_support() -> bool {
    if is_wayland_session() {
        return false;
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return false;
    };
    let root = conn.setup().roots[screen_num].root;
    let xi_ok = conn
        .xinput_xi_query_version(2, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|v| v.major_version >= 2);
    if !xi_ok {
        return false;
    }
    let Ok(res) = conn
        .randr_get_screen_resources_current(root)
        .and_then(|c| Ok(c.reply()))
    else {
        return false;
    };
    let Ok(res) = res else {
        return false;
    };
    res.crtcs.into_iter().any(|crtc| {
        conn.randr_get_crtc_gamma_size(crtc)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.size > 0)
    })
}

/// Xorg RandR + XInput2 slave grabs run with normal desktop user privileges;
/// Windows' `TokenUIAccess` is not needed here.
pub(crate) fn has_ui_access() -> bool {
    true
}

pub(crate) fn is_rdp_session() -> bool {
    false
}

/// Advertised `PbFeatureFlag.private_screen` level:
/// `1` = Normal privacy screen (pure-black CRTC gamma blackout on Xorg),
/// `0` = unsupported (Wayland or missing RandR/XInput2).
pub(crate) fn advertised_level() -> i32 {
    if check_os_support() { 1 } else { 0 }
}

pub(crate) fn lock_workstation() {
    if let Err(error) = super::system_power::lock_session() {
        tracing::warn!(%error, "Linux session lock failed");
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedCrtcGamma {
    crtc: u32,
    red: Vec<u16>,
    green: Vec<u16>,
    blue: Vec<u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RecoverySnapshot {
    crtcs: Vec<SavedCrtcGamma>,
}

fn is_all_zero(ramp: &[u16]) -> bool {
    ramp.iter().all(|&v| v == 0)
}

fn snapshot_crtcs(conn: &RustConnection, root: Window) -> Result<Vec<SavedCrtcGamma>> {
    let res = conn
        .randr_get_screen_resources_current(root)
        .context("查询 RandR 屏幕资源失败")?
        .reply()
        .context("读取 RandR 屏幕资源失败")?;
    let mut saved = Vec::new();
    for crtc in res.crtcs {
        let size = conn
            .randr_get_crtc_gamma_size(crtc)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.size);
        if size == 0 {
            continue;
        }
        if let Ok(reply) = conn.randr_get_crtc_gamma(crtc).and_then(|c| Ok(c.reply()))
            && let Ok(gamma) = reply
            && !gamma.red.is_empty()
        {
            saved.push(SavedCrtcGamma {
                crtc,
                red: gamma.red,
                green: gamma.green,
                blue: gamma.blue,
            });
        }
    }
    Ok(saved)
}

fn zero_crtc(conn: &RustConnection, crtc: u32, len: usize) -> Result<()> {
    let zeros = vec![0u16; len];
    conn.randr_set_crtc_gamma(crtc, &zeros, &zeros, &zeros)
        .context("写入全零 CRTC 伽马失败")?
        .check()
        .context("X11 拒绝写入全零 CRTC 伽马")?;
    Ok(())
}

fn restore_crtcs(conn: &RustConnection, snapshot: &RecoverySnapshot) {
    for entry in &snapshot.crtcs {
        if let Err(error) = conn
            .randr_set_crtc_gamma(entry.crtc, &entry.red, &entry.green, &entry.blue)
            .map_err(anyhow::Error::from)
            .and_then(|cookie| cookie.check().map_err(anyhow::Error::from))
        {
            tracing::warn!(crtc = entry.crtc, %error, "failed to restore CRTC gamma ramp");
        }
    }
    let _ = conn.sync();
}

/// Pipe-EOF crash-recovery watchdog process.
///
/// The parent arms it with the saved CRTC gamma ramps BEFORE zeroing any
/// display. If the parent crashes or is `SIGKILL`ed, the kernel closes the pipe
/// immediately and this watchdog restores every CRTC gamma ramp.
struct Watchdog {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Watchdog {
    fn arm(snapshot: &RecoverySnapshot) -> Result<Self> {
        let exe = std::env::current_exe().context("定位当前 OpenUUYC 可执行文件失败")?;
        let mut cmd = Command::new(exe);
        cmd.arg("privacy-recovery")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Detach into its own session/process group so Ctrl-C or parent cgroup
        // signals do not kill the watchdog before it finishes restoring gamma.
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().context("启动隐私屏崩溃恢复守护进程失败")?;
        let mut stdin = child.stdin.take().context("守护进程缺少标准输入")?;
        let stdout = child.stdout.take().context("守护进程缺少标准输出")?;

        let payload = serde_json::to_string(snapshot).context("序列化伽马备份失败")?;
        writeln!(stdin, "arm {payload}").context("发送隐私屏恢复数据失败")?;
        stdin.flush().context("刷新隐私屏恢复管道失败")?;

        // Wait up to 2s for the watchdog to confirm it has received & latched
        // the saved gamma ramps before we darken the physical display.
        let mut line = String::new();
        let ready = wait_readable(stdout.as_raw_fd(), Duration::from_secs(2))?;
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            bail!("隐私屏崩溃恢复守护进程响应超时");
        }
        let mut reader = BufReader::new(stdout);
        reader
            .read_line(&mut line)
            .context("读取隐私屏恢复守护确认失败")?;
        if line.trim() != "armed" {
            let _ = child.kill();
            let _ = child.wait();
            bail!("隐私屏崩溃恢复守护进程未就绪");
        }
        Ok(Self {
            child,
            stdin: Some(stdin),
        })
    }

    fn update(&mut self, snapshot: &RecoverySnapshot) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        if let Ok(payload) = serde_json::to_string(snapshot) {
            let _ = writeln!(stdin, "update {payload}");
            let _ = stdin.flush();
        }
    }

    fn disarm(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "disarm");
            let _ = stdin.flush();
        }
        let _ = self.child.wait();
    }
}

fn wait_readable(fd: i32, timeout: Duration) -> Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error()).context("等待管道可读失败");
    }
    Ok(rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0)
}

/// Entry point for hidden `OpenUUYC privacy-recovery` watchdog subcommand.
pub(crate) fn run_recovery_watchdog() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    let mut saved: Option<RecoverySnapshot> = None;
    let mut disarmed = false;
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // Parent closed pipe (crash / SIGKILL)
            Ok(_) => {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("arm ") {
                    let parsed: RecoverySnapshot =
                        serde_json::from_str(rest).context("解析初始伽马备份失败")?;
                    saved = Some(parsed);
                    writeln!(writer, "armed")?;
                    writer.flush()?;
                } else if let Some(rest) = trimmed.strip_prefix("update ") {
                    if let Ok(parsed) = serde_json::from_str::<RecoverySnapshot>(rest) {
                        saved = Some(parsed);
                    }
                } else if trimmed == "disarm" {
                    disarmed = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }

    if !disarmed
        && let Some(snapshot) = saved
        && !snapshot.crtcs.is_empty()
    {
        for attempt in 0..5 {
            if let Ok((conn, _)) = RustConnection::connect(None) {
                restore_crtcs(&conn, &snapshot);
                break;
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Ok(())
}

/// Tracks physical `Ctrl + Alt + Shift + P` presses from grabbed XInput2 slave keyboards.
#[derive(Default)]
struct HotkeyTracker {
    ctrl_codes: HashSet<u32>,
    alt_codes: HashSet<u32>,
    shift_codes: HashSet<u32>,
    p_codes: HashSet<u32>,
    held_ctrl: HashSet<u32>,
    held_alt: HashSet<u32>,
    held_shift: HashSet<u32>,
}

impl HotkeyTracker {
    fn from_x11(conn: &RustConnection) -> Self {
        let min = conn.setup().min_keycode;
        let max = conn.setup().max_keycode;
        let count = max.saturating_sub(min).saturating_add(1);
        let Ok(cookie) = conn.get_keyboard_mapping(min, count) else {
            return Self::default();
        };
        let Ok(reply) = cookie.reply() else {
            return Self::default();
        };
        Self::from_mapping(min, usize::from(reply.keysyms_per_keycode), &reply.keysyms)
    }

    fn from_mapping(min_keycode: u8, per_keycode: usize, keysyms: &[Keysym]) -> Self {
        let mut tracker = Self::default();
        if per_keycode == 0 {
            return tracker;
        }
        for (idx, chunk) in keysyms.chunks_exact(per_keycode).enumerate() {
            let keycode = u32::from(min_keycode) + idx as u32;
            for &sym in chunk {
                match sym {
                    XK_CONTROL_L | XK_CONTROL_R => {
                        tracker.ctrl_codes.insert(keycode);
                    }
                    XK_ALT_L | XK_ALT_R => {
                        tracker.alt_codes.insert(keycode);
                    }
                    XK_SHIFT_L | XK_SHIFT_R => {
                        tracker.shift_codes.insert(keycode);
                    }
                    XK_P_LOWER | XK_P_UPPER => {
                        tracker.p_codes.insert(keycode);
                    }
                    _ => {}
                }
            }
        }
        tracker
    }

    /// Returns `true` when `Ctrl + Alt + Shift + P` is triggered.
    fn on_key(&mut self, keycode: u32, pressed: bool, effective_mods: u32) -> bool {
        if self.ctrl_codes.contains(&keycode) {
            if pressed {
                self.held_ctrl.insert(keycode);
            } else {
                self.held_ctrl.remove(&keycode);
            }
            return false;
        }
        if self.alt_codes.contains(&keycode) {
            if pressed {
                self.held_alt.insert(keycode);
            } else {
                self.held_alt.remove(&keycode);
            }
            return false;
        }
        if self.shift_codes.contains(&keycode) {
            if pressed {
                self.held_shift.insert(keycode);
            } else {
                self.held_shift.remove(&keycode);
            }
            return false;
        }
        if !pressed || !self.p_codes.contains(&keycode) {
            return false;
        }
        let ctrl = !self.held_ctrl.is_empty() || (effective_mods & X11_CONTROL_MASK) != 0;
        let alt = !self.held_alt.is_empty() || (effective_mods & X11_MOD1_MASK) != 0;
        let shift = !self.held_shift.is_empty() || (effective_mods & X11_SHIFT_MASK) != 0;
        ctrl && alt && shift
    }
}

fn is_xtest_device(name: &[u8]) -> bool {
    let text = String::from_utf8_lossy(name);
    text.to_ascii_uppercase().contains("XTEST")
}

fn grab_physical_slaves(conn: &RustConnection, root: Window, grabbed: &mut HashSet<u16>) {
    let Ok(reply) = conn
        .xinput_xi_query_device(0u16)
        .and_then(|c| Ok(c.reply()))
    else {
        return;
    };
    let Ok(reply) = reply else {
        return;
    };
    let mut still_present = HashSet::new();
    let grab_mask: u32 = u32::from(XIEventMask::KEY_PRESS)
        | u32::from(XIEventMask::KEY_RELEASE)
        | u32::from(XIEventMask::BUTTON_PRESS)
        | u32::from(XIEventMask::BUTTON_RELEASE)
        | u32::from(XIEventMask::MOTION);
    for info in &reply.infos {
        let is_physical_slave = info.enabled
            && matches!(
                info.type_,
                DeviceType::SLAVE_POINTER | DeviceType::SLAVE_KEYBOARD
            )
            && !is_xtest_device(&info.name);
        if !is_physical_slave {
            continue;
        }
        still_present.insert(info.deviceid);
        if grabbed.contains(&info.deviceid) {
            continue;
        }
        let mask = [grab_mask];
        match conn
            .xinput_xi_grab_device(
                root,
                CURRENT_TIME,
                NONE,
                info.deviceid,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                GrabOwner::NO_OWNER,
                &mask,
            )
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(r) if r.status == GrabStatus::SUCCESS => {
                grabbed.insert(info.deviceid);
            }
            Some(r) => {
                tracing::debug!(
                    device = info.deviceid,
                    name = %String::from_utf8_lossy(&info.name),
                    status = ?r.status,
                    "XInput2 slave grab skipped"
                );
            }
            None => {}
        }
    }
    grabbed.retain(|id| still_present.contains(id));
}

fn ungrab_all_slaves(conn: &RustConnection, grabbed: &mut HashSet<u16>) {
    for deviceid in grabbed.drain() {
        let _ = conn.xinput_xi_ungrab_device(CURRENT_TIME, deviceid);
    }
}

fn make_wake_pipe() -> Result<(OwnedFd, OwnedFd)> {
    use std::os::fd::FromRawFd as _;
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error()).context("创建唤醒管道失败");
    }
    // SAFETY: `pipe2` returned two valid open file descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn wake_pipe_notify(fd: BorrowedFd<'_>) {
    let byte = [1u8];
    let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
}

fn wake_pipe_drain(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 32];
    while unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

enum WorkerCommand {
    SetCursorHidden(bool),
    Stop,
}

pub(crate) struct PrivacyNativeSession {
    tx: mpsc::Sender<WorkerCommand>,
    wake_tx: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl PrivacyNativeSession {
    pub(crate) fn start_overlay(
        _bitmaps: ScreensaverBitmaps,
        hide_cursor: bool,
        on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        ensure!(!is_wayland_session(), "Wayland 会话暂不支持 X11 伽马防窥屏");
        let (wake_rx, wake_tx) = make_wake_pipe()?;
        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let thread = std::thread::Builder::new()
            .name("linux-privacy-screen".into())
            .spawn(move || {
                run_worker(hide_cursor, on_emergency_exit, rx, wake_rx, ready_tx);
            })
            .context("创建 Linux 隐私屏线程失败")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                wake_tx,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("Linux 隐私屏线程初始化中断"))
            }
        }
    }

    pub(crate) fn start_hotkey_only(
        _on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        bail!("Linux 被控端不支持关闭显示屏模式")
    }

    pub(crate) fn update_bitmaps(&self, _bitmaps: ScreensaverBitmaps) {
        // X11 CRTC gamma blackout is pure black; cloud screensaver images are
        // not rendered onto physical outputs in this mode.
    }

    pub(crate) fn set_cursor_hidden(&self, hide: bool) {
        let _ = self.tx.send(WorkerCommand::SetCursorHidden(hide));
        wake_pipe_notify(unsafe { BorrowedFd::borrow_raw(self.wake_tx.as_raw_fd()) });
    }
}

impl Drop for PrivacyNativeSession {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCommand::Stop);
        wake_pipe_notify(unsafe { BorrowedFd::borrow_raw(self.wake_tx.as_raw_fd()) });
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker(
    initial_hide_cursor: bool,
    on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    rx: mpsc::Receiver<WorkerCommand>,
    wake_rx: OwnedFd,
    ready_tx: mpsc::Sender<Result<()>>,
) {
    let init = (|| -> Result<(
        RustConnection,
        Window,
        RecoverySnapshot,
        Watchdog,
        HashSet<u16>,
        HotkeyTracker,
    )> {
        let (conn, screen_num) = RustConnection::connect(None).context("连接 X11 服务器失败")?;
        let root = conn.setup().roots[screen_num].root;
        let xi_ver = conn
            .xinput_xi_query_version(2, 0)
            .context("查询 XInput2 版本失败")?
            .reply()
            .context("读取 XInput2 版本失败")?;
        ensure!(xi_ver.major_version >= 2, "X 服务器不支持 XInput2");

        let saved_crtcs = snapshot_crtcs(&conn, root)?;
        ensure!(!saved_crtcs.is_empty(), "未找到支持伽马调节的 X11 显示通道");
        let snapshot = RecoverySnapshot { crtcs: saved_crtcs };

        // Arm the crash-recovery watchdog BEFORE touching any CRTC gamma ramp.
        let watchdog = Watchdog::arm(&snapshot)?;

        if let Err(error) = (|| -> Result<()> {
            for entry in &snapshot.crtcs {
                zero_crtc(&conn, entry.crtc, entry.red.len())?;
            }
            conn.sync().context("同步 X11 全零伽马失败")?;
            Ok(())
        })() {
            restore_crtcs(&conn, &snapshot);
            watchdog.disarm();
            return Err(error);
        }

        let _ = conn.randr_select_input(
            root,
            randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE,
        );
        let hierarchy_mask = EventMask {
            deviceid: 0, // XIAllDevices
            mask: vec![XIEventMask::HIERARCHY],
        };
        let _ = conn.xinput_xi_select_events(root, &[hierarchy_mask]);

        let mut grabbed = HashSet::new();
        grab_physical_slaves(&conn, root, &mut grabbed);

        if initial_hide_cursor {
            let _ = conn.xfixes_hide_cursor(root);
        }
        let _ = conn.flush();

        let hotkey = HotkeyTracker::from_x11(&conn);
        Ok((conn, root, snapshot, watchdog, grabbed, hotkey))
    })();

    let (conn, root, mut snapshot, mut watchdog, mut grabbed, mut hotkey) = match init {
        Ok(state) => {
            let _ = ready_tx.send(Ok(()));
            state
        }
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    tracing::info!(
        crtcs = snapshot.crtcs.len(),
        grabbed_devices = grabbed.len(),
        hide_cursor = initial_hide_cursor,
        "Linux X11 privacy screen engaged (CRTC zero-gamma + XInput2 slave grab)"
    );

    let mut cursor_hidden = initial_hide_cursor;
    let emergency_fired = AtomicBool::new(false);
    let mut next_guard = Instant::now() + GAMMA_GUARD_INTERVAL;
    let mut saved_map: HashMap<u32, usize> = snapshot
        .crtcs
        .iter()
        .map(|c| (c.crtc, c.red.len()))
        .collect();

    'event_loop: loop {
        // 1. Drain control commands from the owner handle.
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                WorkerCommand::SetCursorHidden(hide) => {
                    if hide != cursor_hidden {
                        if hide {
                            let _ = conn.xfixes_hide_cursor(root);
                        } else {
                            let _ = conn.xfixes_show_cursor(root);
                        }
                        let _ = conn.flush();
                        cursor_hidden = hide;
                    }
                }
                WorkerCommand::Stop => break 'event_loop,
            }
        }

        // 2. Drain already-queued X11 events.
        let mut need_gamma_check = false;
        let mut need_slave_rescan = false;
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => match event {
                    Event::XinputKeyPress(ev) => {
                        if hotkey.on_key(ev.detail, true, ev.mods.effective)
                            && !emergency_fired.swap(true, Ordering::AcqRel)
                        {
                            tracing::info!(
                                "Ctrl+Alt+Shift+P pressed on local keyboard; triggering privacy emergency exit"
                            );
                            on_emergency_exit();
                        }
                    }
                    Event::XinputKeyRelease(ev) => {
                        let _ = hotkey.on_key(ev.detail, false, ev.mods.effective);
                    }
                    Event::XinputHierarchy(_) => {
                        need_slave_rescan = true;
                    }
                    Event::MappingNotify(_) => {
                        hotkey = HotkeyTracker::from_x11(&conn);
                    }
                    Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => {
                        need_gamma_check = true;
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "X11 privacy screen event loop disconnected");
                    break 'event_loop;
                }
            }
        }

        if need_slave_rescan {
            grab_physical_slaves(&conn, root, &mut grabbed);
            let _ = conn.flush();
        }

        let now = Instant::now();
        if need_gamma_check || now >= next_guard {
            enforce_zero_gamma(&conn, root, &mut snapshot, &mut saved_map, &mut watchdog);
            next_guard = Instant::now() + GAMMA_GUARD_INTERVAL;
        }

        // 3. Sleep efficiently on both the X11 socket and the wakeup pipe.
        let timeout_ms = next_guard
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, 200) as i32;
        let mut pfds = [
            libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 && (pfds[1].revents & libc::POLLIN) != 0 {
            wake_pipe_drain(unsafe { BorrowedFd::borrow_raw(wake_rx.as_raw_fd()) });
        }
    }

    // Teardown: ALWAYS restore CRTC gamma, ungrab physical slaves, restore
    // cursor, sync X11, and ONLY THEN disarm the crash-recovery watchdog.
    restore_crtcs(&conn, &snapshot);
    ungrab_all_slaves(&conn, &mut grabbed);
    if cursor_hidden {
        let _ = conn.xfixes_show_cursor(root);
    }
    let _ = conn.sync();
    watchdog.disarm();
    tracing::info!("Linux X11 privacy screen exited cleanly and restored CRTC gamma");
}

fn enforce_zero_gamma(
    conn: &RustConnection,
    root: Window,
    snapshot: &mut RecoverySnapshot,
    saved_map: &mut HashMap<u32, usize>,
    watchdog: &mut Watchdog,
) {
    let Ok(res) = conn
        .randr_get_screen_resources_current(root)
        .and_then(|c| Ok(c.reply()))
    else {
        return;
    };
    let Ok(res) = res else {
        return;
    };
    let mut snapshot_changed = false;
    let mut rezeroed = 0usize;
    for crtc in res.crtcs {
        let size = conn
            .randr_get_crtc_gamma_size(crtc)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(0, |r| r.size);
        if size == 0 {
            continue;
        }
        let Ok(gamma) = conn
            .randr_get_crtc_gamma(crtc)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if !saved_map.contains_key(&crtc) {
            // Newly hot-plugged CRTC: save its real ramp before zeroing.
            let len = gamma.red.len();
            if len > 0 {
                snapshot.crtcs.push(SavedCrtcGamma {
                    crtc,
                    red: gamma.red.clone(),
                    green: gamma.green.clone(),
                    blue: gamma.blue.clone(),
                });
                saved_map.insert(crtc, len);
                snapshot_changed = true;
            }
        }
        if !is_all_zero(&gamma.red) || !is_all_zero(&gamma.green) || !is_all_zero(&gamma.blue) {
            if zero_crtc(conn, crtc, gamma.red.len()).is_ok() {
                rezeroed += 1;
            }
        }
    }
    if snapshot_changed {
        watchdog.update(snapshot);
    }
    if rezeroed > 0 {
        let _ = conn.flush();
        tracing::debug!(rezeroed, "re-applied zero CRTC gamma after external reset");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_tracker_detects_ctrl_alt_shift_p_only_when_all_held() {
        // Keycodes: 37=Ctrl_L, 50=Shift_L, 64=Alt_L, 33=p
        let mut syms = vec![0u32; 65];
        syms[37] = XK_CONTROL_L;
        syms[50] = XK_SHIFT_L;
        syms[64] = XK_ALT_L;
        syms[33] = XK_P_LOWER;
        let mut tracker = HotkeyTracker::from_mapping(0, 1, &syms);

        assert!(!tracker.on_key(33, true, 0));
        assert!(!tracker.on_key(37, true, 0));
        assert!(!tracker.on_key(64, true, 0));
        assert!(!tracker.on_key(33, true, 0)); // missing Shift
        assert!(!tracker.on_key(50, true, 0));
        assert!(tracker.on_key(33, true, 0)); // Ctrl+Alt+Shift+P!
        assert!(!tracker.on_key(33, false, 0)); // key release never triggers
        assert!(!tracker.on_key(50, false, 0)); // Shift released
        assert!(!tracker.on_key(33, true, 0)); // no longer complete

        // Fallback to X11 effective modifier mask if modifiers were held before grab.
        assert!(tracker.on_key(33, true, X11_CONTROL_MASK | X11_MOD1_MASK | X11_SHIFT_MASK));
    }

    #[test]
    fn xtest_device_filter_matches_case_insensitively() {
        assert!(is_xtest_device(b"Virtual core XTEST pointer"));
        assert!(is_xtest_device(b"Virtual core XTEST keyboard"));
        assert!(!is_xtest_device(
            b"SINOWEALTH 2.4G Wireless Receiver Keyboard"
        ));
        assert!(!is_xtest_device(b"Compx Wireless mouse 8k dongle-L Mouse"));
    }

    #[test]
    fn recovery_snapshot_roundtrips_json() {
        let snap = RecoverySnapshot {
            crtcs: vec![SavedCrtcGamma {
                crtc: 0x218,
                red: vec![0, 32768, 65535],
                green: vec![0, 32768, 65535],
                blue: vec![0, 32768, 65535],
            }],
        };
        let encoded = serde_json::to_string(&snap).unwrap();
        let decoded: RecoverySnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, snap);
    }
}
