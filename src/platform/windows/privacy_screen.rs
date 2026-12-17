//! Native Windows privacy screen overlay, cursor guard, IME z-order guard, and emergency hotkey.
//!
//! All Win32 window handles, `SetWinEventHook` hooks, and `RegisterHotKey` registrations
//! are owned by a single dedicated Per-Monitor DPI-Aware v2 thread using a persistent
//! hidden listener window for safe `PostMessageW` delivery, `WM_HOTKEY`, and `WM_DISPLAYCHANGE`.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    thread::JoinHandle,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Dwm::{DWMWA_EXCLUDED_FROM_PEEK, DwmSetWindowAttribute},
            Gdi::*,
        },
        Security::{GetTokenInformation, TOKEN_QUERY, TokenUIAccess},
        System::{
            LibraryLoader::{GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
                RegisterHotKey, UnregisterHotKey, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
                VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, w},
};

const WM_PRIVACY_CMD: u32 = WM_APP + 0x41;
const WM_PRIVACY_SYNC_MONITORS: u32 = WM_APP + 0x42;
const WM_PRIVACY_RAISE_ALL: u32 = WM_APP + 0x43;
const WM_PRIVACY_SESSION_RETURN: u32 = WM_APP + 0x44;
const WM_PRIVACY_EMERGENCY_EXIT: u32 = WM_APP + 0x45;
const TIMER_SYNC_RETRY_ID: usize = 0x5054;
const TIMER_RAISE_DEBOUNCE_ID: usize = 0x5055;
const HOTKEY_EMERGENCY_EXIT_ID: i32 = 0x5053; // 'PS'
const MAX_DECODED_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
const WTS_CONSOLE_CONNECT: usize = 0x1;
const WTS_SESSION_UNLOCK: usize = 0x8;

const MOD_BIT_CTRL: u8 = 1 << 0;
const MOD_BIT_ALT: u8 = 1 << 1;
const MOD_BIT_SHIFT: u8 = 1 << 2;
const MOD_BIT_ALL: u8 = MOD_BIT_CTRL | MOD_BIT_ALT | MOD_BIT_SHIFT;
const LLMHF_INJECTED_FLAG: u32 = 0x0000_0001;
const MI_WP_SIGNATURE_MASK: usize = 0xFFFF_FF00;
const MI_WP_SIGNATURE: usize = 0xFF51_5700;

static LOCAL_INPUT_BLOCKED: AtomicBool = AtomicBool::new(false);
static PHYSICAL_MODIFIERS: AtomicU8 = AtomicU8::new(0);
static EMERGENCY_POSTED: AtomicBool = AtomicBool::new(false);

