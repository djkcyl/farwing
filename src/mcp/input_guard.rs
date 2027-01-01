//! Cross-platform remote input guard for MCP:
//! - Human-friendly key name -> Windows VK mapping (translated to macOS/Linux by `KeyboardKey`).
//! - Held-key & held-button ledger that guarantees full release on error, cancel,
//!   user GUI takeover, or disconnect (never leaves remote keys stuck).
//! - Normalized [0, 1] and logical-pixel coordinate resolution bound to explicit `screen_id`.
//! - Smart Unicode text typing (ASCII keystrokes, or clipboard-paste fallback for CJK/Unicode).
//! - GUI supervision gate: lets the human user pause/takeover MCP input and resume seamlessly.

use crate::features::remote_input::{MouseMode, TouchPoint};
use crate::features::stream_control::StreamControlHandle;
use anyhow::{Result, bail, ensure};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Dedicated owner token for MCP remote input on `RemoteInput`.
pub const MCP_INPUT_OWNER: u64 = 0x4D43_505F_494E_5055; // "MCP_INPU"

/// Tracks GUI supervision state per device (paused by user takeover vs active).
#[derive(Clone, Debug)]
pub struct SupervisionStatus {
    pub device_id: String,
    pub alias: String,
    pub is_assistance: bool,
    pub assist_connect_id: Option<String>,
    pub paused_by_user: bool,
    pub started_at: std::time::Instant,
    pub last_activity: std::time::Instant,
    pub active_client_count: usize,
}

#[derive(Default)]
struct SupervisionRegistry {
    devices: HashMap<String, SupervisionStatus>,
    abort_callbacks: HashMap<String, Vec<Arc<dyn Fn() + Send + Sync>>>,
    show_viewer_requests: Vec<String>,
    close_viewer_requests: Vec<String>,
    viewer_cancels: HashMap<String, Vec<(u64, tokio_util::sync::CancellationToken)>>,
    next_viewer_cancel_id: u64,
}

fn supervision() -> &'static Mutex<SupervisionRegistry> {
    static REG: OnceLock<Mutex<SupervisionRegistry>> = OnceLock::new();
    REG.get_or_init(Mutex::default)
}

pub fn register_mcp_device_activity(
    device_id: &str,
    alias: &str,
    is_assistance: bool,
    assist_connect_id: Option<String>,
    on_abort: Arc<dyn Fn() + Send + Sync>,
) {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    reg.devices
        .entry(device_id.to_owned())
        .and_modify(|s| {
            s.alias = alias.to_owned();
            s.is_assistance = is_assistance;
            s.assist_connect_id = assist_connect_id.clone();
            s.last_activity = now;
            s.active_client_count = s.active_client_count.saturating_add(1);
        })
        .or_insert(SupervisionStatus {
            device_id: device_id.to_owned(),
            alias: alias.to_owned(),
            is_assistance,
            assist_connect_id,
            paused_by_user: false,
            started_at: now,
            last_activity: now,
            active_client_count: 1,
        });
    reg.abort_callbacks
        .entry(device_id.to_owned())
        .or_default()
        .push(on_abort);
}

pub fn touch_mcp_device_activity(device_id: &str) {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = reg.devices.get_mut(device_id) {
        s.last_activity = std::time::Instant::now();
    }
}

pub fn unregister_mcp_device_activity(device_id: &str) {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    reg.devices.remove(device_id);
    reg.abort_callbacks.remove(device_id);
}

pub fn is_paused_by_user(device_id: &str) -> bool {
    supervision()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .devices
        .get(device_id)
        .is_some_and(|s| s.paused_by_user)
}

pub fn set_paused_by_user(device_id: &str, paused: bool) {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = reg.devices.get_mut(device_id) {
        s.paused_by_user = paused;
    }
}

pub fn active_supervised_devices() -> Vec<SupervisionStatus> {
    supervision()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .devices
        .values()
        .cloned()
        .collect()
}

