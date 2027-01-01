//! Host-side Windows UI Automation (UIA) window management, fast descendant search
//! (`FindAllBuildCache` + `CacheRequest`), wrapper-folding control-tree inspection,
//! Chromium/Electron accessibility wake-up, and full semantic element invocation (`OUMCP01`).
//!
//! Security boundaries:
//! - Strictly filters out windows matched by `window_mask` Sensitive Window Protection.
//! - Never reads `Value` from password controls (`IsPassword == true`).

use super::protocol::{UiaElementMatch, UiaNode, WindowInfo};
use crate::features::host::assist::WindowProtection;
use crate::platform::windows::host_service::process;
use crate::platform::windows::window_mask;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationScrollItemPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, TreeScope_Descendants, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId, UIA_CustomControlTypeId,
    UIA_DataGridControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ExpandCollapsePatternId, UIA_GroupControlTypeId,
    UIA_HasKeyboardFocusPropertyId, UIA_HeaderControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsLegacyIAccessiblePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId, UIA_IsScrollItemPatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId, UIA_LegacyIAccessiblePatternId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_PaneControlTypeId,
    UIA_ProgressBarControlTypeId, UIA_RadioButtonControlTypeId, UIA_RuntimeIdPropertyId,
    UIA_ScrollBarControlTypeId, UIA_ScrollItemPatternId, UIA_SelectionItemPatternId,
    UIA_SliderControlTypeId, UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId,
    UIA_StatusBarControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
    UIA_TableControlTypeId, UIA_TextControlTypeId, UIA_TitleBarControlTypeId, UIA_TogglePatternId,
    UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_ValueValuePropertyId,
    UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, IsZoomed, OBJID_CLIENT, PostMessageW, SMTO_ABORTIFHUNG, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, SW_SHOW, SendMessageTimeoutW, SetForegroundWindow, ShowWindow,
    WM_CLOSE, WM_GETOBJECT, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, BSTR, Interface};

/// Cached runtime IDs from recent `ui_inspect_tree` / `ui_find_elements` calls so
/// `ui_invoke` can re-locate elements cleanly on a dedicated COM thread without holding
/// cross-thread COM pointers.
#[derive(Clone, Debug)]
struct CachedElement {
    hwnd: u64,
    runtime_id: Vec<i32>,
    screen_id: i32,
    norm_center: [f64; 2],
}

#[derive(Default)]
pub(crate) struct UiaCache {
    elements: Mutex<HashMap<String, CachedElement>>,
}

impl UiaCache {
    fn merge_prefix(&self, prefix: char, map: HashMap<String, CachedElement>) {
        let mut guard = self.elements.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| !k.starts_with(prefix));
        guard.extend(map);
    }

    fn get(&self, id: &str) -> Option<CachedElement> {
        self.elements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }
}

struct ComGuard {
    should_uninit: bool,
}
impl ComGuard {
    fn init() -> Self {
        let should_uninit = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { should_uninit }
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(crate) fn find_screen_for_rect(
    screens: &[crate::media::capture::Screen],
    rect: RECT,
) -> (i32, [f64; 4]) {
    let cx = (rect.left + rect.right) / 2;
    let cy = (rect.top + rect.bottom) / 2;
    let target = screens
        .iter()
        .find(|s| {
            cx >= s.left
                && cx < s.left + s.width as i32
                && cy >= s.top
                && cy < s.top + s.height as i32
        })
        .or_else(|| screens.iter().find(|s| s.primary))
        .or_else(|| screens.first());
    if let Some(s) = target {
        let w = s.width.max(1) as f64;
        let h = s.height.max(1) as f64;
        let x0 = ((rect.left - s.left) as f64 / w).clamp(0.0, 1.0);
        let y0 = ((rect.top - s.top) as f64 / h).clamp(0.0, 1.0);
        let x1 = ((rect.right - s.left) as f64 / w).clamp(0.0, 1.0);
        let y1 = ((rect.bottom - s.top) as f64 / h).clamp(0.0, 1.0);
        (s.id, [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)])
    } else {
        (0, [0.0, 0.0, 0.0, 0.0])
    }
}

fn rect_on_screen(
    screen: Option<&crate::media::capture::Screen>,
    r: RECT,
) -> (i32, [f64; 4], [f64; 2]) {
    if let Some(s) = screen {
        let w = s.width.max(1) as f64;
        let h = s.height.max(1) as f64;
        let x0 = ((r.left - s.left) as f64 / w).clamp(0.0, 1.0);
        let y0 = ((r.top - s.top) as f64 / h).clamp(0.0, 1.0);
        let x1 = ((r.right - s.left) as f64 / w).clamp(0.0, 1.0);
        let y1 = ((r.bottom - s.top) as f64 / h).clamp(0.0, 1.0);
        (
            s.id,
            [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)],
            [(x0 + x1) * 0.5, (y0 + y1) * 0.5],
        )
    } else {
        (0, [0.0; 4], [0.5, 0.5])
    }
}

fn get_window_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
        .trim()
        .to_owned()
}

fn get_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