/// Returns true while privacy screen low-level hooks are actively blocking local
/// physical keyboard/mouse input. `input::Engine` routes remote input via marked
/// `SendInput` (`INPUT_MARKER`) while this is true so remote control is never blocked.
pub(crate) fn local_input_blocked() -> bool {
    LOCAL_INPUT_BLOCKED.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyDecision {
    Allow,
    Swallow,
    TriggerEmergencyExit,
}

fn modifier_bit_for_vk(vk: u32) -> u8 {
    match vk as u16 {
        v if v == VK_CONTROL.0 || v == VK_LCONTROL.0 || v == VK_RCONTROL.0 => MOD_BIT_CTRL,
        v if v == VK_MENU.0 || v == VK_LMENU.0 || v == VK_RMENU.0 => MOD_BIT_ALT,
        v if v == VK_SHIFT.0 || v == VK_LSHIFT.0 || v == VK_RSHIFT.0 => MOD_BIT_SHIFT,
        _ => 0,
    }
}

fn classify_keyboard_event(
    vk: u32,
    is_keyup: bool,
    is_injected: bool,
    extra_info: usize,
    modifiers: &AtomicU8,
) -> KeyDecision {
    if is_injected && extra_info == crate::platform::windows::input::system::INPUT_MARKER {
        return KeyDecision::Allow;
    }
    let bit = modifier_bit_for_vk(vk);
    if bit != 0 {
        if is_keyup {
            modifiers.fetch_and(!bit, Ordering::AcqRel);
        } else {
            modifiers.fetch_or(bit, Ordering::AcqRel);
        }
        return KeyDecision::Swallow;
    }
    if !is_keyup
        && vk == u32::from(b'P')
        && (modifiers.load(Ordering::Acquire) & MOD_BIT_ALL) == MOD_BIT_ALL
    {
        return KeyDecision::TriggerEmergencyExit;
    }
    KeyDecision::Swallow
}

fn should_allow_mouse_event(flags: u32, extra_info: usize) -> bool {
    if (flags & LLMHF_INJECTED_FLAG) == 0 {
        return false;
    }
    extra_info == crate::platform::windows::input::system::INPUT_MARKER
        || (extra_info & MI_WP_SIGNATURE_MASK) == MI_WP_SIGNATURE
}

fn sync_initial_physical_modifiers() {
    let mut bits = 0u8;
    unsafe {
        if (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 {
            bits |= MOD_BIT_CTRL;
        }
        if (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0 {
            bits |= MOD_BIT_ALT;
        }
        if (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 {
            bits |= MOD_BIT_SHIFT;
        }
    }
    PHYSICAL_MODIFIERS.store(bits, Ordering::Release);
}

unsafe extern "system" fn keyboard_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let is_keyup =
            matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP) || (kb.flags.0 & LLKHF_UP.0) != 0;
        let is_injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        match classify_keyboard_event(
            kb.vkCode,
            is_keyup,
            is_injected,
            kb.dwExtraInfo,
            &PHYSICAL_MODIFIERS,
        ) {
            KeyDecision::Allow => {}
            KeyDecision::Swallow => return LRESULT(1),
            KeyDecision::TriggerEmergencyExit => {
                if EMERGENCY_POSTED
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let raw = LISTENER_HWND.get();
                    if raw != 0 {
                        let hwnd = HWND(raw as *mut std::ffi::c_void);
                        let _ = unsafe {
                            PostMessageW(
                                Some(hwnd),
                                WM_PRIVACY_EMERGENCY_EXIT,
                                WPARAM(0),
                                LPARAM(0),
                            )
                        };
                    }
                }
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if !should_allow_mouse_event(ms.flags, ms.dwExtraInfo) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Human-readable label for the built-in local emergency exit shortcut.
pub(crate) const EMERGENCY_HOTKEY_LABEL: &str = "Ctrl+Alt+Shift+P";

/// Decoded top-down 32bpp BGRA image ready for GDI `StretchDIBits`.
#[derive(Clone)]
pub(crate) struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Optional landscape and portrait screensaver images painted onto privacy overlays.
#[derive(Clone, Default)]
pub(crate) struct ScreensaverBitmaps {
    pub primary: Option<Arc<DecodedImage>>,
    pub vertical: Option<Arc<DecodedImage>>,
}

/// Decodes PNG/JPEG/BMP/TIFF bytes into top-down 32bpp BGRA for fast Win32 GDI blitting.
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

/// Returns true on Windows 10 2004 (build 19041) or newer where `WDA_EXCLUDEFROMCAPTURE` is supported.
pub(crate) fn check_os_support() -> bool {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct RtlOsVersionInfoW {
        dwOSVersionInfoSize: u32,
        dwMajorVersion: u32,
        dwMinorVersion: u32,
        dwBuildNumber: u32,
        dwPlatformId: u32,
        szCSDVersion: [u16; 128],
    }
    let lib = unsafe {
        libloading::os::windows::Library::load_with_flags(
            "ntdll.dll",
            LOAD_LIBRARY_SEARCH_SYSTEM32.0,
        )
    };
    if let Ok(lib) = lib {
        let func: Result<
            libloading::os::windows::Symbol<
                unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32,
            >,
            _,
        > = unsafe { lib.get(b"RtlGetVersion\0") };
        if let Ok(rtl_get_version) = func {
            let mut info = RtlOsVersionInfoW {
                dwOSVersionInfoSize: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
                dwMajorVersion: 0,
                dwMinorVersion: 0,
                dwBuildNumber: 0,
                dwPlatformId: 0,
                szCSDVersion: [0; 128],
            };
            if unsafe { rtl_get_version(&mut info) } == 0 {
                return info.dwMajorVersion > 10
                    || (info.dwMajorVersion == 10 && info.dwBuildNumber >= 19041);
            }
        }
    }
    false
}

/// Strict check for `TokenUIAccess` (required for privacy overlay to cover taskbar/Start/IME).
pub(crate) fn has_ui_access() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut value = 0u32;
        let mut length = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut value as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut length,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && value != 0
    }
}

/// Returns true when the current interactive session is a Remote Desktop (RDP) session.
pub(crate) fn advertised_level() -> i32 {
    2
}

pub(crate) fn is_rdp_session() -> bool {
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

/// Generation-tagged registry of active privacy overlay HWNDs by monitor device name (`\\.\DISPLAY1`),
/// used by `platform::windows::annotation` to keep annotation layers immediately below the overlay.
struct OverlayRegistry {
    owner_generation: u64,
    entries: Vec<(String, isize)>,
}

static NEXT_OVERLAY_GENERATION: AtomicU64 = AtomicU64::new(1);
static ACTIVE_OVERLAY_WINDOWS: OnceLock<Mutex<OverlayRegistry>> = OnceLock::new();

fn active_overlay_registry() -> &'static Mutex<OverlayRegistry> {
    ACTIVE_OVERLAY_WINDOWS.get_or_init(|| {
        Mutex::new(OverlayRegistry {
            owner_generation: 0,
            entries: Vec::new(),
        })
    })
}

pub(crate) fn privacy_window_for_monitor(device_name: &str) -> Option<HWND> {
    let guard = active_overlay_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .entries
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(device_name))
        .map(|(_, raw)| HWND(*raw as *mut std::ffi::c_void))
        .filter(|hwnd| !hwnd.0.is_null() && unsafe { IsWindow(Some(*hwnd)).as_bool() })
}

fn update_overlay_registry(generation: u64, entries: Vec<(String, isize)>) {
    let mut guard = active_overlay_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if generation >= guard.owner_generation {
        guard.owner_generation = generation;
        guard.entries = entries;
    }
}

fn clear_overlay_registry(generation: u64) {
    let mut guard = active_overlay_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.owner_generation == generation {
        guard.entries.clear();
    }
}

/// Best-effort startup recovery: ensures a previous abnormal termination of `host-resident`
/// cannot leave the Windows system cursor hidden via `MagShowSystemCursor(FALSE)`.
pub(crate) fn restore_system_cursor_on_startup() {
    if let Ok(guard) = CursorGuard::new() {
        let _ = unsafe { (guard.show_cursor)(BOOL(1)) };
    }
}

/// Magnification API cursor guard (`Magnification.dll`).
/// Always restores system cursor visibility and uninitializes on drop.
struct CursorGuard {
    _lib: libloading::os::windows::Library,
    uninitialize: unsafe extern "system" fn() -> BOOL,
    show_cursor: unsafe extern "system" fn(BOOL) -> BOOL,
    initialized: bool,
    hidden: bool,
}

impl CursorGuard {
    fn new() -> Result<Self> {
        unsafe {
            let lib = libloading::os::windows::Library::load_with_flags(
                "Magnification.dll",
                LOAD_LIBRARY_SEARCH_SYSTEM32.0,
            )
            .context("无法从 System32 加载 Magnification.dll")?;
            let mag_init: unsafe extern "system" fn() -> BOOL = *lib
                .get::<unsafe extern "system" fn() -> BOOL>(b"MagInitialize\0")
                .context("缺少 MagInitialize")?;
            let mag_uninit: unsafe extern "system" fn() -> BOOL = *lib
                .get::<unsafe extern "system" fn() -> BOOL>(b"MagUninitialize\0")
                .context("缺少 MagUninitialize")?;
            let mag_show: unsafe extern "system" fn(BOOL) -> BOOL = *lib
                .get::<unsafe extern "system" fn(BOOL) -> BOOL>(b"MagShowSystemCursor\0")
                .context("缺少 MagShowSystemCursor")?;
            ensure!(mag_init().as_bool(), "MagInitialize 失败");
            Ok(Self {
                _lib: lib,
                uninitialize: mag_uninit,
                show_cursor: mag_show,
                initialized: true,
                hidden: false,
            })
        }
    }

    fn set_hidden(&mut self, hide: bool) {
        if !self.initialized || self.hidden == hide {
            return;
        }
        let ok = unsafe { (self.show_cursor)(BOOL((!hide) as i32)).as_bool() };
        if ok {
            self.hidden = hide;
            tracing::debug!(cursor_hidden = hide, "privacy cursor guard updated");
        } else {
            tracing::warn!(hide, "MagShowSystemCursor failed");
        }
    }

    fn reapply(&mut self) {
        if self.initialized && self.hidden {
            let ok = unsafe { (self.show_cursor)(BOOL(0)).as_bool() };
            if !ok {
                tracing::debug!("MagShowSystemCursor reapply deferred");
            }
        }
    }
}

impl Drop for CursorGuard {
    fn drop(&mut self) {
        if self.initialized {
            if self.hidden {
                let _ = unsafe { (self.show_cursor)(BOOL(1)) };
                self.hidden = false;
            }
            let _ = unsafe { (self.uninitialize)() };
            self.initialized = false;
        }
    }
}

#[derive(Clone)]
struct MonitorRect {
    device_name: String,
    rect: RECT,
}

fn enumerate_monitors() -> Vec<MonitorRect> {
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<MonitorRect>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device_name = String::from_utf16_lossy(&info.szDevice[..len]);
            list.push(MonitorRect {
                device_name,
                rect: info.monitorInfo.rcMonitor,
            });
        }
        BOOL(1)
    }
    let mut monitors = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM((&mut monitors as *mut Vec<MonitorRect>) as isize),
        )
    };
    monitors
}

