//! Keeps macOS's own system shortcuts from acting while a remote-desktop
//! viewer window owns the keyboard: a session CGEventTap that swallows the
//! key combinations the remote should receive (Cmd-Tab, Mission Control,
//! Cmd-Q and friends). A tap only comes up when the user has granted the app
//! Accessibility permission; without it this stays inert, exactly like a
//! Linux session whose compositor offers no inhibitor.
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use core_foundation::base::TCFType as _;
use core_foundation::mach_port::CFMachPort;
use core_foundation::runloop::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};

// Raw FFI instead of core-graphics' CGEventTap wrapper: the wrapper maps a
// `None` callback result to "pass the original event through", so it can
// never swallow one. Swallowing needs a null return, which only our own
// CGEventTapCreate callback can give.
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        event_mask: u64,
        callback: unsafe extern "C" fn(
            proxy: *const c_void,
            event_type: u32,
            event: *const c_void,
            user_info: *mut c_void,
        ) -> *const c_void,
        user_info: *mut c_void,
    ) -> *mut c_void; // CFMachPortRef
    fn CGEventTapEnable(port: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
    fn CGEventGetFlags(event: *const c_void) -> u64;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

const SESSION_TAP: u32 = 1; // kCGSessionEventTap
const HEAD_INSERT: u32 = 0; // kCGHeadInsertEventTap
const TAP_DEFAULT: u32 = 0; // kCGEventTapOptionDefault (an active filter)
const KEY_DOWN: u32 = 10; // kCGEventKeyDown; FlagsChanged (12) only carries
// the modifier keys themselves and always passes through.
const EVENT_MASK: u64 = (1 << KEY_DOWN) | (1 << 12);
const KEYCODE_FIELD: u32 = 9; // kCGKeyboardEventKeycode
const FLAG_COMMAND: u64 = 0x0010_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;

/// The system's shortcuts, held back or let go for one viewer window. Each
/// window builds its own tap; only the focused one's is ever active.
pub(super) struct Shortcuts {
    /// What `update` last decided; the tap callback reads it. Also pins the
    /// `AtomicBool` the tap's user_info points at.
    active: Arc<AtomicBool>,
    user_info: *mut c_void,
    port: CFMachPort,
    source: CFRunLoopSource,
    runloop: CFRunLoop,
}

/// The accessibility warning is issued once per process however many viewer
/// windows ask.
static WARNED: AtomicBool = AtomicBool::new(false);

fn warn_untrusted() {
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "no Accessibility permission: allow OpenUUYC under 系统设置 → 隐私与安全性 → \
             辅助功能, otherwise macOS keeps Cmd-Tab and friends while the viewer \
             holds the keyboard"
        );
    }
}

impl Shortcuts {
    /// `None` without Accessibility permission (or when the tap is refused):
    /// the system's shortcuts then stay with macOS.
    pub(super) fn new(_window: &winit::window::Window) -> Option<Self> {
        // No prompt is raised; only the log hint above.
        // 带提示的探询:未授权时系统会弹出辅助功能申请面板(每次进程一次)。
        let prompt = {
            use core_foundation::base::TCFType as _;
            let key = core_foundation::string::CFString::new("AXTrustedCheckOptionPrompt");
            let value = core_foundation::boolean::CFBoolean::true_value();
            core_foundation::dictionary::CFDictionary::from_CFType_pairs(&[(key, value)])
        };
        if !unsafe { AXIsProcessTrustedWithOptions(prompt.as_concrete_TypeRef() as *const c_void) } {
            warn_untrusted();
            return None;
        }
        let active = Arc::new(AtomicBool::new(false));
        let user_info = Arc::into_raw(active.clone()) as *mut c_void;
        let port = unsafe {
            CGEventTapCreate(SESSION_TAP, HEAD_INSERT, TAP_DEFAULT, EVENT_MASK, callback, user_info)
        };
        // A refused tap means the same missing permission (or a locked-down
        // session); either way there is no mechanism, only the hint.
        if port.is_null() {
            let _ = unsafe { Arc::from_raw(user_info) };
            warn_untrusted();
            return None;
        }
        // Safe because CGEventTapCreate returned it under the create rule and
        // it is released when this struct drops.
        let port = unsafe { CFMachPort::wrap_under_create_rule(port as _) };
        let source = match port.create_runloop_source(0) {
            Ok(source) => source,
            Err(()) => {
                let _ = unsafe { Arc::from_raw(user_info) };
                return None;
            }
        };
        // winit runs the event loop (and thus every `Shortcuts::new`) on the
        // main thread, so the tap's source rides the main run loop winit pumps.
        let runloop = CFRunLoop::get_main();
        // Reading the extern static is safe once the framework is loaded: an
        // immutable CFString constant.
        runloop.add_source(&source, unsafe { kCFRunLoopCommonModes });
        unsafe { CGEventTapEnable(port.as_concrete_TypeRef() as *mut c_void, true) };
        Some(Self {
            active,
            user_info,
            port,
            source,
            runloop,
        })
    }