/// Trigger emergency stop for a specific device (or all devices if `device_id` is None).
pub fn abort_mcp_control(device_id: Option<&str>) {
    let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> = {
        let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
        match device_id {
            Some(id) => {
                reg.devices.remove(id);
                reg.abort_callbacks.remove(id).unwrap_or_default()
            }
            None => {
                reg.devices.clear();
                reg.abort_callbacks.drain().flat_map(|(_, v)| v).collect()
            }
        }
    };
    for cb in callbacks {
        cb();
    }
}

/// Queue a request for the Control Center GUI to open/focus the viewer window for `device_id`.
pub fn request_gui_show_viewer(device_id: &str) {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    reg.close_viewer_requests.retain(|id| id != device_id);
    if !reg.show_viewer_requests.iter().any(|id| id == device_id) {
        reg.show_viewer_requests.push(device_id.to_owned());
    }
}

pub fn take_gui_show_viewer_requests() -> Vec<String> {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut reg.show_viewer_requests)
}

/// RAII guard unregistering a GUI viewer's cancellation token when the viewer closes or switches devices.
pub struct GuiViewerCancelGuard {
    device_id: String,
    token_id: u64,
}

impl Drop for GuiViewerCancelGuard {
    fn drop(&mut self) {
        let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = reg.viewer_cancels.get_mut(&self.device_id) {
            list.retain(|(id, _)| *id != self.token_id);
            if list.is_empty() {
                reg.viewer_cancels.remove(&self.device_id);
            }
        }
    }
}

/// Register the active GUI viewer window's cancellation token for `device_id` so MCP
/// `session_close(close_gui=true)` can close it cleanly even when Control Center is hidden in tray.
pub fn register_gui_viewer_cancel(
    device_id: &str,
    cancel: tokio_util::sync::CancellationToken,
) -> GuiViewerCancelGuard {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    reg.next_viewer_cancel_id = reg.next_viewer_cancel_id.wrapping_add(1);
    let token_id = reg.next_viewer_cancel_id;
    reg.viewer_cancels
        .entry(device_id.to_owned())
        .or_default()
        .push((token_id, cancel));
    GuiViewerCancelGuard {
        device_id: device_id.to_owned(),
        token_id,
    }
}

/// Request closing any open or opening Control Center GUI viewer window for `device_id`.
pub fn request_gui_close_viewer(device_id: &str) {
    let tokens: Vec<tokio_util::sync::CancellationToken> = {
        let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
        reg.show_viewer_requests.retain(|id| id != device_id);
        if !reg.close_viewer_requests.iter().any(|id| id == device_id) {
            reg.close_viewer_requests.push(device_id.to_owned());
        }
        reg.viewer_cancels
            .get(device_id)
            .map(|list| list.iter().map(|(_, t)| t.clone()).collect())
            .unwrap_or_default()
    };
    for token in tokens {
        token.cancel();
    }
}

pub fn take_gui_close_viewer_requests() -> Vec<String> {
    let mut reg = supervision().lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut reg.close_viewer_requests)
}

/// Per-session held-input ledger so MCP never leaks stuck keys or buttons.
#[derive(Default)]
pub struct HeldInputLedger {
    keys: Mutex<BTreeSet<u16>>,
    buttons: Mutex<BTreeSet<u32>>,
}

impl HeldInputLedger {
    pub fn ensure_control_active(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        relative: bool,
    ) -> Result<()> {
        ensure!(
            !is_paused_by_user(device_id),
            "PAUSED_BY_USER: 用户已在控制中心接管该设备的键鼠控制，请等待用户交还控制权"
        );
        let target_mode = if relative {
            MouseMode::Remote
        } else {
            MouseMode::Local
        };
        let mouse = control.mouse();
        if mouse.mode() != target_mode || mouse.relative_mode() != relative {
            control.set_mouse_mode(target_mode)?;
            let generation = mouse.activation_generation();
            mouse.confirm_neutral(generation);
            mouse.set_relative_mode(relative);
        } else if mouse.waiting_for_neutral() {
            let generation = mouse.activation_generation();
            mouse.confirm_neutral(generation);
        }
        Ok(())
    }