enum ThreadCommand {
    SetBitmaps(ScreensaverBitmaps),
    SetCursorHidden(bool),
    Stop,
}

/// Active native overlay session (for `PS_NORMAL_PRIVACY`) or hotkey-only session (for `PS_ENHANCED_PRIVACY`).
pub(crate) struct PrivacyNativeSession {
    listener_hwnd: isize,
    alive: Arc<AtomicBool>,
    tx: mpsc::Sender<ThreadCommand>,
    join: Option<JoinHandle<()>>,
}

impl PrivacyNativeSession {
    /// Starts the normal privacy overlay across all active monitors plus cursor/IME guards and emergency hotkey.
    pub(crate) fn start_overlay(
        bitmaps: ScreensaverBitmaps,
        hide_cursor: bool,
        on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        Self::spawn(true, bitmaps, hide_cursor, on_emergency_exit)
    }

    /// Starts only the emergency hotkey listener (for Enhanced Privacy where physical monitors are off).
    pub(crate) fn start_hotkey_only(
        on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        Self::spawn(
            false,
            ScreensaverBitmaps::default(),
            false,
            on_emergency_exit,
        )
    }

    fn spawn(
        with_overlay: bool,
        bitmaps: ScreensaverBitmaps,
        hide_cursor: bool,
        on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<ThreadCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize>>(1);
        let alive = Arc::new(AtomicBool::new(true));
        let thread_alive = Arc::clone(&alive);
        let join = std::thread::Builder::new()
            .name("host-privacy-screen".into())
            .spawn(move || {
                run_privacy_thread(
                    with_overlay,
                    bitmaps,
                    hide_cursor,
                    on_emergency_exit,
                    rx,
                    ready_tx,
                    thread_alive,
                );
            })
            .context("无法启动隐私屏线程")?;
        match ready_rx.recv() {
            Ok(Ok(listener_hwnd)) => Ok(Self {
                listener_hwnd,
                alive,
                tx,
                join: Some(join),
            }),
            Ok(Err(error)) => {
                let _ = join.join();
                Err(error)
            }
            Err(_) => {
                let _ = join.join();
                bail!("隐私屏线程启动异常退出");
            }
        }
    }

