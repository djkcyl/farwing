//! Remote Assistance sensitive-window geometry tracker, Z-Order visibility math,
//! and input/clipboard hit-testing (zero DLL injection, pure Win32 + DWM + DXGI).

use crate::features::host::assist::WindowProtection;
use crate::platform::windows::host_service::process;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::System::DataExchange::GetClipboardOwner;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetLayeredWindowAttributes, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, LWA_ALPHA, LWA_COLORKEY,
    WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_SYSMENU, WS_THICKFRAME, WindowFromPoint,
};
use windows::core::BOOL;

pub(crate) const MAX_MASK_RECTS: usize = 32;
const MOTION_LEAD_CAP_PX: i32 = 12;
const MOTION_MAX_BRIDGE_PX: i32 = 240;
const MOTION_HOLD: Duration = Duration::from_millis(80);
const OCCLUDER_INSET_PX: i32 = 1;
const PID_CACHE_TTL: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub(crate) const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub(crate) fn area(self) -> i64 {
        if self.is_empty() {
            0
        } else {
            i64::from(self.right - self.left) * i64::from(self.bottom - self.top)
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Option<Self> {
        let r = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (!r.is_empty()).then_some(r)
    }

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    pub(crate) fn inset(self, px: i32) -> Option<Self> {
        let r = Self {
            left: self.left.saturating_add(px),
            top: self.top.saturating_add(px),
            right: self.right.saturating_sub(px),
            bottom: self.bottom.saturating_sub(px),
        };
        (!r.is_empty()).then_some(r)
    }
}

/// Computes a tight anti-leak mask rect for a moving window:
/// - Stationary: exact `bounds` (0px spillover).
/// - Smooth drag/resize: `bounds ∪ prev` plus at most `MOTION_LEAD_CAP_PX` only on moving edges.
/// - Large snap/maximize jump (> `MOTION_MAX_BRIDGE_PX`): exact `bounds` (no giant bridge rect).
pub(crate) fn motion_padded_rect(bounds: RectI, prev: Option<RectI>) -> RectI {
    let Some(p) = prev else {
        return bounds;
    };
    if p == bounds {
        return bounds;
    }
    let max_jump = (bounds.left - p.left)
        .abs()
        .max((bounds.top - p.top).abs())
        .max((bounds.right - p.right).abs())
        .max((bounds.bottom - p.bottom).abs());
    if max_jump > MOTION_MAX_BRIDGE_PX {
        return bounds;
    }
    let dl = (p.left - bounds.left).max(0).min(MOTION_LEAD_CAP_PX);
    let dt = (p.top - bounds.top).max(0).min(MOTION_LEAD_CAP_PX);
    let dr = (bounds.right - p.right).max(0).min(MOTION_LEAD_CAP_PX);
    let db = (bounds.bottom - p.bottom).max(0).min(MOTION_LEAD_CAP_PX);
    let u = bounds.union(p);
    RectI::new(
        u.left.saturating_sub(dl),
        u.top.saturating_sub(dt),
        u.right.saturating_add(dr),
        u.bottom.saturating_add(db),
    )
}

/// Computes `subject \ occluder` as up to 4 non-overlapping rectangles.
pub(crate) fn subtract_rect(subject: RectI, occluder: RectI, out: &mut Vec<RectI>) {
    let Some(cut) = subject.intersect(occluder) else {
        out.push(subject);
        return;
    };
    // Top strip
    if cut.top > subject.top {
        out.push(RectI::new(
            subject.left,
            subject.top,
            subject.right,
            cut.top,
        ));
    }
    // Bottom strip
    if cut.bottom < subject.bottom {
        out.push(RectI::new(
            subject.left,
            cut.bottom,
            subject.right,
            subject.bottom,
        ));
    }
    // Left middle strip
    if cut.left > subject.left {
        out.push(RectI::new(subject.left, cut.top, cut.left, cut.bottom));
    }
    // Right middle strip
    if cut.right < subject.right {
        out.push(RectI::new(cut.right, cut.top, subject.right, cut.bottom));
    }
}

/// Computes `subject \ union(occluders)` preserving all uncovered visible sub-regions.
pub(crate) fn subtract_occluders(subject: RectI, occluders: &[RectI]) -> Vec<RectI> {
    if subject.is_empty() {
        return Vec::new();
    }
    let mut current = vec![subject];
    let mut next = Vec::new();
    for &occ in occluders {
        if current.is_empty() {
            break;
        }
        next.clear();
        for piece in &current {
            subtract_rect(*piece, occ, &mut next);
        }
        std::mem::swap(&mut current, &mut next);
        // Prevent pathological fragmentation while staying strictly fail-closed (never dropping pixels).
        if current.len() > MAX_MASK_RECTS * 2 {
            cap_and_merge_rects(&mut current, MAX_MASK_RECTS);
        }
    }
    current
}

/// Fail-closed cap: if `rects.len() > limit`, greedily merges the pair with the smallest
/// bounding-box area overhead so no protected pixel is ever uncovered.
pub(crate) fn cap_and_merge_rects(rects: &mut Vec<RectI>, limit: usize) {
    let limit = limit.max(1);
    while rects.len() > limit {
        let mut best_pair = (0usize, 1usize);
        let mut best_waste = i64::MAX;
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let merged = rects[i].union(rects[j]);
                let waste = merged.area() - rects[i].area() - rects[j].area();
                if waste < best_waste {
                    best_waste = waste;
                    best_pair = (i, j);
                }
            }
        }
        let (i, j) = best_pair;
        let merged = rects[i].union(rects[j]);
        rects[i] = merged;
        rects.swap_remove(j);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MaskPayload {
    pub style: u32,
    pub desktop_size: (u32, u32),
    /// Visible masked rects in screen-local pixel coordinates, paired with `hovered_index`
    /// so hovering onto/off a masked rect triggers an immediate GPU redraw on static desktops.
    pub pixel_rects: Vec<RectI>,
    pub hovered_index: Option<u32>,
}

impl MaskPayload {
    pub(crate) fn normalized_rects(&self) -> Vec<[f32; 4]> {
        let w = self.desktop_size.0.max(1) as f32;
        let h = self.desktop_size.1.max(1) as f32;
        self.pixel_rects
            .iter()
            .take(MAX_MASK_RECTS)
            .map(|r| {
                [
                    (r.left as f32 / w).clamp(0.0, 1.0),
                    (r.top as f32 / h).clamp(0.0, 1.0),
                    (r.right as f32 / w).clamp(0.0, 1.0),
                    (r.bottom as f32 / h).clamp(0.0, 1.0),
                ]
            })
            .collect()
    }
}

pub(crate) const SUPPORTED: bool = true;

#[derive(Clone, Debug)]
pub(crate) struct RunningWindow {
    pub process_name: String,
    pub title: String,
}

#[derive(Default)]
pub(crate) struct Tracker {
    pid_cache: HashMap<u32, (Instant, Option<(String, String)>)>,
    last_rects: HashMap<isize, (RectI, Instant)>,
    motion_trails: HashMap<isize, (RectI, Instant)>,
    last_prune: Option<Instant>,
}

impl Tracker {
    fn resolve_process(&mut self, pid: u32, now: Instant) -> Option<(String, String)> {
        if pid == 0 {
            return None;
        }
        if let Some((at, cached)) = self.pid_cache.get(&pid) {
            if now.saturating_duration_since(*at) < PID_CACHE_TTL {
                return cached.clone();
            }
        }
        let resolved = query_process_identity(pid);
        self.pid_cache.insert(pid, (now, resolved.clone()));
        resolved
    }

    fn prune(&mut self, now: Instant) {
        if self
            .last_prune
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(3))
        {
            return;
        }
        self.last_prune = Some(now);
        self.pid_cache
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < Duration::from_secs(5));
        self.last_rects
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < Duration::from_secs(5));
        self.motion_trails.retain(|_, (_, until)| *until > now);
    }
}

