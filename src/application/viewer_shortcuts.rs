//! Windows keyboard and file ownership for the shared shortcut profile.
use crate::i18n::t;
#[path = "../../apps/desktop/viewer_shortcuts.rs"]
mod profile;
#[cfg(feature = "desktop")]
use anyhow::bail;
use anyhow::{Result, ensure};
use farwing_client_core::features::viewer_shortcuts as shortcuts;
#[cfg(feature = "desktop")]
use profile::path;
pub(crate) use profile::{Watcher, fullscreen_hint};
use shortcuts::Runtime;
#[cfg(feature = "desktop")]
use shortcuts::Settings;
pub(crate) use shortcuts::{Action, Binding};
#[cfg(feature = "desktop")]
use std::path::PathBuf;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
#[cfg(feature = "desktop")]
use std::time::Duration;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW},
    WindowsAndMessaging::GetForegroundWindow,
};
#[cfg(feature = "desktop")]
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};

fn binding_label(binding: Binding) -> String {
    let key = binding.key;
    if (96..=111).contains(&key) || key >= 186 {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyNameTextW, MAPVK_VK_TO_VSC};
        let scan = unsafe { MapVirtualKeyW(u32::from(key), MAPVK_VK_TO_VSC) };
        let mut buffer = [0u16; 64];
        let count = unsafe { GetKeyNameTextW((scan << 16) as i32, &mut buffer) };
        if count > 0 {
            return binding.label(
                "Win",
                Some(String::from_utf16_lossy(&buffer[..count as usize])),
            );
        }
    }
    crate::ui::shortcuts::label(key, binding.modifiers)
}

fn check_platform(binding: Binding) -> Result<()> {
    ensure!(
        !(binding.key == 46 && binding.modifiers & 5 == 5)
            && !(binding.key == 76 && binding.modifiers & 8 != 0),
        t().viewer.shortcut_reserved_by_windows
    );
    Ok(())
}

static CAPTURE: AtomicU64 = AtomicU64::new(0);
static TYPING: AtomicU64 = AtomicU64::new(0);
pub(crate) static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new(check_platform));

pub(crate) fn revision() -> u64 {
    RUNTIME.revision()
}

pub(crate) fn match_key(key: u16, modifiers: u8) -> Option<Action> {
    RUNTIME.match_key(key, modifiers)
}

pub(crate) fn label(action: Action) -> String {
    bound(action).unwrap_or_else(|| t().controls.shortcut_unbound.into())
}
/// The action's shortcut, or `None` while it has none.
pub(crate) fn bound(action: Action) -> Option<String> {
    RUNTIME.binding(action).map(binding_label)
}
pub(crate) fn capture_active() -> bool {
    let owner = CAPTURE.load(Ordering::Acquire);
    owner != 0 && owner == unsafe { GetForegroundWindow().0 as u64 }
}
pub(crate) fn set_text_owner(owner: u64, active: bool) {
    if active {
        TYPING.store(owner, Ordering::Release);
    } else {
        let _ = TYPING.compare_exchange(owner, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}
pub(crate) fn suspended() -> bool {
    capture_active() || {
        let owner = TYPING.load(Ordering::Acquire);
        owner != 0 && owner == unsafe { GetForegroundWindow().0 as u64 }
    }
}
pub(crate) fn physical_key(key: winit::keyboard::PhysicalKey) -> Option<u16> {
    use winit::keyboard::{KeyCode, PhysicalKey};
    use winit::platform::scancode::PhysicalKeyExtScancode;
    let keypad = match key {
        PhysicalKey::Code(k) => match k {
            KeyCode::Numpad0 => Some(96),
            KeyCode::Numpad1 => Some(97),
            KeyCode::Numpad2 => Some(98),
            KeyCode::Numpad3 => Some(99),
            KeyCode::Numpad4 => Some(100),
            KeyCode::Numpad5 => Some(101),
            KeyCode::Numpad6 => Some(102),
            KeyCode::Numpad7 => Some(103),
            KeyCode::Numpad8 => Some(104),
            KeyCode::Numpad9 => Some(105),
            KeyCode::NumpadDecimal => Some(110),
            _ => None,
        },
        _ => None,
    };
    if let Some(vk) = keypad {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState};
        if unsafe { (GetKeyState(144) & 1 != 0) ^ (GetAsyncKeyState(16) < 0) } {
            return Some(vk);
        }
    }
    key.to_scancode()
        .map(|scan| unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) as u16 })
        .filter(|key| *key != 0)
}

pub(crate) fn modifiers(m: winit::keyboard::ModifiersState) -> u8 {
    shortcuts::modifiers(m.control_key(), m.shift_key(), m.alt_key(), m.super_key())
}

#[cfg(feature = "desktop")]
struct FileGuard(HANDLE);
#[cfg(feature = "desktop")]
impl Drop for FileGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}
#[cfg(feature = "desktop")]
fn lock_file() -> Result<(PathBuf, FileGuard)> {
    let name = windows::core::HSTRING::from(crate::product::local_object("Shortcuts.Settings"));
    let handle = unsafe { CreateMutexW(None, false, &name) }?;
    let wait = unsafe { WaitForSingleObject(handle, 3000) };
    if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
        unsafe {
            let _ = CloseHandle(handle);
        }
        bail!(t().viewer.shortcut_saving_elsewhere);
    }
    let guard = FileGuard(handle);
    Ok((path()?, guard))
}