    fn post_cmd(&self, cmd: ThreadCommand) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let _ = self.tx.send(cmd);
        let hwnd = HWND(self.listener_hwnd as *mut std::ffi::c_void);
        if !hwnd.0.is_null() {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_PRIVACY_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub(crate) fn update_bitmaps(&self, bitmaps: ScreensaverBitmaps) {
        self.post_cmd(ThreadCommand::SetBitmaps(bitmaps));
    }

    pub(crate) fn set_cursor_hidden(&self, hide: bool) {
        self.post_cmd(ThreadCommand::SetCursorHidden(hide));
    }
}

impl Drop for PrivacyNativeSession {
    fn drop(&mut self) {
        self.post_cmd(ThreadCommand::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

thread_local! {
    /// Only holds bitmaps and listener HWND for `WM_PAINT` / `WinEvent` coalescing.
    /// NEVER borrowed mutably across Win32 calls that dispatch messages!
    static PAINT_BITMAPS: std::cell::RefCell<ScreensaverBitmaps> =
        std::cell::RefCell::new(ScreensaverBitmaps::default());
    static LISTENER_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static RAISE_POSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SYNC_POSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RETURN_POSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn post_coalesced(flag: &'static std::thread::LocalKey<std::cell::Cell<bool>>, msg: u32) {
    if !flag.replace(true) {
        let listener = LISTENER_HWND.get();
        if listener != 0 {
            let posted = unsafe {
                PostMessageW(
                    Some(HWND(listener as *mut std::ffi::c_void)),
                    msg,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
            if posted.is_err() {
                flag.set(false);
            }
        } else {
            flag.set(false);
        }
    }
}

struct OverlayManager {
    generation: u64,
    windows: HashMap<String, (HWND, RECT)>,
    last_raise_tick: u64,
    raise_pending: bool,
}

impl OverlayManager {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            windows: HashMap::new(),
            last_raise_tick: 0,
            raise_pending: false,
        }
    }

    fn sync_monitors(&mut self, force_refresh: bool) -> Result<()> {
        let monitors = enumerate_monitors();
        ensure!(!monitors.is_empty(), "未检测到可用显示器");
        let mut keep = HashMap::new();
        let mut newly_created: Vec<(HWND, RECT)> = Vec::new();
        let mut first_error: Option<anyhow::Error> = None;
        for mon in &monitors {
            let key = mon.device_name.to_ascii_uppercase();
            let width = (mon.rect.right - mon.rect.left).max(1);
            let height = (mon.rect.bottom - mon.rect.top).max(1);
            if let Some((hwnd, old_rect)) = self.windows.remove(&key)
                && unsafe { IsWindow(Some(hwnd)).as_bool() }
            {
                if old_rect != mon.rect || force_refresh {
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            mon.rect.left,
                            mon.rect.top,
                            width,
                            height,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                        let _ = InvalidateRect(Some(hwnd), None, true);
                    }
                }
                keep.insert(key, (hwnd, mon.rect));
            } else {
                match create_privacy_window_hidden(mon) {
                    Ok(hwnd) => {
                        newly_created.push((hwnd, mon.rect));
                        keep.insert(key, (hwnd, mon.rect));
                    }
                    Err(error) => {
                        // Never destroy already-working overlays on other monitors when one
                        // new/transient monitor fails; keep working overlays active and let the
                        // retry timer cover the failed monitor.
                        tracing::warn!(monitor = %mon.device_name, %error, "failed to create privacy overlay for monitor");
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
        }
        // Publish registry BEFORE showing new windows and BEFORE destroying old windows
        // so annotation::Layer::raise() always sees valid privacy HWNDs and never raises above them.
        let old_windows: Vec<HWND> = self.windows.drain().map(|(_, (h, _))| h).collect();
        self.windows = keep;
        let registry = self
            .windows
            .iter()
            .map(|(name, (hwnd, _))| (name.clone(), hwnd.0 as isize))
            .collect();
        update_overlay_registry(self.generation, registry);
        for (hwnd, rect) in newly_created {
            show_privacy_window(hwnd, rect);
        }
        for hwnd in old_windows {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    fn invalidate_all(&self) {
        let hwnds: Vec<HWND> = self.windows.values().map(|(h, _)| *h).collect();
        for hwnd in hwnds {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
        }
    }

    fn request_raise_topmost(&mut self, listener_hwnd: HWND) {
        let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        if now.saturating_sub(self.last_raise_tick) < 50 {
            if !self.raise_pending {
                self.raise_pending = true;
                unsafe {
                    let _ = SetTimer(Some(listener_hwnd), TIMER_RAISE_DEBOUNCE_ID, 50, None);
                }
            }
            return;
        }
        self.raise_now(listener_hwnd, now);
    }

    fn flush_debounced_raise(&mut self, listener_hwnd: HWND) {
        let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        self.raise_now(listener_hwnd, now);
    }

    fn raise_now(&mut self, listener_hwnd: HWND, now: u64) {
        if self.raise_pending {
            self.raise_pending = false;
            unsafe {
                let _ = KillTimer(Some(listener_hwnd), TIMER_RAISE_DEBOUNCE_ID);
            }
        }
        self.last_raise_tick = now;
        let hwnds: Vec<HWND> = self.windows.values().map(|(h, _)| *h).collect();
        for hwnd in hwnds {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn destroy_all(&mut self) {
        // Clear registry FIRST so annotation::Layer::raise() never targets a destroyed HWND.
        clear_overlay_registry(self.generation);
        let hwnds: Vec<HWND> = self.windows.drain().map(|(_, (h, _))| h).collect();
        for hwnd in hwnds {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn ensure_window_classes() -> Result<()> {
    static CLASSES: OnceLock<bool> = OnceLock::new();
    ensure!(
        *CLASSES.get_or_init(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default().into();
            let overlay = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(privacy_wnd_proc),
                hInstance: instance,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: w!("OpenUUYC.PrivacyScreen.Overlay"),
                ..Default::default()
            };
            let listener = WNDCLASSW {
                lpfnWndProc: Some(listener_wnd_proc),
                hInstance: instance,
                lpszClassName: w!("OpenUUYC.PrivacyScreen.Listener"),
                ..Default::default()
            };
            RegisterClassW(&overlay) != 0 && RegisterClassW(&listener) != 0
        }),
        "无法注册隐私屏窗口类"
    );
    Ok(())
}

fn create_listener_window() -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OpenUUYC.PrivacyScreen.Listener"),
            w!("OpenUUYC 隐私屏监听"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )
        .context("创建隐私屏监听窗口失败")
    }
}

fn create_privacy_window_hidden(mon: &MonitorRect) -> Result<HWND> {
    let width = (mon.rect.right - mon.rect.left).max(1);
    let height = (mon.rect.bottom - mon.rect.top).max(1);
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OpenUUYC.PrivacyScreen.Overlay"),
            w!("OpenUUYC 隐私屏"),
            WS_POPUP,
            mon.rect.left,
            mon.rect.top,
            width,
            height,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )
        .context("创建隐私屏窗口失败")?;

        // Configure DWM Peek exclusion, layered alpha, and WDA_EXCLUDEFROMCAPTURE BEFORE showing
        // the window so DXGI Desktop Duplication NEVER captures even a single black flash frame.
        let exclude_peek: u32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_EXCLUDED_FROM_PEEK,
            (&raw const exclude_peek).cast(),
            std::mem::size_of::<u32>() as u32,
        );

        if let Err(error) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) {
            let _ = DestroyWindow(hwnd);
            bail!("SetLayeredWindowAttributes 失败: {error}");
        }

        if let Err(error) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            let _ = DestroyWindow(hwnd);
            bail!("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 失败: {error}");
        }

        Ok(hwnd)
    }
}

fn show_privacy_window(hwnd: HWND, rect: RECT) {
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

unsafe extern "system" fn listener_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND if (wparam.0 & 0xFFF0) == SC_CLOSE as usize => LRESULT(0),
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            post_coalesced(&SYNC_POSTED, WM_PRIVACY_SYNC_MONITORS);
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE if matches!(wparam.0, WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT) => {
            post_coalesced(&RETURN_POSTED, WM_PRIVACY_SESSION_RETURN);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn privacy_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND if (wparam.0 & 0xFFF0) == SC_CLOSE as usize => LRESULT(0),
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Defer monitor resync to top-level loop via hidden listener window (zero reentrancy).
            post_coalesced(&SYNC_POSTED, WM_PRIVACY_SYNC_MONITORS);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut client = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut client) };
            let black = HBRUSH(unsafe { GetStockObject(BLACK_BRUSH).0 });
            unsafe {
                FillRect(hdc, &client, black);
            }
            let chosen = PAINT_BITMAPS.with(|cell| {
                let bitmaps = cell.borrow();
                let dst_w = (client.right - client.left).max(0);
                let dst_h = (client.bottom - client.top).max(0);
                if dst_w <= 0 || dst_h <= 0 {
                    return None;
                }
                if dst_h > dst_w {
                    bitmaps.vertical.clone().or_else(|| bitmaps.primary.clone())
                } else {
                    bitmaps.primary.clone().or_else(|| bitmaps.vertical.clone())
                }
            });
            if let Some(img) = chosen {
                let dst_w = (client.right - client.left).max(0);
                let dst_h = (client.bottom - client.top).max(0);
                paint_cover_image(hdc, dst_w, dst_h, &img);
            }
            let _ = unsafe { EndPaint(hwnd, &ps) };
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Center-cover blits a top-down decoded BGRA image into `(dst_w, dst_h)` without distortion.
/// Slices directly to the top-down `crop_y` scanline with `biHeight = -crop_h` and `ySrc = 0`
/// because GDI `StretchDIBits` always treats `ySrc` as bottom-up even for top-down DIBs.
fn paint_cover_image(hdc: HDC, dst_w: i32, dst_h: i32, img: &DecodedImage) {
    let src_w = img.width as i32;
    let src_h = img.height as i32;
    if src_w <= 0 || src_h <= 0 || img.bgra.len() < (src_w as usize) * (src_h as usize) * 4 {
        return;
    }
    let dst_ratio = dst_w as f64 / dst_h as f64;
    let src_ratio = src_w as f64 / src_h as f64;
    let (crop_x, crop_y, crop_w, crop_h) = if src_ratio > dst_ratio {
        let w = ((src_h as f64) * dst_ratio)
            .round()
            .clamp(1.0, src_w as f64) as i32;
        ((src_w - w) / 2, 0, w, src_h)
    } else {
        let h = ((src_w as f64) / dst_ratio)
            .round()
            .clamp(1.0, src_h as f64) as i32;
        (0, (src_h - h) / 2, src_w, h)
    };
    let row_bytes = (src_w as usize) * 4;
    let byte_offset = (crop_y as usize).saturating_mul(row_bytes);
    if byte_offset.saturating_add((crop_h as usize).saturating_mul(row_bytes)) > img.bgra.len() {
        return;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: src_w,
            biHeight: -crop_h, // top-down cropped sub-DIB starting at crop_y
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let _ = SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, None);
        let _ = StretchDIBits(
            hdc,
            0,
            0,
            dst_w,
            dst_h,
            crop_x,
            0,
            crop_w,
            crop_h,
            Some(img.bgra.as_ptr().add(byte_offset).cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

unsafe extern "system" fn ime_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_DESKTOPSWITCH {
        post_coalesced(&RETURN_POSTED, WM_PRIVACY_SESSION_RETURN);
        return;
    }
    if event != EVENT_OBJECT_SHOW
        || id_object != OBJID_WINDOW.0
        || hwnd.0.is_null()
        || !unsafe { IsWindowVisible(hwnd).as_bool() }
    {
        return;
    }
    post_coalesced(&RAISE_POSTED, WM_PRIVACY_RAISE_ALL);
}

fn run_privacy_thread(
    with_overlay: bool,
    bitmaps: ScreensaverBitmaps,
    hide_cursor: bool,
    on_emergency_exit: Arc<dyn Fn() + Send + Sync + 'static>,
    rx: mpsc::Receiver<ThreadCommand>,
    ready_tx: mpsc::SyncSender<Result<isize>>,
    alive: Arc<AtomicBool>,
) {
    let prev_dpi =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    if let Err(error) = ensure_window_classes() {
        alive.store(false, Ordering::Release);
        let _ = ready_tx.send(Err(error));
        restore_dpi(prev_dpi);
        return;
    }
    let listener_hwnd = match create_listener_window() {
        Ok(hwnd) => hwnd,
        Err(error) => {
            alive.store(false, Ordering::Release);
            let _ = ready_tx.send(Err(error));
            restore_dpi(prev_dpi);
            return;
        }
    };
    LISTENER_HWND.set(listener_hwnd.0 as isize);
    PAINT_BITMAPS.with(|cell| {
        *cell.borrow_mut() = bitmaps;
    });

    let generation = NEXT_OVERLAY_GENERATION.fetch_add(1, Ordering::AcqRel);
    let mut manager = with_overlay.then(|| OverlayManager::new(generation));
    let mut cursor_guard = None;
    let mut win_event_hook = HWINEVENTHOOK::default();
    let mut desktop_switch_hook = HWINEVENTHOOK::default();
    let mut wts_registered = false;

    if let Some(mgr) = manager.as_mut() {
        if let Err(error) = mgr.sync_monitors(false) {
            mgr.destroy_all();
            alive.store(false, Ordering::Release);
            LISTENER_HWND.set(0);
            RAISE_POSTED.set(false);
            SYNC_POSTED.set(false);
            RETURN_POSTED.set(false);
            PAINT_BITMAPS.with(|cell| *cell.borrow_mut() = ScreensaverBitmaps::default());
            unsafe {
                let _ = DestroyWindow(listener_hwnd);
            }
            let _ = ready_tx.send(Err(error));
            restore_dpi(prev_dpi);
            return;
        }
        match CursorGuard::new() {
            Ok(mut guard) => {
                guard.set_hidden(hide_cursor);
                cursor_guard = Some(guard);
            }
            Err(error) => {
                tracing::warn!(%error, "privacy cursor guard unavailable; continuing without hiding cursor");
            }
        }
        win_event_hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_SHOW,
                None,
                Some(ime_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        desktop_switch_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                None,
                Some(ime_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        wts_registered = unsafe {
            WTSRegisterSessionNotification(listener_hwnd, NOTIFY_FOR_THIS_SESSION).is_ok()
        };
    }

    let hotkey_registered = unsafe {
        RegisterHotKey(
            Some(listener_hwnd),
            HOTKEY_EMERGENCY_EXIT_ID,
            HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0),
            u32::from(b'P'),
        )
        .is_ok()
    };
    if !hotkey_registered {
        tracing::warn!(
            hotkey = EMERGENCY_HOTKEY_LABEL,
            "failed to register local privacy screen emergency hotkey"
        );
    }

    sync_initial_physical_modifiers();
    EMERGENCY_POSTED.store(false, Ordering::Release);
    let module = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
    let keyboard_hook = unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_ll_proc), module, 0)
    }
    .map_err(|error| {
        tracing::warn!(%error, "failed to install privacy WH_KEYBOARD_LL local input blocker");
    })
    .ok();
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_ll_proc), module, 0) }
        .map_err(|error| {
            tracing::warn!(%error, "failed to install privacy WH_MOUSE_LL local input blocker");
        })
        .ok();
    if keyboard_hook.is_some() || mouse_hook.is_some() {
        LOCAL_INPUT_BLOCKED.store(true, Ordering::Release);
        tracing::info!(
            keyboard_blocked = keyboard_hook.is_some(),
            mouse_blocked = mouse_hook.is_some(),
            "privacy screen local physical input blocker active"
        );
    }

    let _ = ready_tx.send(Ok(listener_hwnd.0 as isize));

    let mut msg = MSG::default();
    'pump: loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        match msg.message {
            WM_PRIVACY_CMD => {
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        ThreadCommand::SetBitmaps(next) => {
                            PAINT_BITMAPS.with(|cell| {
                                *cell.borrow_mut() = next;
                            });
                            if let Some(mgr) = manager.as_ref() {
                                mgr.invalidate_all();
                            }
                        }
                        ThreadCommand::SetCursorHidden(hide) => {
                            if let Some(guard) = cursor_guard.as_mut() {
                                guard.set_hidden(hide);
                            }
                        }
                        ThreadCommand::Stop => {
                            break 'pump;
                        }
                    }
                }
            }
            WM_PRIVACY_SYNC_MONITORS => {
                SYNC_POSTED.set(false);
                if let Some(mgr) = manager.as_mut() {
                    if let Err(error) = mgr.sync_monitors(false) {
                        tracing::warn!(%error, "privacy screen monitor sync failed; scheduling retry");
                        unsafe {
                            let _ = SetTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID, 500, None);
                        }
                    } else {
                        unsafe {
                            let _ = KillTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID);
                        }
                    }
                }
            }
            WM_PRIVACY_SESSION_RETURN => {
                RETURN_POSTED.set(false);
                PHYSICAL_MODIFIERS.store(0, Ordering::Release);
                if let Some(mgr) = manager.as_mut() {
                    if let Err(error) = mgr.sync_monitors(true) {
                        tracing::debug!(%error, "privacy overlay re-sync after session/desktop switch deferred");
                        unsafe {
                            let _ = SetTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID, 500, None);
                        }
                    } else {
                        unsafe {
                            let _ = KillTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID);
                        }
                    }
                }
                if let Some(guard) = cursor_guard.as_mut() {
                    guard.reapply();
                }
            }
            WM_TIMER if msg.hwnd == listener_hwnd && msg.wParam.0 == TIMER_SYNC_RETRY_ID => {
                if let Some(mgr) = manager.as_mut() {
                    if mgr.sync_monitors(true).is_ok() {
                        unsafe {
                            let _ = KillTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID);
                        }
                    }
                } else {
                    unsafe {
                        let _ = KillTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID);
                    }
                }
            }
            WM_TIMER if msg.hwnd == listener_hwnd && msg.wParam.0 == TIMER_RAISE_DEBOUNCE_ID => {
                if let Some(mgr) = manager.as_mut() {
                    mgr.flush_debounced_raise(listener_hwnd);
                } else {
                    unsafe {
                        let _ = KillTimer(Some(listener_hwnd), TIMER_RAISE_DEBOUNCE_ID);
                    }
                }
            }
            WM_PRIVACY_RAISE_ALL => {
                RAISE_POSTED.set(false);
                if let Some(mgr) = manager.as_mut() {
                    mgr.request_raise_topmost(listener_hwnd);
                }
            }
            WM_HOTKEY if msg.wParam.0 as i32 == HOTKEY_EMERGENCY_EXIT_ID => {
                tracing::info!(
                    hotkey = EMERGENCY_HOTKEY_LABEL,
                    "local privacy screen emergency exit hotkey triggered"
                );
                let cb = Arc::clone(&on_emergency_exit);
                let _ = std::thread::Builder::new()
                    .name("privacy-emergency-exit".into())
                    .spawn(move || cb());
            }
            WM_PRIVACY_EMERGENCY_EXIT => {
                EMERGENCY_POSTED.store(false, Ordering::Release);
                tracing::info!(
                    hotkey = EMERGENCY_HOTKEY_LABEL,
                    "local privacy screen emergency exit chord triggered from low-level hook"
                );
                let cb = Arc::clone(&on_emergency_exit);
                let _ = std::thread::Builder::new()
                    .name("privacy-emergency-exit".into())
                    .spawn(move || cb());
            }
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }
    }

    alive.store(false, Ordering::Release);
    LOCAL_INPUT_BLOCKED.store(false, Ordering::Release);
    PHYSICAL_MODIFIERS.store(0, Ordering::Release);
    EMERGENCY_POSTED.store(false, Ordering::Release);
    if let Some(hook) = mouse_hook {
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
    if let Some(hook) = keyboard_hook {
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
    if hotkey_registered {
        unsafe {
            let _ = UnregisterHotKey(Some(listener_hwnd), HOTKEY_EMERGENCY_EXIT_ID);
        }
    }
    if wts_registered {
        unsafe {
            let _ = WTSUnRegisterSessionNotification(listener_hwnd);
        }
    }
    if !desktop_switch_hook.0.is_null() {
        unsafe {
            let _ = UnhookWinEvent(desktop_switch_hook);
        }
    }
    if !win_event_hook.0.is_null() {
        unsafe {
            let _ = UnhookWinEvent(win_event_hook);
        }
    }
    drop(cursor_guard);
    if let Some(mut mgr) = manager.take() {
        mgr.destroy_all();
    }
    LISTENER_HWND.set(0);
    RAISE_POSTED.set(false);
    SYNC_POSTED.set(false);
    RETURN_POSTED.set(false);
    PAINT_BITMAPS.with(|cell| {
        *cell.borrow_mut() = ScreensaverBitmaps::default();
    });
    unsafe {
        let _ = KillTimer(Some(listener_hwnd), TIMER_SYNC_RETRY_ID);
        let _ = DestroyWindow(listener_hwnd);
    }
    restore_dpi(prev_dpi);
}

fn restore_dpi(prev: windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT) {
    if !prev.0.is_null() {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
    }
}

/// Locks the interactive Windows workstation (no-op in Session 0).
pub(crate) fn lock_workstation() {
    if crate::platform::windows::host_service::process::session(std::process::id()).ok() == Some(0)
    {
        tracing::warn!("skipping LockWorkStation in Session 0");
        return;
    }
    if let Err(error) = unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
        tracing::warn!(%error, "LockWorkStation failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::windows::input::system::INPUT_MARKER;

    #[test]
    fn keyboard_hook_allows_remote_injected_and_blocks_physical_except_emergency_chord() {
        let mods = AtomicU8::new(0);
        // Remote OpenUUYC SendInput events must pass through untouched.
        assert_eq!(
            classify_keyboard_event(u32::from(b'A'), false, true, INPUT_MARKER, &mods),
            KeyDecision::Allow
        );
        // Arbitrary injected input without our INPUT_MARKER is still blocked.
        assert_eq!(
            classify_keyboard_event(u32::from(b'A'), false, true, 0, &mods),
            KeyDecision::Swallow
        );
        // Ordinary local physical keys are swallowed.
        assert_eq!(
            classify_keyboard_event(u32::from(b'P'), false, false, 0, &mods),
            KeyDecision::Swallow
        );
        // Physical Ctrl + Alt + Shift + P triggers emergency exit while swallowing keys.
        assert_eq!(
            classify_keyboard_event(u32::from(VK_LCONTROL.0), false, false, 0, &mods),
            KeyDecision::Swallow
        );
        assert_eq!(
            classify_keyboard_event(u32::from(VK_LMENU.0), false, false, 0, &mods),
            KeyDecision::Swallow
        );
        assert_eq!(
            classify_keyboard_event(u32::from(VK_LSHIFT.0), false, false, 0, &mods),
            KeyDecision::Swallow
        );
        assert_eq!(
            classify_keyboard_event(u32::from(b'P'), false, false, 0, &mods),
            KeyDecision::TriggerEmergencyExit
        );
        // Releasing Shift clears the chord so P no longer triggers exit.
        assert_eq!(
            classify_keyboard_event(u32::from(VK_LSHIFT.0), true, false, 0, &mods),
            KeyDecision::Swallow
        );
        assert_eq!(
            classify_keyboard_event(u32::from(b'P'), false, false, 0, &mods),
            KeyDecision::Swallow
        );
    }

    #[test]
    fn mouse_hook_allows_only_remote_marked_or_injected_touch_events() {
        assert!(!should_allow_mouse_event(0, 0));
        assert!(!should_allow_mouse_event(0, INPUT_MARKER));
        assert!(!should_allow_mouse_event(LLMHF_INJECTED_FLAG, 0));
        assert!(should_allow_mouse_event(LLMHF_INJECTED_FLAG, INPUT_MARKER));
        assert!(should_allow_mouse_event(
            LLMHF_INJECTED_FLAG,
            MI_WP_SIGNATURE | 0x2A
        ));
    }
}