fn query_process_identity(pid: u32) -> Option<(String, String)> {
    let path = process::image(pid).ok()?;
    let full = path.to_string_lossy().to_ascii_lowercase();
    let file = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    Some((full, file))
}

fn matches_policy(full_path: &str, file_name: &str, policy: &WindowProtection) -> bool {
    policy.processes.iter().any(|p| {
        let needle = p.process_name.as_str();
        if needle.contains('\\') || needle.contains('/') {
            full_path.eq_ignore_ascii_case(needle)
        } else {
            file_name.eq_ignore_ascii_case(needle)
        }
    })
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

fn is_shadow_class(class: &str) -> bool {
    class.to_ascii_lowercase().contains("shadow")
}

fn is_xaml_island_class(class: &str) -> bool {
    class == "XamlExplorerHostIslandWindow" || class.starts_with("XamlExplorerHostIslandWindow_")
}

fn is_non_occluding_shell_class(class: &str) -> bool {
    is_xaml_island_class(class)
        || matches!(
            class,
            "TaskListThumbnailWnd"
                | "MultitaskingViewFrame"
                | "LivePreview"
                | "Progman"
                | "WorkerW"
                | "Windows.UI.Core.CoreWindow"
                | "EdgeUiInputTopWndClass"
        )
}

fn is_system_preview_window(
    hwnd: HWND,
    class: &str,
    bounds: Option<RectI>,
    screen_rect: Option<RectI>,
) -> bool {
    if matches!(class, "TaskListThumbnailWnd" | "MultitaskingViewFrame") {
        return true;
    }
    if is_xaml_island_class(class) {
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex & WS_EX_TRANSPARENT.0) != 0 {
            return false;
        }
        let title = window_title(hwnd);
        if matches!(
            title.trim(),
            "任务切换" | "Task Switching" | "任务视图" | "Task View"
        ) {
            return true;
        }
        // On Win11 24H2+, taskbar thumbnails may be hosted in a compact XamlExplorerHostIslandWindow_WASDK.
        // Only mask it directly when its bounds are compact (never a full-screen transparent XAML canvas).
        if let (Some(b), Some(s)) = (bounds, screen_rect) {
            let bw = b.right - b.left;
            let bh = b.bottom - b.top;
            let sw = (s.right - s.left).max(1);
            let sh = (s.bottom - s.top).max(1);
            if bw > 0 && bh > 0 && bw <= (sw * 9) / 10 && bh <= sh / 2 {
                return true;
            }
        }
        return title.trim().is_empty() && unsafe { GetForegroundWindow() == hwnd };
    }
    false
}