pub(crate) fn window_bounds(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if ok.is_err() || rect.right <= rect.left || rect.bottom <= rect.top {
        let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    }
    rect
}

/// Nudges Chromium/Electron windows (`Chrome_WidgetWin_*` + `Chrome_RenderWidgetHostHWND`)
/// to materialize their lazy accessibility tree via `WM_GETOBJECT(OBJID_CLIENT)`.
fn is_chromium_window(hwnd: HWND) -> bool {
    let cls = get_class_name(hwnd);
    cls.starts_with("Chrome_WidgetWin_") || cls.contains("CefBrowserWindow")
}

fn wake_chromium_accessibility(hwnd: HWND) {
    unsafe {
        let mut res = 0usize;
        let _ = SendMessageTimeoutW(
            hwnd,
            WM_GETOBJECT,
            WPARAM(0),
            LPARAM(OBJID_CLIENT.0 as isize),
            SMTO_ABORTIFHUNG,
            120,
            Some(&mut res),
        );

        unsafe extern "system" fn child_cb(child: HWND, _lparam: LPARAM) -> BOOL {
            let cls = get_class_name(child);
            if cls.starts_with("Chrome_RenderWidgetHostHWND")
                || cls.starts_with("Intermediate D3D Window")
                || cls.starts_with("Chrome_WidgetWin_")
            {
                let mut r = 0usize;
                let _ = unsafe {
                    SendMessageTimeoutW(
                        child,
                        WM_GETOBJECT,
                        WPARAM(0),
                        LPARAM(OBJID_CLIENT.0 as isize),
                        SMTO_ABORTIFHUNG,
                        100,
                        Some(&mut r),
                    )
                };
            }
            BOOL(1)
        }
        let _ = EnumChildWindows(Some(hwnd), Some(child_cb), LPARAM(0));
    }
}

pub(crate) async fn handle_list_windows(
    include_minimized: bool,
    policy: Option<WindowProtection>,
) -> Result<(Vec<WindowInfo>, u64)> {
    crate::spawn_blocking_erased(move || {
        let screens = crate::features::host::capture::screens().unwrap_or_default();
        let fg = unsafe { GetForegroundWindow() };
        let fg_u64 = fg.0 as isize as u64;

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            list.push(hwnd);
            BOOL(1)
        }

        let mut hwnds: Vec<HWND> = Vec::with_capacity(128);
        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut hwnds as *mut Vec<HWND> as isize));
        }

        let mut out = Vec::new();
        for hwnd in hwnds {
            if !unsafe { IsWindowVisible(hwnd) }.as_bool() || is_cloaked(hwnd) {
                continue;
            }
            let minimized = unsafe { IsIconic(hwnd) }.as_bool();
            if minimized && !include_minimized {
                continue;
            }
            let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
            if (ex & WS_EX_TOOLWINDOW.0) != 0 {
                continue;
            }
            if let Some(pol) = policy.as_ref()
                && window_mask::hwnd_matches_protection(hwnd, pol)
            {
                continue;
            }
            let title = get_window_text(hwnd);
            if title.is_empty() {
                continue;
            }
            let class_name = get_class_name(hwnd);
            if matches!(
                class_name.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                continue;
            }
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            let process_name = process::image(pid)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();

            let rect = window_bounds(hwnd);
            if !minimized && (rect.right - rect.left < 10 || rect.bottom - rect.top < 10) {
                continue;
            }
            let (screen_id, norm_rect) = find_screen_for_rect(&screens, rect);
            let hwnd_u64 = hwnd.0 as isize as u64;
            out.push(WindowInfo {
                hwnd: hwnd_u64,
                title,
                class_name,
                process_name,
                pid,
                screen_id,
                rect: [rect.left, rect.top, rect.right, rect.bottom],
                norm_rect,
                foreground: hwnd_u64 == fg_u64,
                minimized,
                maximized: unsafe { IsZoomed(hwnd) }.as_bool(),
            });
        }

        let safe_fg = if out.iter().any(|w| w.hwnd == fg_u64) {
            fg_u64
        } else {
            0
        };
        Ok((out, safe_fg))
    })
    .await
    .context("枚举远端窗口任务中断")?
}