    pub fn mouse_move_abs(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        screen_id: i32,
        norm_x: f64,
        norm_y: f64,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, false)?;
        let x = norm_x.clamp(0.0, 0.999_999);
        let y = norm_y.clamp(0.0, 0.999_999);
        control.mouse().absolute(MCP_INPUT_OWNER, screen_id, x, y);
        Ok(())
    }

    pub fn mouse_move_rel(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        dx: i32,
        dy: i32,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, true)?;
        control.mouse().relative(MCP_INPUT_OWNER, dx, dy);
        Ok(())
    }

    pub fn mouse_button(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        button_code: u32,
        down: bool,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, false)?;
        control.mouse().button(MCP_INPUT_OWNER, button_code, down);
        let mut held = self.buttons.lock().unwrap_or_else(|e| e.into_inner());
        if down {
            held.insert(button_code);
        } else {
            held.remove(&button_code);
        }
        Ok(())
    }

    pub fn mouse_wheel(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        delta: i32,
        horizontal: bool,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, false)?;
        control.mouse().wheel(MCP_INPUT_OWNER, delta, horizontal);
        Ok(())
    }

    pub fn key_edge(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        vk: u16,
        down: bool,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, false)?;
        let accepted = control.mouse().key(MCP_INPUT_OWNER, vk, down, None);
        if accepted {
            let mut held = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            if down {
                held.insert(vk);
            } else {
                held.remove(&vk);
            }
        } else if down {
            bail!("远端当前拒绝按键注入（VK 0x{vk:02X}），请确认控制连接已就绪");
        }
        Ok(())
    }

    pub(crate) fn touch(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        kind: u8,
        points: Vec<TouchPoint>,
    ) -> Result<()> {
        self.ensure_control_active(device_id, control, false)?;
        ensure!(
            control.mouse().touch_frame(MCP_INPUT_OWNER, kind, points),
            "触摸事件未被接受（请确认坐标在 0..=1 范围内且控制通道就绪）"
        );
        Ok(())
    }

    pub async fn click(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        screen_id: i32,
        norm_x: f64,
        norm_y: f64,
        button_code: u32,
        count: u8,
    ) -> Result<()> {
        self.mouse_move_abs(device_id, control, screen_id, norm_x, norm_y)?;
        tokio::time::sleep(Duration::from_millis(18)).await;
        for i in 0..count.clamp(1, 3) {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(45)).await;
            }
            self.mouse_button(device_id, control, button_code, true)?;
            tokio::time::sleep(Duration::from_millis(24)).await;
            self.mouse_button(device_id, control, button_code, false)?;
        }
        Ok(())
    }

    pub async fn drag(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        screen_id: i32,
        from: (f64, f64),
        to: (f64, f64),
        button_code: u32,
        steps: u8,
        duration_ms: u64,
    ) -> Result<()> {
        let steps = steps.clamp(2, 60) as usize;
        let step_delay = Duration::from_millis((duration_ms.clamp(40, 5000)) / steps as u64);
        self.mouse_move_abs(device_id, control, screen_id, from.0, from.1)?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.mouse_button(device_id, control, button_code, true)?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        let result = async {
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let x = from.0 + (to.0 - from.0) * t;
                let y = from.1 + (to.1 - from.1) * t;
                self.mouse_move_abs(device_id, control, screen_id, x, y)?;
                tokio::time::sleep(step_delay).await;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let _ = self.mouse_button(device_id, control, button_code, false);
        result
    }

    pub async fn press_combo(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        keys: &[u16],
    ) -> Result<()> {
        ensure!(!keys.is_empty(), "组合键不能为空");
        // Special-case Ctrl+Alt+Del on Windows target via official secure command
        if keys.len() == 3
            && keys.iter().any(|k| matches!(k, 0x11 | 0xA2 | 0xA3))
            && keys.iter().any(|k| matches!(k, 0x12 | 0xA4 | 0xA5))
            && keys.contains(&0x2E)
            && control.mouse().supports_ctrl_alt_del()
        {
            self.ensure_control_active(device_id, control, false)?;
            return control.mouse().send_ctrl_alt_del(MCP_INPUT_OWNER);
        }
        let mut pressed = Vec::with_capacity(keys.len());
        let res = async {
            for &vk in keys {
                self.key_edge(device_id, control, vk, true)?;
                pressed.push(vk);
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        for &vk in pressed.iter().rev() {
            let _ = self.key_edge(device_id, control, vk, false);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        res
    }

    /// Type arbitrary UTF-8 text. Uses direct keystrokes for pure printable ASCII
    /// and falls back to clipboard + paste for Unicode/CJK text.
    pub async fn type_text(
        &self,
        device_id: &str,
        control: &StreamControlHandle,
        text: &str,
        prefer_clipboard: bool,
        remote_platform: i32,
    ) -> Result<&'static str> {
        ensure!(!text.is_empty(), "输入文本不能为空");
        let is_pure_ascii = text
            .chars()
            .all(|c| c == '\n' || c == '\t' || (' '..='~').contains(&c));

        if !prefer_clipboard && is_pure_ascii && text.len() <= 256 {
            for ch in text.chars() {
                if let Some((vk, need_shift)) = ascii_char_to_vk(ch) {
                    if need_shift {
                        self.press_combo(device_id, control, &[0xA0, vk]).await?;
                    } else {
                        self.press_combo(device_id, control, &[vk]).await?;
                    }
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
            }
            return Ok("keystrokes");
        }

        // Clipboard-assisted paste (handles Chinese/Unicode and long blocks reliably).
        ensure!(
            control.snapshot().clipboard_supported,
            "文本包含非 ASCII 字符或过长，但对端未开启剪贴板支持"
        );
        self.ensure_control_active(device_id, control, false)?;
        let _ = control.set_clipboard_enabled(true);
        set_local_clipboard_text(text)?;
        tokio::time::sleep(Duration::from_millis(120)).await;
        // macOS uses Cmd+V (VK_LWIN=0x5B -> Mac Command), Windows/Linux uses Ctrl+V (0xA2).
        let mod_vk = if remote_platform == 4 { 0x5B } else { 0xA2 };
        self.press_combo(device_id, control, &[mod_vk, 0x56])
            .await?;
        Ok("clipboard_paste")
    }

    /// Release every key/button held by MCP immediately.
    pub fn release_all(&self, control: &StreamControlHandle) {
        let keys: Vec<u16> = {
            let mut k = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *k).into_iter().collect()
        };
        let buttons: Vec<u32> = {
            let mut b = self.buttons.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *b).into_iter().collect()
        };
        for vk in keys {
            control.mouse().key(MCP_INPUT_OWNER, vk, false, None);
        }
        for btn in buttons {
            control.mouse().button(MCP_INPUT_OWNER, btn, false);
        }
        control.mouse().cancel_touch(MCP_INPUT_OWNER);
    }
}

pub fn parse_mouse_button(name: &str) -> Result<u32> {
    match name.to_ascii_lowercase().as_str() {
        "left" | "lmb" | "1" => Ok(1),
        "right" | "rmb" | "2" => Ok(2),
        "middle" | "mmb" | "3" => Ok(16),
        "x1" | "back" | "4" => Ok(32),
        "x2" | "forward" | "5" => Ok(64),
        other => bail!("未知鼠标按键 `{other}`，可选 left / right / middle / x1 / x2"),
    }
}

/// Resolve either normalized `[0, 1]` or pixel coordinates against the target screen.
pub fn resolve_screen_coords(
    control: &StreamControlHandle,
    screen_id: Option<i32>,
    x: f64,
    y: f64,
    coord_mode: &str,
) -> Result<(i32, f64, f64)> {
    let snap = control.snapshot();
    let screen = match screen_id {
        Some(id) => snap
            .screens
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("找不到屏幕 ID {id}"))?,
        None => snap
            .screens
            .iter()
            .find(|s| s.primary)
            .or_else(|| snap.screens.first())
            .ok_or_else(|| anyhow::anyhow!("尚未收到远端屏幕列表"))?,
    };
    let (nx, ny) = match coord_mode {
        "normalized" => {
            ensure!(
                (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y),
                "归一化坐标必须在 0.0..=1.0 之间"
            );
            (x, y)
        }
        "pixels" => {
            let w = screen.width.max(1) as f64;
            let h = screen.height.max(1) as f64;
            ((x / w).clamp(0.0, 0.999_999), (y / h).clamp(0.0, 0.999_999))
        }
        other => bail!("未知坐标模式 `{other}`，可选 normalized 或 pixels"),
    };
    Ok((screen.id, nx, ny))
}