/// Filters out decorative drop-shadow, click-through overlay, and zero-alpha ghost
/// helper windows spawned by protected processes (e.g. WeChat/QQ/MuMu ShadowWnd)
/// so they do not spill outside the real application window onto neighbors.
fn should_mask_direct_window(hwnd: HWND, class: &str) -> bool {
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex & WS_EX_TRANSPARENT.0) != 0 {
        return false;
    }
    if is_shadow_class(class) {
        return false;
    }
    if (ex & WS_EX_LAYERED.0) != 0 {
        let mut key = COLORREF(0);
        let mut alpha = 255u8;
        let mut flags = Default::default();
        if unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
        }
        .is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
            && alpha < 12
        {
            return false;
        }
    }
    true
}

fn window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr.is_ok() && cloaked != 0
}

fn window_bounds(hwnd: HWND) -> Option<RectI> {
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !ok && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    let r = RectI::new(rect.left, rect.top, rect.right, rect.bottom);
    (!r.is_empty()).then_some(r)
}

fn can_noredirection_occlude(style: u32, ex: u32) -> bool {
    if (ex & WS_EX_TOOLWINDOW.0) != 0 {
        return false;
    }
    (style & (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0)) != 0
}

fn is_opaque_occluder(hwnd: HWND, class: &str) -> bool {
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex & WS_EX_TRANSPARENT.0) != 0 || (ex & WS_EX_NOACTIVATE.0) != 0 {
        return false;
    }
    if is_shadow_class(class) || is_non_occluding_shell_class(class) {
        return false;
    }
    // DirectComposition / WinUI / XAML windows (`WS_EX_NOREDIRECTIONBITMAP`) have no GDI
    // redirection bitmap and frequently span the entire monitor as transparent canvases
    // (e.g. Win11 `XamlExplorerHostIslandWindow_WASDK` during taskbar hover). Only allow
    // genuine interactive top-level application windows to occlude protected regions.
    if (ex & WS_EX_NOREDIRECTIONBITMAP.0) != 0 {
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        if !can_noredirection_occlude(style, ex) {
            return false;
        }
    }
    if (ex & WS_EX_LAYERED.0) != 0 {
        let mut key = COLORREF(0);
        let mut alpha = 255u8;
        let mut flags = Default::default();
        if unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
        }
        .is_ok()
        {
            if (flags.0 & LWA_COLORKEY.0) != 0 || ((flags.0 & LWA_ALPHA.0) != 0 && alpha < 245) {
                return false;
            }
            return true;
        }
        // Per-pixel layered / DirectComposition window (e.g. Electron, Chromium, WinUI 3,
        // Steam, Qt): treat as opaque only when it is a genuine interactive top-level window
        // (not a floating tool overlay / OSD / shadow host).
        if (ex & WS_EX_TOOLWINDOW.0) != 0 {
            return false;
        }
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let has_chrome = (style & (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0)) != 0;
        return has_chrome || unsafe { GetWindowTextLengthW(hwnd) } > 0;
    }
    true
}

