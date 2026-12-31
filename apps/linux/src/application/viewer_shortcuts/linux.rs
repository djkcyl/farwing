use super::{Action, Binding, Editor, RUNTIME, shortcuts};
use anyhow::{Context, Result};
use egui::{Context as EguiContext, ViewportId};
use farwing_client_core::features::remote_input::window::{Dispatch, Event, KeyPress, WindowInput};
use std::{
    fs::File,
    path::Path,
    sync::{Arc, Weak},
};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};

// Profile key numbers are distinct from wire HID usages. Recording and
// execution must use the same physical position, including on non-US layouts.
const SPECIAL_KEYS: &[(KeyCode, u16, &str)] = &[
    (KeyCode::Backspace, 8, "Backspace"),
    (KeyCode::Tab, 9, "Tab"),
    (KeyCode::Enter, 13, "Enter"),
    (KeyCode::Escape, 27, "Esc"),
    (KeyCode::Space, 32, "Space"),
    (KeyCode::PageUp, 33, "PageUp"),
    (KeyCode::PageDown, 34, "PageDown"),
    (KeyCode::End, 35, "End"),
    (KeyCode::Home, 36, "Home"),
    (KeyCode::ArrowLeft, 37, "←"),
    (KeyCode::ArrowUp, 38, "↑"),
    (KeyCode::ArrowRight, 39, "→"),
    (KeyCode::ArrowDown, 40, "↓"),
    (KeyCode::Insert, 45, "Insert"),
    (KeyCode::Delete, 46, "Delete"),
    (KeyCode::NumpadMultiply, 106, "Num *"),
    (KeyCode::NumpadAdd, 107, "Num +"),
    (KeyCode::NumpadSubtract, 109, "Num -"),
    (KeyCode::NumpadDecimal, 110, "Num ."),
    (KeyCode::NumpadDivide, 111, "Num /"),
    (KeyCode::Semicolon, 186, ";"),
    (KeyCode::Equal, 187, "="),
    (KeyCode::Comma, 188, ","),
    (KeyCode::Minus, 189, "-"),
    (KeyCode::Period, 190, "."),
    (KeyCode::Slash, 191, "/"),
    (KeyCode::Backquote, 192, "`"),
    (KeyCode::BracketLeft, 219, "["),
    (KeyCode::Backslash, 220, "\\"),
    (KeyCode::BracketRight, 221, "]"),
    (KeyCode::Quote, 222, "'"),
];

fn key_code(key: PhysicalKey) -> Option<u16> {
    use KeyCode::*;
    let PhysicalKey::Code(key) = key else {
        return None;
    };
    for (first, last, base) in [
        (Digit0, Digit9, 48),
        (KeyA, KeyZ, 65),
        (Numpad0, Numpad9, 96),
        (F1, F24, 112),
    ] {
        if (first..=last).contains(&key) {
            return Some(base + (key as u16 - first as u16));
        }
    }
    SPECIAL_KEYS
        .iter()
        .find_map(|&(k, code, _)| (k == key).then_some(code))
}

pub(super) fn supports(code: u16) -> bool {
    matches!(code, 48..=57 | 65..=90 | 96..=105 | 112..=135)
        || SPECIAL_KEYS.iter().any(|&(_, special, _)| special == code)
}

pub(super) fn label(binding: Binding) -> String {
    let local = match binding.key {
        96..=105 => Some(format!("Num {}", binding.key - 96)),
        key => SPECIAL_KEYS
            .iter()
            .find_map(|&(_, code, label)| (code == key).then(|| label.to_owned())),
    };
    binding.label("Super", local)
}

pub(super) fn lock_settings(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .context(crate::i18n::t().viewer.shortcut_saving_elsewhere)?;
    Ok(lock)
}

fn modifiers(state: ModifiersState) -> u8 {
    shortcuts::modifiers(
        state.control_key(),
        state.shift_key(),
        state.alt_key(),
        state.super_key(),
    )
}