/// Map standard human key names (e.g. "Ctrl", "Enter", "a", "F5", "Cmd") to Windows VK codes.
pub fn parse_key_name(name: &str) -> Result<u16> {
    let trimmed = name.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next().unwrap();
        if let Some((vk, _)) = ascii_char_to_vk(ch) {
            return Ok(vk);
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "backspace" | "bs" => 0x08,
        "tab" => 0x09,
        "enter" | "return" | "cr" => 0x0D,
        "shift" | "lshift" | "shiftleft" => 0xA0,
        "rshift" | "shiftright" => 0xA1,
        "ctrl" | "control" | "lctrl" | "controlleft" => 0xA2,
        "rctrl" | "controlright" => 0xA3,
        "alt" | "option" | "lalt" | "altleft" => 0xA4,
        "ralt" | "altright" | "altgr" => 0xA5,
        "pause" => 0x13,
        "capslock" | "caps" => 0x14,
        "esc" | "escape" => 0x1B,
        "space" | "spacebar" => 0x20,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "printscreen" | "prtsc" => 0x2C,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "win" | "lwin" | "meta" | "super" | "cmd" | "command" => 0x5B,
        "rwin" | "rmeta" | "rcmd" => 0x5C,
        "apps" | "menu" | "contextmenu" => 0x5D,
        "numlock" => 0x90,
        "scrolllock" => 0x91,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "f13" => 0x7C,
        "f14" => 0x7D,
        "f15" => 0x7E,
        "f16" => 0x7F,
        "f17" => 0x80,
        "f18" => 0x81,
        "f19" => 0x82,
        "f20" => 0x83,
        "f21" => 0x84,
        "f22" => 0x85,
        "f23" => 0x86,
        "f24" => 0x87,
        "volumeup" => 0xAF,
        "volumedown" => 0xAE,
        "volumemute" => 0xAD,
        _ => {
            if let Some(hex) = lower.strip_prefix("0x")
                && let Ok(code) = u16::from_str_radix(hex, 16)
                && (1..=254).contains(&code)
            {
                return Ok(code);
            }
            bail!("未知键名 `{name}`");
        }
    };
    Ok(vk)
}