#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/shortcut_editor.rs"]
mod editor;
#[cfg(feature = "desktop")]
pub(crate) use editor::Editor;

#[cfg(feature = "desktop")]
struct Capture {
    owner: u64,
    held_modifiers: u8,
}

#[cfg(feature = "desktop")]
impl Capture {
    fn begin() -> Self {
        let owner = unsafe { GetForegroundWindow().0 as u64 };
        CAPTURE.store(owner, Ordering::Release);
        Self { owner, held_modifiers: 0 }
    }
}

#[cfg(feature = "desktop")]
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = CAPTURE.compare_exchange(self.owner, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[cfg(feature = "desktop")]
impl Editor {
    fn record(&mut self, ui: &egui::Ui) {
        let Some((_, capture)) = self.recording.as_mut() else { return };
        for event in ui.input(|i| i.events.clone()) {
            if let egui::Event::Key { key, pressed, .. } = &event {
                let modifier = match key {
                    egui::Key::ControlLeft => Some((0, 1)),
                    egui::Key::ControlRight => Some((1, 1)),
                    egui::Key::ShiftLeft => Some((2, 2)),
                    egui::Key::ShiftRight => Some((3, 2)),
                    egui::Key::AltLeft => Some((4, 4)),
                    egui::Key::AltRight => Some((5, 4)),
                    egui::Key::SuperLeft => Some((6, 8)),
                    egui::Key::SuperRight => Some((7, 8)),
                    _ => None,
                };
                if let Some((bit, mask)) = modifier {
                    if *pressed {
                        capture.held_modifiers |= 1 << bit;
                        if let Some(binding) = &mut self.pending_binding {
                            binding.modifiers |= mask;
                        }
                    } else {
                        capture.held_modifiers &= !(1 << bit);
                    }
                    self.error = None;
                    continue;
                }
            }
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = event
            {
                if key == egui::Key::Escape && !modifiers.ctrl && !modifiers.alt && !modifiers.shift
                {
                    self.cancel_recording();
                    break;
                }
                self.error = None;
                let symbol = key.symbol_or_name();
                let vk = if symbol.chars().count() == 1 {
                    let value = unsafe {
                        windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(
                            symbol.chars().next().unwrap() as u16,
                        )
                    };
                    (value != -1).then_some((value as u16) & 255)
                } else {
                    None
                };
                if let Some(mut key) = vk.or_else(|| crate::ui::shortcuts::key_code(key)) {
                    // egui merges keypad digits into the corresponding textual key.
                    if (48..=57).contains(&key)
                        && unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                                i32::from(key + 48),
                            )
                        } < 0
                    {
                        key += 48;
                    }
                    for (regular, keypad) in [(190, 110), (187, 107), (189, 109), (191, 111)] {
                        if key == regular
                            && unsafe {
                                windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                                    keypad,
                                )
                            } < 0
                        {
                            key = keypad as u16;
                        }
                    }
                    let win = capture.held_modifiers & 0xc0 != 0
                        || unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(91) < 0
                                || windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(92)
                                    < 0
                        };
                    let b = Binding {
                        key,
                        modifiers: shortcuts::modifiers(
                            modifiers.ctrl,
                            modifiers.shift,
                            modifiers.alt,
                            win,
                        ),
                    };
                    self.pending_binding = Some(b);
                    self.pending_unsupported = false;
                } else {
                    self.pending_unsupported = self.pending_binding.is_none();
                }
            }
        }
        if self.recording.is_some() {
            use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
            let win = unsafe { GetAsyncKeyState(91) < 0 || GetAsyncKeyState(92) < 0 };
            let (keys_down, mods) = ui.input(|i| (!i.keys_down.is_empty(), i.modifiers));
            if keys_down && let Some(binding) = &mut self.pending_binding {
                binding.modifiers |= shortcuts::modifiers(mods.ctrl, mods.shift, mods.alt, win);
            }
            let released = !keys_down
                && !mods.any()
                && !win
                && [16, 17, 18]
                    .into_iter()
                    .all(|vk| unsafe { GetAsyncKeyState(vk) } >= 0);
            if !released {
                self.error = None;
            }
            self.finish_recording(released);
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
    }
}

#[cfg(test)]
#[test]
fn windows_reserves_secure_attention_and_lock_screen() {
    use shortcuts::modifiers;
    let reserved = |key, mask| {
        check_platform(Binding {
            key,
            modifiers: mask,
        })
        .is_err()
    };
    assert!(reserved(46, modifiers(true, false, true, false)));
    assert!(reserved(46, modifiers(true, true, true, false)));
    assert!(reserved(76, modifiers(false, false, false, true)));
    assert!(!reserved(46, modifiers(true, false, false, false)));
    assert!(!reserved(76, modifiers(true, true, true, false)));
}