pub(crate) fn release_bound() -> bool {
    RUNTIME.binding(Action::ReleaseMouse).is_some()
}

pub(crate) fn shortcut(
    window: &mut WindowInput,
    key: PhysicalKey,
    state: ModifiersState,
    press: KeyPress,
) -> Dispatch {
    window.event(Event::Modifiers(modifiers(state)), &RUNTIME, || None);
    window.event(Event::Press(press), &RUNTIME, || key_code(key))
}

#[derive(Default)]
struct Recording {
    press: Option<Option<Binding>>,
    released: bool,
}

pub(super) struct Capture(Arc<egui::mutex::Mutex<Recording>>);

impl Capture {
    pub(super) fn begin() -> Self {
        Self(Default::default())
    }
}

fn recording_id(viewport: ViewportId) -> egui::Id {
    egui::Id::new(("shortcut-recording", viewport))
}

// The editor owns the capture. Finishing or cancelling it invalidates the
// event-loop route even before the next paint of the settings page.
pub(crate) fn record_key(
    ctx: &EguiContext,
    viewport: ViewportId,
    key: PhysicalKey,
    state: ModifiersState,
    fresh: bool,
    released: bool,
) -> bool {
    let Some(capture) = ctx.data(|data| {
        data.get_temp::<Weak<egui::mutex::Mutex<Recording>>>(recording_id(viewport))?
            .upgrade()
    }) else {
        return false;
    };
    let mut recording = capture.lock();
    use KeyCode::*;
    if fresh
        && !matches!(
            key,
            PhysicalKey::Code(
                ControlLeft
                    | ControlRight
                    | ShiftLeft
                    | ShiftRight
                    | AltLeft
                    | AltRight
                    | SuperLeft
                    | SuperRight
            )
        )
    {
        recording.press = Some(key_code(key).map(|key| Binding {
            key,
            modifiers: modifiers(state),
        }));
    }
    recording.released = released;
    true
}

impl Editor {
    pub(crate) fn draw_native(&mut self, ui: &mut egui::Ui) {
        self.draw(ui);
        if let Some((_, capture)) = &self.recording {
            let id = recording_id(ui.ctx().viewport_id());
            ui.ctx()
                .data_mut(|data| data.insert_temp(id, Arc::downgrade(&capture.0)));
        }
    }

    pub(super) fn record(&mut self, _ui: &egui::Ui) {
        let Some((_, capture)) = &self.recording else {
            return;
        };
        let recording = std::mem::take(&mut *capture.0.lock());
        if let Some(binding) = recording.press {
            if binding
                == Some(Binding {
                    key: 27,
                    modifiers: 0,
                })
            {
                self.cancel_recording();
                return;
            }
            self.error = None;
            self.pending_binding = binding;
            self.pending_unsupported = binding.is_none();
        }
        self.finish_recording(recording.released);
    }
}

#[test]
fn saved_linux_shortcuts_keep_the_four_action_layout() {
    let saved = super::legacy_settings(
        br#"{"schema":1,"bindings":[
            {"key":90,"modifiers":7},
            {"key":122,"modifiers":0},
            {"key":81,"modifiers":7},
            {"key":83,"modifiers":7}
        ]}"#,
    )
    .unwrap();
    shortcuts::Runtime::new(super::check_platform)
        .validate(&saved)
        .unwrap();
    assert_eq!(
        label(saved.bindings[Action::Fullscreen.index()].unwrap()),
        "F11"
    );
    assert_eq!(saved.bindings[Action::Performance.index()].unwrap().key, 83);
    assert_eq!(saved.bindings[Action::MiniWindow.index()], None);
    assert_eq!(key_code(KeyCode::F11.into()), Some(122));
    assert_eq!(key_code(KeyCode::Digit1.into()), Some(49));
    assert_eq!(key_code(KeyCode::Numpad1.into()), Some(97));
    assert_eq!(key_code(KeyCode::NumpadEnter.into()), None);
}