pub fn ascii_char_to_vk(ch: char) -> Option<(u16, bool)> {
    match ch {
        'a'..='z' => Some(((ch as u8 - b'a' + 0x41) as u16, false)),
        'A'..='Z' => Some(((ch as u8 - b'A' + 0x41) as u16, true)),
        '0'..='9' => Some(((ch as u8 - b'0' + 0x30) as u16, false)),
        ' ' => Some((0x20, false)),
        '\n' | '\r' => Some((0x0D, false)),
        '\t' => Some((0x09, false)),
        ')' => Some((0x30, true)),
        '!' => Some((0x31, true)),
        '@' => Some((0x32, true)),
        '#' => Some((0x33, true)),
        '$' => Some((0x34, true)),
        '%' => Some((0x35, true)),
        '^' => Some((0x36, true)),
        '&' => Some((0x37, true)),
        '*' => Some((0x38, true)),
        '(' => Some((0x39, true)),
        ';' => Some((0xBA, false)),
        ':' => Some((0xBA, true)),
        '=' => Some((0xBB, false)),
        '+' => Some((0xBB, true)),
        ',' => Some((0xBC, false)),
        '<' => Some((0xBC, true)),
        '-' => Some((0xBD, false)),
        '_' => Some((0xBD, true)),
        '.' => Some((0xBE, false)),
        '>' => Some((0xBE, true)),
        '/' => Some((0xBF, false)),
        '?' => Some((0xBF, true)),
        '`' => Some((0xC0, false)),
        '~' => Some((0xC0, true)),
        '[' => Some((0xDB, false)),
        '{' => Some((0xDB, true)),
        '\\' => Some((0xDC, false)),
        '|' => Some((0xDC, true)),
        ']' => Some((0xDD, false)),
        '}' => Some((0xDD, true)),
        '\'' => Some((0xDE, false)),
        '"' => Some((0xDE, true)),
        _ => None,
    }
}