pub(crate) async fn handle_focus_window(
    hwnd_u64: u64,
    action: String,
    policy: Option<WindowProtection>,
) -> Result<serde_json::Value> {
    crate::spawn_blocking_erased(move || {
        let hwnd = HWND(hwnd_u64 as isize as *mut std::ffi::c_void);
        ensure!(
            !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "目标窗口 HWND 0x{hwnd_u64:x} 无效或已关闭"
        );
        if let Some(pol) = policy.as_ref()
            && window_mask::hwnd_matches_protection(hwnd, pol)
        {
            bail!("目标窗口受敏感窗口保护策略限制，拒绝操作");
        }
        unsafe {
            match action.as_str() {
                "focus" => {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                    }
                    let _ = SetForegroundWindow(hwnd);
                }
                "restore" => {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
                "minimize" => {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
                "maximize" => {
                    let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                    let _ = SetForegroundWindow(hwnd);
                }
                "close" => {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                other => {
                    bail!("无效窗口操作 `{other}`（支持 focus/restore/minimize/maximize/close）")
                }
            }
        }
        Ok(serde_json::json!({
            "ok": true,
            "hwnd": hwnd_u64,
            "action": action,
            "title": get_window_text(hwnd),
        }))
    })
    .await
    .context("窗口控制任务中断")?
}

fn control_type_name(id: i32) -> &'static str {
    match id {
        x if x == UIA_ButtonControlTypeId.0 => "Button",
        x if x == UIA_CheckBoxControlTypeId.0 => "CheckBox",
        x if x == UIA_ComboBoxControlTypeId.0 => "ComboBox",
        x if x == UIA_EditControlTypeId.0 => "Edit",
        x if x == UIA_HyperlinkControlTypeId.0 => "Hyperlink",
        x if x == UIA_ImageControlTypeId.0 => "Image",
        x if x == UIA_ListItemControlTypeId.0 => "ListItem",
        x if x == UIA_ListControlTypeId.0 => "List",
        x if x == UIA_MenuControlTypeId.0 => "Menu",
        x if x == UIA_MenuBarControlTypeId.0 => "MenuBar",
        x if x == UIA_MenuItemControlTypeId.0 => "MenuItem",
        x if x == UIA_ProgressBarControlTypeId.0 => "ProgressBar",
        x if x == UIA_RadioButtonControlTypeId.0 => "RadioButton",
        x if x == UIA_ScrollBarControlTypeId.0 => "ScrollBar",
        x if x == UIA_SliderControlTypeId.0 => "Slider",
        x if x == UIA_SpinnerControlTypeId.0 => "Spinner",
        x if x == UIA_StatusBarControlTypeId.0 => "StatusBar",
        x if x == UIA_TabControlTypeId.0 => "Tab",
        x if x == UIA_TabItemControlTypeId.0 => "TabItem",
        x if x == UIA_TextControlTypeId.0 => "Text",
        x if x == UIA_ToolBarControlTypeId.0 => "ToolBar",
        x if x == UIA_ToolTipControlTypeId.0 => "ToolTip",
        x if x == UIA_TreeControlTypeId.0 => "Tree",
        x if x == UIA_TreeItemControlTypeId.0 => "TreeItem",
        x if x == UIA_CustomControlTypeId.0 => "Custom",
        x if x == UIA_GroupControlTypeId.0 => "Group",
        x if x == UIA_DataGridControlTypeId.0 => "DataGrid",
        x if x == UIA_DataItemControlTypeId.0 => "DataItem",
        x if x == UIA_DocumentControlTypeId.0 => "Document",
        x if x == UIA_SplitButtonControlTypeId.0 => "SplitButton",
        x if x == UIA_WindowControlTypeId.0 => "Window",
        x if x == UIA_PaneControlTypeId.0 => "Pane",
        x if x == UIA_HeaderControlTypeId.0 => "Header",
        x if x == UIA_TableControlTypeId.0 => "Table",
        x if x == UIA_TitleBarControlTypeId.0 => "TitleBar",
        _ => "Element",
    }
}

fn is_interactive_control_type(ctrl_type_name: &str) -> bool {
    matches!(
        ctrl_type_name,
        "Button"
            | "CheckBox"
            | "ComboBox"
            | "Edit"
            | "Hyperlink"
            | "ListItem"
            | "MenuItem"
            | "RadioButton"
            | "Slider"
            | "Spinner"
            | "SplitButton"
            | "TabItem"
            | "TreeItem"
            | "DataItem"
    )
}

fn has_action_pattern(patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        matches!(
            p.as_str(),
            "invoke" | "select" | "toggle" | "expand" | "set_value"
        )
    })
}

fn is_transparent_wrapper(
    ctrl_type_name: &str,
    name: &str,
    automation_id: &str,
    value: &Option<String>,
    patterns: &[String],
) -> bool {
    matches!(
        ctrl_type_name,
        "Pane" | "Group" | "Custom" | "Document" | "List" | "ToolBar" | "Tab"
    ) && name.is_empty()
        && automation_id.is_empty()
        && value.is_none()
        && !has_action_pattern(patterns)
}

fn read_runtime_id(elem: &IUIAutomationElement) -> Vec<i32> {
    let Ok(sa_ptr) = (unsafe { elem.GetRuntimeId() }) else {
        return Vec::new();
    };
    if sa_ptr.is_null() {
        return Vec::new();
    }
    unsafe {
        use windows::Win32::System::Ole::{
            SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
            SafeArrayUnaccessData,
        };
        let mut out = Vec::new();
        if let (Ok(lb), Ok(ub)) = (SafeArrayGetLBound(sa_ptr, 1), SafeArrayGetUBound(sa_ptr, 1))
            && ub >= lb
        {
            let count = (ub - lb + 1).min(32) as usize;
            let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
            if SafeArrayAccessData(sa_ptr, &mut data).is_ok() && !data.is_null() {
                let slice = std::slice::from_raw_parts(data as *const i32, count);
                out.extend_from_slice(slice);
                let _ = SafeArrayUnaccessData(sa_ptr);
            }
        }
        let _ = SafeArrayDestroy(sa_ptr);
        out
    }
}