struct EnumEntry {
    hwnd: HWND,
    pid: u32,
    visible: bool,
    iconic: bool,
    cloaked: bool,
}

unsafe extern "system" fn collect_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let entries = unsafe { &mut *(lparam.0 as *mut Vec<EnumEntry>) };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let iconic = visible && unsafe { IsIconic(hwnd) }.as_bool();
    let cloaked = visible && !iconic && window_cloaked(hwnd);
    entries.push(EnumEntry {
        hwnd,
        pid,
        visible,
        iconic,
        cloaked,
    });
    BOOL(1)
}

/// Computes the visible masked rectangles on `screen` for the active window protection policy.
/// Returns `None` if no protected region is visible on this screen.
pub(crate) fn compute_screen_mask(
    screen_left: i32,
    screen_top: i32,
    screen_width: u32,
    screen_height: u32,
    policy: &WindowProtection,
    tracker: &mut Tracker,
    cursor_pos: Option<(i32, i32)>,
) -> Option<MaskPayload> {
    if !policy.active() || screen_width == 0 || screen_height == 0 {
        return None;
    }
    let now = Instant::now();
    tracker.prune(now);

    let mut entries: Vec<EnumEntry> = Vec::with_capacity(128);
    unsafe {
        let _ = EnumWindows(
            Some(collect_windows),
            LPARAM(&mut entries as *mut Vec<EnumEntry> as isize),
        );
    }

    let screen_rect = RectI::new(
        screen_left,
        screen_top,
        screen_left.saturating_add(screen_width as i32),
        screen_top.saturating_add(screen_height as i32),
    );

    // First pass: check whether ANY protected process currently has a window (even minimized/on another screen)
    // so system taskbar/Alt+Tab previews are masked when `mask_system_previews` is enabled.
    let mut resolved: Vec<Option<(String, String)>> = Vec::with_capacity(entries.len());
    let mut any_protected_running = false;
    for entry in &entries {
        let id = tracker.resolve_process(entry.pid, now);
        if let Some((full, file)) = &id {
            if matches_policy(full, file, policy) {
                any_protected_running = true;
            }
        }
        resolved.push(id);
    }
    if !any_protected_running {
        return None;
    }

    let mut occluders: Vec<RectI> = Vec::with_capacity(32);
    let mut visible_masks: Vec<RectI> = Vec::new();

    // Second pass: walk strictly top-to-bottom Z-Order.
    for (entry, id) in entries.iter().zip(resolved.iter()) {
        if !entry.visible || entry.iconic || entry.cloaked {
            continue;
        }
        let Some((full, file)) = id else {
            continue;
        };
        let Some(bounds) = window_bounds(entry.hwnd) else {
            continue;
        };
        let class = window_class_name(entry.hwnd);
        let matches_proc = matches_policy(full, file, policy);
        let is_direct = matches_proc && should_mask_direct_window(entry.hwnd, &class);
        let is_preview = !matches_proc
            && policy.mask_system_previews
            && file == "explorer.exe"
            && is_system_preview_window(entry.hwnd, &class, Some(bounds), Some(screen_rect));

        if is_direct || is_preview {
            let key = entry.hwnd.0 as isize;
            let prev = tracker
                .last_rects
                .insert(key, (bounds, now))
                .map(|(r, _)| r);
            if let Some(prev_rect) = prev {
                if prev_rect != bounds {
                    tracker
                        .motion_trails
                        .insert(key, (prev_rect, now + MOTION_HOLD));
                }
            }
            let active_prev = tracker
                .motion_trails
                .get(&key)
                .filter(|(_, until)| *until > now)
                .map(|(prev_rect, _)| *prev_rect);
            let padded = motion_padded_rect(bounds, active_prev);
            if let Some(clipped) = padded.intersect(screen_rect) {
                let uncovered = subtract_occluders(clipped, &occluders);
                for rect in uncovered {
                    // Convert desktop coordinates to screen-local pixel coordinates.
                    visible_masks.push(RectI::new(
                        rect.left - screen_left,
                        rect.top - screen_top,
                        rect.right - screen_left,
                        rect.bottom - screen_top,
                    ));
                }
            }
        } else if !matches_proc && is_opaque_occluder(entry.hwnd, &class) {
            if let Some(clipped) = bounds.intersect(screen_rect) {
                if let Some(tight) = clipped.inset(OCCLUDER_INSET_PX) {
                    occluders.push(tight);
                }
            }
        }
    }

    if visible_masks.is_empty() {
        return None;
    }
    cap_and_merge_rects(&mut visible_masks, MAX_MASK_RECTS);
    let hovered_index = cursor_pos.and_then(|(cx, cy)| {
        let lx = cx.saturating_sub(screen_left);
        let ly = cy.saturating_sub(screen_top);
        if lx < 0 || ly < 0 || lx >= screen_width as i32 || ly >= screen_height as i32 {
            return None;
        }
        visible_masks
            .iter()
            .position(|r| lx >= r.left && lx < r.right && ly >= r.top && ly < r.bottom)
            .map(|i| i as u32)
    });
    Some(MaskPayload {
        style: policy.style.code(),
        desktop_size: (screen_width, screen_height),
        pixel_rects: visible_masks,
        hovered_index,
    })
}