/// Reads plain Unicode text from the local clipboard (synced with remote when clipboard is active).
#[cfg(windows)]
pub fn get_local_clipboard_text() -> Result<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    unsafe {
        OpenClipboard(None).map_err(|e| anyhow::anyhow!("打开本地剪贴板失败: {e}"))?;
        let res = (|| -> Result<String> {
            let handle = match GetClipboardData(CF_UNICODETEXT.0 as u32) {
                Ok(h) => h,
                Err(_) => return Ok(String::new()),
            };
            let hglobal = windows::Win32::Foundation::HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return Ok(String::new());
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 4 * 1024 * 1024 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Ok(text)
        })();
        let _ = CloseClipboard();
        res
    }
}

#[cfg(not(windows))]
pub fn get_local_clipboard_text() -> Result<String> {
    let mut cb =
        arboard::Clipboard::new().map_err(|e| anyhow::anyhow!("打开本地剪贴板失败: {e}"))?;
    match cb.get_text() {
        Ok(text) => Ok(text),
        Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
        Err(e) => Err(anyhow::anyhow!("读取本地剪贴板失败: {e}")),
    }
}

/// Writes plain Unicode text to the local clipboard (which triggers UU clipboard sync when active).
#[cfg(windows)]
pub fn set_local_clipboard_text(text: &str) -> Result<()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * 2;

    unsafe {
        OpenClipboard(None).map_err(|e| anyhow::anyhow!("打开本地剪贴板失败: {e}"))?;
        let res = (|| -> Result<()> {
            EmptyClipboard().map_err(|e| anyhow::anyhow!("清空剪贴板失败: {e}"))?;
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| anyhow::anyhow!("分配剪贴板内存失败: {e}"))?;
            let ptr = GlobalLock(hglobal) as *mut u16;
            ensure!(!ptr.is_null(), "锁定剪贴板内存失败");
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hglobal);
            SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hglobal.0)))
                .map_err(|e| anyhow::anyhow!("写入剪贴板数据失败: {e}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

#[cfg(not(windows))]
pub fn set_local_clipboard_text(text: &str) -> Result<()> {
    let mut cb =
        arboard::Clipboard::new().map_err(|e| anyhow::anyhow!("打开本地剪贴板失败: {e}"))?;
    cb.set_text(text.to_owned())
        .map_err(|e| anyhow::anyhow!("写入本地剪贴板失败: {e}"))
}