fn build_cache_request(automation: &IUIAutomation) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let req = automation.CreateCacheRequest()?;
        for prop in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_RuntimeIdPropertyId,
            UIA_ValueValuePropertyId,
            UIA_IsInvokePatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_IsScrollItemPatternAvailablePropertyId,
            UIA_IsLegacyIAccessiblePatternAvailablePropertyId,
        ] {
            let _ = req.AddProperty(prop);
        }
        Ok(req)
    }
}

fn cached_bool(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> bool {
    unsafe { elem.GetCachedPropertyValue(prop) }
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false)
}

fn cached_string(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> String {
    unsafe { elem.GetCachedPropertyValue(prop) }
        .ok()
        .and_then(|v| BSTR::try_from(&v).ok())
        .map(|b| b.to_string())
        .unwrap_or_default()
}

fn cached_patterns(elem: &IUIAutomationElement) -> Vec<String> {
    let mut out = Vec::new();
    if cached_bool(elem, UIA_IsInvokePatternAvailablePropertyId) {
        out.push("invoke".to_owned());
    }
    if cached_bool(elem, UIA_IsSelectionItemPatternAvailablePropertyId) {
        out.push("select".to_owned());
    }
    if cached_bool(elem, UIA_IsTogglePatternAvailablePropertyId) {
        out.push("toggle".to_owned());
    }
    if cached_bool(elem, UIA_IsExpandCollapsePatternAvailablePropertyId) {
        out.push("expand".to_owned());
    }
    if cached_bool(elem, UIA_IsValuePatternAvailablePropertyId) {
        out.push("set_value".to_owned());
    }
    if cached_bool(elem, UIA_IsScrollItemPatternAvailablePropertyId) {
        out.push("scroll_into_view".to_owned());
    }
    if out.is_empty() && cached_bool(elem, UIA_IsLegacyIAccessiblePatternAvailablePropertyId) {
        out.push("default".to_owned());
    }
    out
}

fn current_patterns(elem: &IUIAutomationElement) -> Vec<String> {
    let check = |prop| {
        unsafe { elem.GetCurrentPropertyValue(prop) }
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
    };
    let mut out = Vec::new();
    if check(UIA_IsInvokePatternAvailablePropertyId) {
        out.push("invoke".to_owned());
    }
    if check(UIA_IsSelectionItemPatternAvailablePropertyId) {
        out.push("select".to_owned());
    }
    if check(UIA_IsTogglePatternAvailablePropertyId) {
        out.push("toggle".to_owned());
    }
    if check(UIA_IsExpandCollapsePatternAvailablePropertyId) {
        out.push("expand".to_owned());
    }
    if check(UIA_IsValuePatternAvailablePropertyId) {
        out.push("set_value".to_owned());
    }
    if check(UIA_IsScrollItemPatternAvailablePropertyId) {
        out.push("scroll_into_view".to_owned());
    }
    out
}

/// Fast descendant search via `IUIAutomationElement::FindAllBuildCache(TreeScope_Descendants)`.
/// Penetrates deep Chromium/Electron DOM wrappers in a single COM roundtrip and caches
/// every returned element ID (`f1`, `f2`, ...) for immediate `ui_invoke`.
pub(crate) async fn handle_find_elements(
    hwnd_opt: Option<u64>,
    query: Option<String>,
    control_type: Option<String>,
    interactive_only: bool,
    max_results: usize,
    policy: Option<WindowProtection>,
    cache: Arc<UiaCache>,
) -> Result<(u64, String, i32, usize, bool, Vec<UiaElementMatch>)> {
    let limit = if max_results == 0 {
        80
    } else {
        max_results.clamp(1, 300)
    };
    let query_lower = query
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let ct_lower = control_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    crate::spawn_blocking_erased(move || {
        let _com = ComGuard::init();
        let hwnd = match hwnd_opt {
            Some(h) if h != 0 => HWND(h as isize as *mut std::ffi::c_void),
            _ => unsafe { GetForegroundWindow() },
        };
        ensure!(
            !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "目标窗口无效或无前台窗口"
        );
        if let Some(pol) = policy.as_ref()
            && window_mask::hwnd_matches_protection(hwnd, pol)
        {
            bail!("目标窗口受敏感窗口保护策略限制，拒绝搜索控件");
        }

        let is_chromium = is_chromium_window(hwnd);
        if is_chromium {
            wake_chromium_accessibility(hwnd);
        }

        let hwnd_u64 = hwnd.0 as isize as u64;
        let title = get_window_text(hwnd);
        let screens = crate::features::host::capture::screens().unwrap_or_default();
        let win_rect = window_bounds(hwnd);
        let (screen_id, _) = find_screen_for_rect(&screens, win_rect);
        let screen = screens.iter().find(|s| s.id == screen_id);

        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .context("初始化 Windows UI Automation 失败")?;
        let root_elem =
            unsafe { automation.ElementFromHandle(hwnd) }.context("读取窗口 UIA 根元素失败")?;
        let true_cond = unsafe { automation.CreateTrueCondition() }?;
        let cache_req = build_cache_request(&automation)?;

        let mut arr =
            unsafe { root_elem.FindAllBuildCache(TreeScope_Descendants, &true_cond, &cache_req) }
                .context("批量查询 UIA 子控件失败")?;
        let mut total_scanned = unsafe { arr.Length() }.unwrap_or(0).max(0) as usize;

        // Chromium/Electron materializes its AXTree asynchronously after the first wake-up.
        // If only the outer shell Panes were present, wait briefly and query once more.
        if is_chromium && total_scanned <= 12 {
            std::thread::sleep(Duration::from_millis(180));
            if let Ok(arr2) = unsafe {
                root_elem.FindAllBuildCache(TreeScope_Descendants, &true_cond, &cache_req)
            } {
                let len2 = unsafe { arr2.Length() }.unwrap_or(0).max(0) as usize;
                if len2 > total_scanned {
                    arr = arr2;
                    total_scanned = len2;
                }
            }
        }

        let mut results = Vec::new();
        let mut next_cache = HashMap::new();
        let mut truncated = false;
        let scan_cap = total_scanned.min(4000);

        for i in 0..scan_cap {
            let Ok(elem) = (unsafe { arr.GetElement(i as i32) }) else {
                continue;
            };
            if unsafe { elem.CachedIsOffscreen() }
                .map(|b| b.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let r = unsafe { elem.CachedBoundingRectangle() }.unwrap_or_default();
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }

            let ctrl_type_id = unsafe { elem.CachedControlType() }
                .map(|t| t.0)
                .unwrap_or(0);
            let ct_name = control_type_name(ctrl_type_id);
            if let Some(ref want_ct) = ct_lower
                && !ct_name.to_ascii_lowercase().contains(want_ct)
            {
                continue;
            }

            let name = unsafe { elem.CachedName() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let automation_id = unsafe { elem.CachedAutomationId() }
                .map(|b| b.to_string())
                .unwrap_or_default();
            let is_password = unsafe { elem.CachedIsPassword() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let value = if is_password {
                Some("[REDACTED_PASSWORD]".to_owned())
            } else {
                let raw_val = cached_string(&elem, UIA_ValueValuePropertyId);
                if raw_val.is_empty() {
                    None
                } else {
                    Some(raw_val.chars().take(160).collect())
                }
            };
            let patterns = cached_patterns(&elem);

            if is_transparent_wrapper(ct_name, &name, &automation_id, &value, &patterns) {
                continue;
            }
            if interactive_only
                && !is_interactive_control_type(ct_name)
                && !has_action_pattern(&patterns)
            {
                continue;
            }
            if let Some(ref needle) = query_lower {
                let hit_name = name.to_ascii_lowercase().contains(needle);
                let hit_aid = automation_id.to_ascii_lowercase().contains(needle);
                let hit_val = !is_password
                    && value
                        .as_deref()
                        .is_some_and(|v| v.to_ascii_lowercase().contains(needle));
                if !hit_name && !hit_aid && !hit_val {
                    continue;
                }
            }

            if results.len() >= limit {
                truncated = true;
                break;
            }

            let enabled = unsafe { elem.CachedIsEnabled() }
                .map(|b| b.as_bool())
                .unwrap_or(true);
            let focused = unsafe { elem.CachedHasKeyboardFocus() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let (elem_sid, norm_rect, norm_center) = rect_on_screen(screen, r);
            let element_id = format!("f{}", results.len() + 1);
            let rid = read_runtime_id(&elem);
            next_cache.insert(
                element_id.clone(),
                CachedElement {
                    hwnd: hwnd_u64,
                    runtime_id: rid,
                    screen_id: elem_sid,
                    norm_center,
                },
            );
            results.push(UiaElementMatch {
                element_id,
                control_type: ct_name.to_owned(),
                name: name.chars().take(160).collect(),
                automation_id: automation_id.chars().take(80).collect(),
                value,
                enabled,
                focused,
                screen_id: elem_sid,
                rect: [r.left, r.top, r.right, r.bottom],
                norm_rect,
                norm_center,
                patterns,
            });
        }

        cache.merge_prefix('f', next_cache);
        Ok((
            hwnd_u64,
            title,
            screen_id,
            total_scanned,
            truncated,
            results,
        ))
    })
    .await
    .context("UIA 控件搜索线程中断")?
}

/// Walks the UIA control tree while **folding transparent layout wrappers**
/// (unnamed `Pane`/`Group`/`Custom` containers with no interactive patterns) so deep
/// Chromium/Electron shells do not consume `max_depth` or `max_nodes`.
#[allow(clippy::too_many_arguments)]
fn walk_uia_folded(
    walker: &IUIAutomationTreeWalker,
    elem: &IUIAutomationElement,
    hwnd_u64: u64,
    screen: Option<&crate::media::capture::Screen>,
    raw_depth: u32,
    visible_depth: u32,
    max_visible_depth: u32,
    max_nodes: usize,
    counter: &mut usize,
    truncated: &mut bool,
    cache: &mut HashMap<String, CachedElement>,
    force_keep: bool,
) -> Vec<UiaNode> {
    if *counter >= max_nodes {
        *truncated = true;
        return Vec::new();
    }

    let ctrl_type_id = unsafe { elem.CurrentControlType() }
        .map(|t| t.0)
        .unwrap_or(0);
    let ct_name = control_type_name(ctrl_type_id);
    let name = unsafe { elem.CurrentName() }
        .map(|b| b.to_string())
        .unwrap_or_default();
    let automation_id = unsafe { elem.CurrentAutomationId() }
        .map(|b| b.to_string())
        .unwrap_or_default();
    let is_password = unsafe { elem.CurrentIsPassword() }
        .map(|b| b.as_bool())
        .unwrap_or(false);

    let value = if is_password {
        Some("[REDACTED_PASSWORD]".to_owned())
    } else if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_ValuePatternId) }
        && let Ok(vp) = unk.cast::<IUIAutomationValuePattern>()
        && let Ok(val) = unsafe { vp.CurrentValue() }
    {
        let s = val.to_string();
        if s.is_empty() {
            None
        } else {
            Some(s.chars().take(160).collect())
        }
    } else {
        None
    };

    let patterns = current_patterns(elem);
    let transparent =
        !force_keep && is_transparent_wrapper(ct_name, &name, &automation_id, &value, &patterns);

    // Traverse children up to raw_depth 24 (enough to pass Electron's outer Pane shells),
    // but only increment `visible_depth` when the current node is kept.
    let next_visible_depth = if transparent {
        visible_depth
    } else {
        visible_depth + 1
    };

    if transparent {
        let mut hoisted = Vec::new();
        if raw_depth < 24 && visible_depth < max_visible_depth {
            let mut child_opt = unsafe { walker.GetFirstChildElement(elem) }.ok();
            while let Some(child) = child_opt {
                if *counter >= max_nodes {
                    *truncated = true;
                    break;
                }
                let offscreen = unsafe { child.CurrentIsOffscreen() }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if !offscreen {
                    hoisted.extend(walk_uia_folded(
                        walker,
                        &child,
                        hwnd_u64,
                        screen,
                        raw_depth + 1,
                        next_visible_depth,
                        max_visible_depth,
                        max_nodes,
                        counter,
                        truncated,
                        cache,
                        false,
                    ));
                }
                child_opt = unsafe { walker.GetNextSiblingElement(&child) }.ok();
            }
        }
        return hoisted;
    }

    *counter += 1;
    let element_id = format!("e{}", *counter);
    let enabled = unsafe { elem.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let focused = unsafe { elem.CurrentHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let r = unsafe { elem.CurrentBoundingRectangle() }.unwrap_or_default();
    let (screen_id, norm_rect, norm_center) = rect_on_screen(screen, r);

    let rid = read_runtime_id(elem);
    cache.insert(
        element_id.clone(),
        CachedElement {
            hwnd: hwnd_u64,
            runtime_id: rid,
            screen_id,
            norm_center,
        },
    );

    let mut children = Vec::new();
    if raw_depth < 24 && visible_depth < max_visible_depth {
        let mut child_opt = unsafe { walker.GetFirstChildElement(elem) }.ok();
        while let Some(child) = child_opt {
            if *counter >= max_nodes {
                *truncated = true;
                break;
            }
            let offscreen = unsafe { child.CurrentIsOffscreen() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            if !offscreen {
                children.extend(walk_uia_folded(
                    walker,
                    &child,
                    hwnd_u64,
                    screen,
                    raw_depth + 1,
                    next_visible_depth,
                    max_visible_depth,
                    max_nodes,
                    counter,
                    truncated,
                    cache,
                    false,
                ));
            }
            child_opt = unsafe { walker.GetNextSiblingElement(&child) }.ok();
        }
    }

    vec![UiaNode {
        element_id,
        control_type: ct_name.to_owned(),
        name: name.chars().take(160).collect(),
        automation_id: automation_id.chars().take(80).collect(),
        value,
        enabled,
        focused,
        rect: [r.left, r.top, r.right, r.bottom],
        norm_rect,
        norm_center,
        patterns,
        children,
    }]
}

pub(crate) async fn handle_inspect_tree(
    hwnd_opt: Option<u64>,
    max_depth: u32,
    max_nodes: usize,
    policy: Option<WindowProtection>,
    cache: Arc<UiaCache>,
) -> Result<(u64, String, i32, usize, bool, UiaNode)> {
    let depth_limit = if max_depth == 0 {
        8
    } else {
        max_depth.clamp(1, 16)
    };
    let node_limit = if max_nodes == 0 {
        160
    } else {
        max_nodes.clamp(10, 400)
    };

    crate::spawn_blocking_erased(move || {
        let _com = ComGuard::init();
        let hwnd = match hwnd_opt {
            Some(h) if h != 0 => HWND(h as isize as *mut std::ffi::c_void),
            _ => unsafe { GetForegroundWindow() },
        };
        ensure!(
            !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "目标窗口无效或无前台窗口"
        );
        if let Some(pol) = policy.as_ref()
            && window_mask::hwnd_matches_protection(hwnd, pol)
        {
            bail!("目标窗口受敏感窗口保护策略限制，拒绝检查控件树");
        }

        let is_chromium = is_chromium_window(hwnd);
        if is_chromium {
            wake_chromium_accessibility(hwnd);
        }

        let hwnd_u64 = hwnd.0 as isize as u64;
        let title = get_window_text(hwnd);
        let screens = crate::features::host::capture::screens().unwrap_or_default();
        let rect = window_bounds(hwnd);
        let (screen_id, _) = find_screen_for_rect(&screens, rect);
        let screen = screens.iter().find(|s| s.id == screen_id);

        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .context("初始化 Windows UI Automation 失败")?;
        let root_elem =
            unsafe { automation.ElementFromHandle(hwnd) }.context("读取窗口 UIA 根元素失败")?;
        let walker =
            unsafe { automation.ControlViewWalker() }.context("获取 UIA ControlViewWalker 失败")?;

        let mut counter = 0usize;
        let mut truncated = false;
        let mut next_cache = HashMap::new();
        let mut nodes = walk_uia_folded(
            &walker,
            &root_elem,
            hwnd_u64,
            screen,
            0,
            0,
            depth_limit,
            node_limit,
            &mut counter,
            &mut truncated,
            &mut next_cache,
            true,
        );

        // Retry once if Chromium hadn't materialized its AXTree yet on first wake.
        if is_chromium && counter <= 2 {
            std::thread::sleep(Duration::from_millis(180));
            counter = 0;
            truncated = false;
            next_cache.clear();
            nodes = walk_uia_folded(
                &walker,
                &root_elem,
                hwnd_u64,
                screen,
                0,
                0,
                depth_limit,
                node_limit,
                &mut counter,
                &mut truncated,
                &mut next_cache,
                true,
            );
        }

        let root = nodes
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("无法读取窗口根节点"))?;
        cache.merge_prefix('e', next_cache);
        Ok((hwnd_u64, title, screen_id, counter, truncated, root))
    })
    .await
    .context("UIA 控件树检查线程中断")?
}

fn find_element_by_runtime_id_fast(
    automation: &IUIAutomation,
    root: &IUIAutomationElement,
    target_rid: &[i32],
) -> Option<IUIAutomationElement> {
    if read_runtime_id(root) == target_rid {
        return Some(root.clone());
    }
    let true_cond = unsafe { automation.CreateTrueCondition() }.ok()?;
    let cache_req = unsafe { automation.CreateCacheRequest() }.ok()?;
    let _ = unsafe { cache_req.AddProperty(UIA_RuntimeIdPropertyId) };
    let arr =
        unsafe { root.FindAllBuildCache(TreeScope_Descendants, &true_cond, &cache_req) }.ok()?;
    let len = unsafe { arr.Length() }.ok()?.max(0) as usize;
    for i in 0..len.min(5000) {
        if let Ok(elem) = unsafe { arr.GetElement(i as i32) }
            && read_runtime_id(&elem) == target_rid
        {
            return Some(elem);
        }
    }
    None
}

fn invoke_smart_default(elem: &IUIAutomationElement) -> Result<&'static str> {
    if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_InvokePatternId) }
        && let Ok(inv) = unk.cast::<IUIAutomationInvokePattern>()
        && unsafe { inv.Invoke() }.is_ok()
    {
        return Ok("invoke");
    }
    if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_SelectionItemPatternId) }
        && let Ok(sel) = unk.cast::<IUIAutomationSelectionItemPattern>()
        && unsafe { sel.Select() }.is_ok()
    {
        return Ok("select");
    }
    if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_TogglePatternId) }
        && let Ok(tog) = unk.cast::<IUIAutomationTogglePattern>()
        && unsafe { tog.Toggle() }.is_ok()
    {
        return Ok("toggle");
    }
    if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) }
        && let Ok(leg) = unk.cast::<IUIAutomationLegacyIAccessiblePattern>()
        && unsafe { leg.DoDefaultAction() }.is_ok()
    {
        return Ok("legacy_default_action");
    }
    bail!("该控件未实现 Invoke/Select/Toggle/LegacyDefaultAction Pattern")
}

