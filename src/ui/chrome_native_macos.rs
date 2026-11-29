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

use core_foundation::base::TCFType as _;
use core_foundation::runloop::{CFRunLoopTimer, kCFRunLoopCommonModes};
use winit::window::{Fullscreen, Window};

pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    window.set_fullscreen(fullscreen.clone());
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

extern "C" fn retry_callout(timer: core_foundation_sys::runloop::CFRunLoopTimerRef, _info: *mut c_void) {
    if !WANT_HIDDEN.load(Ordering::Relaxed) {
        unsafe { CFRunLoopTimerInvalidate(timer as *mut c_void) };
        *RETRY_TIMER.lock().unwrap() = 0;
        return;
    }
    use objc2_app_kit::NSApplicationPresentationOptions as Opts;
    // AppKit 规定 FullScreen 只能与 AutoHideDock / AutoHideMenuBar 组合
    // (HideMenuBar|HideDock 是 manual-only 选项,混用会抛异常)。
    if apply_options(Opts::FullScreen | Opts::AutoHideMenuBar | Opts::AutoHideDock) {
        unsafe { CFRunLoopTimerInvalidate(timer as *mut c_void) };
        *RETRY_TIMER.lock().unwrap() = 0;
    }
}

fn start_retry_timer() {
    if *RETRY_TIMER.lock().unwrap() != 0 {
        return; // 已有定时器在重试
    }
    let fire = unsafe { CFAbsoluteTimeGetCurrent() } + 0.4;
    let timer = CFRunLoopTimer::new(
        fire,
        0.25,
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
