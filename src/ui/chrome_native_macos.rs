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
use winit::window::{Fullscreen, Window};

pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    window.set_fullscreen(fullscreen.clone());
    // 全屏 Space 的菜单栏由 presentationOptions 管:setMenuBarVisible 会被
    // 系统的 hover 自动浮现覆盖。.fullScreen + .hideMenuBar 才压得住,
    // 顺带把 Dock 也收了。
    let app = objc2_app_kit::NSApplication::sharedApplication(
        objc2::MainThreadMarker::new().expect("chrome runs on the winit main thread"),
    );
    use objc2_app_kit::NSApplicationPresentationOptions;
    let options = if fullscreen.is_some() {
        NSApplicationPresentationOptions::FullScreen | NSApplicationPresentationOptions::HideMenuBar
    } else {
        NSApplicationPresentationOptions::empty()
    };
    let _ = unsafe { app.setPresentationOptions(options) };
}