pub(crate) fn hwnd_matches_protection(hwnd: HWND, policy: &WindowProtection) -> bool {
    if hwnd.0.is_null() || !policy.active() {
        return false;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let target = if !root.0.is_null() { root } else { hwnd };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut pid));
    }
    let Some((full, file)) = query_process_identity(pid) else {
        return false;
    };
    if matches_policy(&full, &file, policy) {
        return true;
    }
    policy.mask_system_previews
        && file == "explorer.exe"
        && is_system_preview_window(target, &window_class_name(target), None, None)
}

/// Returns true if desktop screen coordinate `(x, y)` hits a protected window (or system preview).
pub(crate) fn is_point_protected(x: i32, y: i32, policy: &WindowProtection) -> bool {
    if !policy.active() {
        return false;
    }
    let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
    hwnd_matches_protection(hwnd, policy)
}

/// Returns true if the current foreground window belongs to a protected process.
pub(crate) fn is_foreground_protected(policy: &WindowProtection) -> bool {
    if !policy.active() {
        return false;
    }
    let hwnd = unsafe { GetForegroundWindow() };
    hwnd_matches_protection(hwnd, policy)
}

/// Returns true if the local clipboard owner or foreground window belongs to a protected process.
pub(crate) fn is_clipboard_source_protected(policy: &WindowProtection) -> bool {
    if !policy.active() {
        return false;
    }
    let owner = unsafe { GetClipboardOwner() }.unwrap_or(HWND(std::ptr::null_mut()));
    if hwnd_matches_protection(owner, policy) {
        return true;
    }
    is_foreground_protected(policy)
}

/// Enumerates currently visible user desktop windows grouped by process for the Remote Assistance UI picker.
pub(crate) fn enumerate_running_windows() -> Vec<RunningWindow> {
    let mut entries: Vec<EnumEntry> = Vec::with_capacity(128);
    unsafe {
        let _ = EnumWindows(
            Some(collect_windows),
            LPARAM(&mut entries as *mut Vec<EnumEntry> as isize),
        );
    }
    let own_pid = std::process::id();
    let mut by_proc: HashMap<String, RunningWindow> = HashMap::new();

    for entry in entries {
        if !entry.visible || entry.cloaked || entry.pid == 0 || entry.pid == own_pid {
            continue;
        }
        let ex = unsafe { GetWindowLongW(entry.hwnd, GWL_EXSTYLE) } as u32;
        if (ex & WS_EX_TOOLWINDOW.0) != 0 {
            continue;
        }
        let title_len = unsafe { GetWindowTextLengthW(entry.hwnd) };
        if title_len <= 0 {
            continue;
        }
        let mut buf = vec![0u16; (title_len as usize) + 1];
        let copied = unsafe { GetWindowTextW(entry.hwnd, &mut buf) };
        if copied <= 0 {
            continue;
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize])
            .trim()
            .to_owned();
        if title.is_empty() {
            continue;
        }
        let class = window_class_name(entry.hwnd);
        if matches!(
            class.as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Windows.UI.Core.CoreWindow"
        ) {
            continue;
        }
        let Some((_, file_name)) = query_process_identity(entry.pid) else {
            continue;
        };
        if matches!(
            file_name.as_str(),
            "openuuyc.exe" | "textinputhost.exe" | "shellexperiencehost.exe" | "searchhost.exe"
        ) {
            continue;
        }
        by_proc
            .entry(file_name.clone())
            .and_modify(|existing| {
                if title.len() > existing.title.len() {
                    existing.title = title.clone();
                }
            })
            .or_insert(RunningWindow {
                process_name: file_name,
                title,
            });
    }

    let mut list: Vec<RunningWindow> = by_proc.into_values().collect();
    list.sort_by(|a, b| a.process_name.cmp(&b.process_name));
    list
}