pub(crate) async fn handle_invoke(
    element_id: String,
    action: String,
    value: Option<String>,
    policy: Option<WindowProtection>,
    cache: Arc<UiaCache>,
) -> Result<serde_json::Value> {
    let entry = cache.get(&element_id).ok_or_else(|| {
        anyhow!("未找到 element_id=`{element_id}`，请先调用 ui_find_elements 或 ui_inspect_tree 获取最新控件")
    })?;

    crate::spawn_blocking_erased(move || {
        let _com = ComGuard::init();
        let hwnd = HWND(entry.hwnd as isize as *mut std::ffi::c_void);
        ensure!(
            !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "目标窗口已关闭"
        );
        if let Some(pol) = policy.as_ref()
            && window_mask::hwnd_matches_protection(hwnd, pol)
        {
            bail!("目标窗口受敏感窗口保护策略限制，拒绝操作");
        }
        ensure!(
            !entry.runtime_id.is_empty(),
            "该控件缺少 RuntimeId，请改用 norm_center 坐标点击"
        );

        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .context("初始化 Windows UI Automation 失败")?;
        let root = unsafe { automation.ElementFromHandle(hwnd) }
            .context("读取窗口 UIA 根元素失败")?;

        let elem = find_element_by_runtime_id_fast(&automation, &root, &entry.runtime_id)
            .ok_or_else(|| {
                anyhow!("控件已失效或界面已变更，请重新调用 ui_find_elements / ui_inspect_tree")
            })?;

        let executed_action: String = match action.as_str() {
            "focus" => {
                unsafe { elem.SetFocus() }.context("设置控件焦点失败")?;
                "focus".into()
            }
            "default" => invoke_smart_default(&elem)?.into(),
            "invoke" => {
                if let Ok(unk) = unsafe { elem.GetCurrentPattern(UIA_InvokePatternId) }
                    && let Ok(invoker) = unk.cast::<IUIAutomationInvokePattern>()
                {
                    unsafe { invoker.Invoke() }.context("调用 UIA Invoke 失败")?;
                    "invoke".into()
                } else if let Ok(unk) =
                    unsafe { elem.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) }
                    && let Ok(leg) = unk.cast::<IUIAutomationLegacyIAccessiblePattern>()
                {
                    unsafe { leg.DoDefaultAction() }.context("调用 Legacy DoDefaultAction 失败")?;
                    "legacy_default_action".into()
                } else {
                    bail!(
                        "该控件未实现 UIA InvokePattern，可改用 action=\"default\"/\"select\" 或直接点击 norm_center={:?} (screen_id={})",
                        entry.norm_center,
                        entry.screen_id
                    );
                }
            }
            "select" => {
                let unk = unsafe { elem.GetCurrentPattern(UIA_SelectionItemPatternId) }
                    .map_err(|_| anyhow!("该控件未实现 UIA SelectionItemPattern"))?;
                let sel: IUIAutomationSelectionItemPattern = unk.cast()?;
                unsafe { sel.Select() }.context("调用 UIA Select 失败")?;
                "select".into()
            }
            "toggle" => {
                let unk = unsafe { elem.GetCurrentPattern(UIA_TogglePatternId) }
                    .map_err(|_| anyhow!("该控件未实现 UIA TogglePattern"))?;
                let tog: IUIAutomationTogglePattern = unk.cast()?;
                unsafe { tog.Toggle() }.context("调用 UIA Toggle 失败")?;
                "toggle".into()
            }
            "expand" => {
                let unk = unsafe { elem.GetCurrentPattern(UIA_ExpandCollapsePatternId) }
                    .map_err(|_| anyhow!("该控件未实现 UIA ExpandCollapsePattern"))?;
                let exp: IUIAutomationExpandCollapsePattern = unk.cast()?;
                unsafe { exp.Expand() }.context("调用 UIA Expand 失败")?;
                "expand".into()
            }
            "collapse" => {
                let unk = unsafe { elem.GetCurrentPattern(UIA_ExpandCollapsePatternId) }
                    .map_err(|_| anyhow!("该控件未实现 UIA ExpandCollapsePattern"))?;
                let exp: IUIAutomationExpandCollapsePattern = unk.cast()?;
                unsafe { exp.Collapse() }.context("调用 UIA Collapse 失败")?;
                "collapse".into()
            }
            "scroll_into_view" => {
                let unk = unsafe { elem.GetCurrentPattern(UIA_ScrollItemPatternId) }
                    .map_err(|_| anyhow!("该控件未实现 UIA ScrollItemPattern"))?;
                let scr: IUIAutomationScrollItemPattern = unk.cast()?;
                unsafe { scr.ScrollIntoView() }.context("调用 UIA ScrollIntoView 失败")?;
                "scroll_into_view".into()
            }
            "set_value" => {
                let text = value.ok_or_else(|| anyhow!("set_value 缺少 value 参数"))?;
                let unk = unsafe { elem.GetCurrentPattern(UIA_ValuePatternId) }.map_err(|_| {
                    anyhow!("该控件未实现 UIA ValuePattern，请先 focus 再使用 input_type_text")
                })?;
                let vp: IUIAutomationValuePattern = unk.cast()?;
                let bstr = BSTR::from(text);
                unsafe { vp.SetValue(&bstr) }.context("调用 UIA SetValue 失败")?;
                "set_value".into()
            }
            other => bail!(
                "未知 UIA 动作 `{other}`（支持 default/invoke/select/toggle/expand/collapse/scroll_into_view/set_value/focus）"
            ),
        };

        Ok(serde_json::json!({
            "ok": true,
            "element_id": element_id,
            "action": executed_action,
            "screen_id": entry.screen_id,
            "norm_center": entry.norm_center,
        }))
    })
    .await
    .context("UIA 控件操作线程中断")?
}
