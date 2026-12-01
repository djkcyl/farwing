//! macOS chrome: fullscreen playback also hides the system menu bar so the
//! video owns the whole screen (the notch strip stays, the bar does not
//! slide over it on hover). Everything else rides the Linux/foreign-chrome
//! implementation.
#[path = "chrome_native_linux.rs"]
mod foreign;

pub(crate) use foreign::{
    WindowMoveState, WindowResizeState, cancel_pointer_operation, configure_dwm_window,
    update_nonmodal_window_move, update_nonmodal_window_resize,
};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use core_foundation::base::TCFType as _;
use core_foundation::runloop::{CFRunLoopTimer, kCFRunLoopCommonModes};
use winit::window::{Fullscreen, Window};

pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    // kiosk 式全屏:窗口直接铺满 screen.frame()(含刘海条,Space 全屏只会给
    // visibleFrame,黑条根本不在窗口里),标题栏由 winit 藏掉,无 Space 动画。
    use winit::platform::macos::WindowExtMacOS as _;
    // kiosk 对原生(Space)全屏是 no-op:先退出原生全屏再进 kiosk,退出时
    // 确保两边都清。转场中的一步 winit 自己会排队,不必等。
    if window.fullscreen().is_some() {
        window.set_fullscreen(None);
    }
    let applied = window.set_simple_fullscreen(fullscreen.is_some());
    let _ = fullscreen;
    // simple_fullscreen 自己设置 presentation 选项(Hide*,见 winit 的
    // 实现);重复覆盖反而会用非法组合把它改坏。只有它没接手时才兜底。
    if !applied {
        WANT_HIDDEN.store(fullscreen.is_some(), Ordering::Relaxed);
        if fullscreen.is_none() {
            apply_options(objc2_app_kit::NSApplicationPresentationOptions::empty());
        } else {
            start_retry_timer();
        }
    }
    // AppKit 只许在真正进入全屏 Space 之后设置 FullScreen|HideMenuBar,
    // 转场动画中设置会抛 NSException 直接 abort。置位意图,由主 RunLoop 的
    // 重试定时器在 Space 就绪后应用;退出全屏立即清空(清空总是合法)。
    WANT_HIDDEN.store(fullscreen.is_some(), Ordering::Relaxed);
    if fullscreen.is_none() {
        apply_options(objc2_app_kit::NSApplicationPresentationOptions::empty());
    } else {
        start_retry_timer();
    }
}

static WANT_HIDDEN: AtomicBool = AtomicBool::new(false);
static RETRY_TIMER: Mutex<usize> = Mutex::new(0);

/// Windows whose green-button (native Space) fullscreen is being rerouted into
/// the kiosk fullscreen. `set_simple_fullscreen` is a no-op while the native
/// fullscreen is active (winit refuses), so the Space exit is issued first and
/// the kiosk is entered only once `Window::fullscreen()` reports the exit done.
static ADOPTING: std::sync::LazyLock<
    Mutex<std::collections::HashMap<winit::window::WindowId, Instant>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
/// Exiting a fullscreen Space can take ~1s; past this the exit is re-issued.
const SWITCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The green traffic-light button enters the native Space fullscreen, whose
/// window does not own the notch strip. Reroute it into the kiosk fullscreen
/// the app's own fullscreen button uses. Called every frame from
/// `chrome::is_fullscreen` on the main thread.
pub(crate) fn adopt_native_fullscreen(window: &Window) {
    use winit::platform::macos::WindowExtMacOS as _;
    let id = window.id();
    if window.simple_fullscreen() {
        ADOPTING.lock().unwrap().remove(&id);
        return;
    }
    let native = window.fullscreen().is_some();
    let action = {
        let mut adopting = ADOPTING.lock().unwrap();
        match adopting.get_mut(&id) {
            None => {
                if !native {
                    None
                } else {
                    adopting.insert(id, Instant::now());
                    Some(false)
                }
            }
            Some(since) => {
                if Instant::now().duration_since(*since) > SWITCH_TIMEOUT {
                    *since = Instant::now();
                    Some(false)
                } else if native {
                    None // still riding the Space-exit animation
                } else {
                    adopting.remove(&id);
                    Some(true)
                }
            }
        }
    };
    match action {
        // Issue (or re-issue) the Space exit; the next frames complete it.
        Some(false) => set_fullscreen(window, None),
        // The exit landed: take the screen as kiosk, notch strip included.
        Some(true) => set_fullscreen(window, Some(Fullscreen::Borderless(None))),
        None => {}
    }
}

extern "C" fn retry_callout(timer: core_foundation_sys::runloop::CFRunLoopTimerRef, _info: *mut c_void) {
    if !WANT_HIDDEN.load(Ordering::Relaxed) {
        unsafe { CFRunLoopTimerInvalidate(timer as *mut c_void) };
        *RETRY_TIMER.lock().unwrap() = 0;
        return;
    }
    use objc2_app_kit::NSApplicationPresentationOptions as Opts;
    // 真隐藏要用 Hide*(AutoHide* 的语义就是贴边浮现)。全屏 Space 在切换
    // 和动画时会把 presentationOptions 清掉,所以成功后定时器也不停,
    // 持续重申(幂等),被系统改掉就补回来。
    // 不计失败次数:唯一停表条件是 WANT_HIDDEN 翻回 false(回调开头处理)
    let _ = apply_options(Opts::FullScreen | Opts::HideMenuBar | Opts::HideDock);
}

fn start_retry_timer() {
    if *RETRY_TIMER.lock().unwrap() != 0 {
        return; // 已有定时器在重试
    }
    let fire = unsafe { CFAbsoluteTimeGetCurrent() } + 0.4;
    let timer = CFRunLoopTimer::new(
        fire,
        0.5,
        0,
        0,
        retry_callout,
        std::ptr::null_mut(),
    );
    let raw = timer.as_CFTypeRef();
    *RETRY_TIMER.lock().unwrap() = raw as usize;
    let main = unsafe {
        core_foundation::runloop::CFRunLoop::wrap_under_get_rule(CFRunLoopGetMain())
    };
    main.add_timer(&timer, unsafe { core_foundation::runloop::kCFRunLoopCommonModes });
}

/// 成功返回 true;AppKit 抛异常(转场未完成)时兜住并返回 false。
fn apply_options(options: objc2_app_kit::NSApplicationPresentationOptions) -> bool {
    let mtm = match objc2::MainThreadMarker::new() {
        Some(mtm) => mtm,
        None => return false,
    };
    let app = std::panic::AssertUnwindSafe(objc2_app_kit::NSApplication::sharedApplication(mtm));
    let options = std::panic::AssertUnwindSafe(options);
    objc2::exception::catch(move || {
        let app = &*app;
        unsafe { app.setPresentationOptions(*options) };
        // 读回确认:AppKit 可能静默丢弃无效位,落位才停止重试
        unsafe { app.presentationOptions() }.contains(*options)
    })
    .unwrap_or(false)
}

unsafe extern "C" {
    fn CFRunLoopTimerInvalidate(timer: *mut c_void);
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFRunLoopGetMain() -> core_foundation_sys::runloop::CFRunLoopRef;
}
