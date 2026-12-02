//! macOS 播放窗口的原生绿键与 kiosk 全屏。
#[path = "chrome_native_linux.rs"]
mod foreign;

pub(crate) use foreign::{
    WindowMoveState, WindowResizeState, cancel_pointer_operation, configure_dwm_window,
    update_nonmodal_window_move, update_nonmodal_window_resize,
};
use objc2::ffi::{
    OBJC_ASSOCIATION_RETAIN_NONATOMIC, objc_getAssociatedObject, objc_setAssociatedObject,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSView, NSWindow, NSWindowButton};
use std::cell::Cell;
use std::sync::{Arc, Weak};
use winit::platform::macos::WindowExtMacOS as _;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window};

type ToggleFullscreen = fn(&Arc<Window>);
static GREEN_BUTTON_KEY: u8 = 0;

struct GreenButtonState {
    window: Weak<Window>,
    toggle: Cell<Option<ToggleFullscreen>>,
}

define_class!(
    // NSObject 无子类约束，按钮回调与状态只在主线程访问。
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FarwingGreenButtonTarget"]
    #[ivars = GreenButtonState]
    struct GreenButtonTarget;

    impl GreenButtonTarget {
        #[unsafe(method(farwingGreenButtonPressed:))]
        fn pressed(&self, sender: Option<&AnyObject>) {
            let Some(window) = self.ivars().window.upgrade() else {
                return;
            };
            if let Some(toggle) = self.ivars().toggle.get()
                && !NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option)
            {
                toggle(&window);
                window.request_redraw();
            } else if let Some(native) = appkit_window(&window, self.mtm()) {
                native.zoom(sender);
            }
        }
    }
);

impl GreenButtonTarget {
    fn attached_to(window: &NSWindow) -> Option<&Self> {
        // 此 key 仅存本类型，关联对象由 window 持有且不会被替换。
        unsafe {
            objc_getAssociatedObject(window.as_ref(), (&raw const GREEN_BUTTON_KEY).cast())
                .cast::<Self>()
                .as_ref()
        }
    }

    fn bind(&self, window: &NSWindow) {
        if let Some(button) = window.standardWindowButton(NSWindowButton::ZoomButton) {
            let action = sel!(farwingGreenButtonPressed:);
            // NSControl 的 target 不保活；NSWindow 已持有它。
            unsafe {
                button.setTarget(Some(self.as_ref()));
                button.setAction(Some(action));
            }
            debug_assert!(
                button.action() == Some(action)
                    && button
                        .target()
                        .as_deref()
                        .is_some_and(|target| std::ptr::eq(target, self.as_ref()))
            );
        }
    }
}

fn appkit_window(window: &Window, _mtm: MainThreadMarker) -> Option<Retained<NSWindow>> {
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // winit 在 window 存活期间持有这个 NSView。
    unsafe { handle.ns_view.cast::<NSView>().as_ref() }.window()
}

pub(crate) fn configure_green_button(window: &Arc<Window>, toggle: Option<ToggleFullscreen>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(native) = appkit_window(window, mtm) else {
        return;
    };
    if let Some(target) = GreenButtonTarget::attached_to(&native) {
        target.ivars().toggle.set(toggle);
        target.bind(&native);
        return;
    }
    let target = GreenButtonTarget::alloc(mtm).set_ivars(GreenButtonState {
        window: Arc::downgrade(window),
        toggle: Cell::new(toggle),
    });
    let target: Retained<GreenButtonTarget> = unsafe { msg_send![super(target), init] };
    unsafe {
        objc_setAssociatedObject(
            Retained::as_ptr(&native).cast_mut().cast(),
            (&raw const GREEN_BUTTON_KEY).cast(),
            Retained::as_ptr(&target).cast_mut().cast(),
            OBJC_ASSOCIATION_RETAIN_NONATOMIC,
        );
    }
    target.bind(&native);
}

pub(crate) fn set_fullscreen(window: &Window, fullscreen: Option<Fullscreen>) {
    if window.fullscreen().is_some() {
        if fullscreen.is_none() {
            window.set_fullscreen(None);
        }
    } else if window.set_simple_fullscreen(fullscreen.is_some()) && fullscreen.is_none() {
        // 恢复窗口样式可能重建绿键；只重绑已经安装的 target。
        if let Some(native) = MainThreadMarker::new().and_then(|mtm| appkit_window(window, mtm))
            && let Some(target) = GreenButtonTarget::attached_to(&native)
        {
            target.bind(&native);
        }
    }
}