    /// Follows the shared gate and the "intercept shortcuts" setting, called
    /// on every frame and window event; repeating the state costs nothing.
    pub(super) fn update(
        &mut self,
        gate: super::input_gate::InputGate,
        context: &egui::Context,
        intercepts: bool,
    ) {
        // A tap takes keys from every window, like an X11 grab, so it follows
        // the full gate: the moment focus leaves this window the system's
        // shortcuts come back.
        let active = intercepts && gate.holds(context);
        let was = self.active.swap(active, Ordering::Relaxed);
        // The system disables a tap whose callback took too long; taking the
        // shortcuts back is a natural moment to revive it.
        if active && !was {
            unsafe { CGEventTapEnable(self.port.as_concrete_TypeRef() as *mut c_void, true) };
        }
    }
}

/// Swallows (returns null) the system shortcuts the remote should receive;
/// every other event passes through untouched.
unsafe extern "C" fn callback(
    _proxy: *const c_void,
    event_type: u32,
    event: *const c_void,
    user_info: *mut c_void,
) -> *const c_void {
    if event_type != KEY_DOWN {
        return event;
    }
    // 自己 repost 回来的事件直接放行:它只会到达本进程的窗口,由 winit
    // 转成键盘事件发给远端。kCGEventSourceUserData = 41。
    if unsafe { CGEventGetIntegerValueField(event, 41) } == REPOST_MAGIC {
        return event;
    }
    // Safe because user_info is the AtomicBool inside an Arc that outlives
    // the tap (removed and released in Drop before the Arc drops), and the
    // tap calls back on the same run loop that calls `update`.
    let active = unsafe { &*(user_info as *const AtomicBool) };
    if !active.load(Ordering::Relaxed) {
        return event;
    }
    let flags = unsafe { CGEventGetFlags(event) };
    let (command, control) = (flags & FLAG_COMMAND != 0, flags & FLAG_CONTROL != 0);
    // Plain keys, and plain F-row presses, always pass.
    if !command && !control {
        return event;
    }
    let keycode = unsafe { CGEventGetIntegerValueField(event, KEYCODE_FIELD) };
    let swallow = match keycode {
        // Cmd-Tab / Cmd-Shift-Tab (application switcher)
        48 => command,
        // Cmd-Space / Ctrl-Space (input source)
        49 => command || control,
        // Mission Control: Ctrl-Up / Ctrl-Down, F3
        126 | 125 => control,
        99 => true,
        // Launchpad: F4
        118 => true,
        // Spaces: Ctrl-Left / Ctrl-Right
        123 | 124 => control,
        // Cmd-Q / Cmd-W / Cmd-M belong to the remote's focused window
        12 | 13 | 46 => command,
        _ => false,
    };
    if swallow {
        // 吞掉系统的这份,repost 一份只给本进程:远端才能收到完整组合键
        // (否则 Win+Tab 只剩 Win,Windows 弹出开始菜单)。
        let copy = unsafe { CGEventCreateCopy(event) };
        if !copy.is_null() {
            unsafe { CGEventSetIntegerValueField(copy, 41, REPOST_MAGIC) };
            unsafe { CGEventPostToPid(std::process::id() as libc::pid_t, copy) };
            unsafe { CFRelease(copy) };
        }
        std::ptr::null()
    } else {
        event
    }
}

const REPOST_MAGIC: i64 = 0x4F50454E55555943; // "OPENUUYC"
unsafe extern "C" {
    fn CGEventCreateCopy(event: *const c_void) -> *mut c_void;
    fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    fn CGEventPostToPid(pid: libc::pid_t, event: *const c_void);
    fn CFRelease(cf: *mut c_void);
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        self.runloop
            .remove_source(&self.source, unsafe { kCFRunLoopCommonModes });
        // Dropping `port` releases the tap; reclaim the ref `new` handed to
        // user_info so the AtomicBool dies with it.
        let _ = unsafe { Arc::from_raw(self.user_info) };
    }
}
