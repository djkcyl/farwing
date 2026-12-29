//! egui adapter for profile key numbers shared by the viewer, voice and plugins.
use farwing_client_core::features::viewer_shortcuts;

#[cfg_attr(windows, cfg(feature = "desktop"))]
pub(crate) fn key_code(key: egui::Key) -> Option<u16> {
    viewer_shortcuts::key_code(key.name())
}

pub(crate) fn label(key: u16, modifiers: u8) -> String {
    viewer_shortcuts::Binding { key, modifiers }.label("Win", None)
}

#[cfg(test)]
#[cfg_attr(windows, cfg(feature = "desktop"))]
#[test]
fn egui_keys_keep_their_profile_numbers() {
    use egui::Key;
    for (key, number) in [
        (Key::ArrowLeft, 37),
        (Key::ArrowUp, 38),
        (Key::ArrowRight, 39),
        (Key::ArrowDown, 40),
        (Key::Escape, 27),
        (Key::Tab, 9),
        (Key::Backspace, 8),
        (Key::Enter, 13),
        (Key::Space, 32),
        (Key::Insert, 45),
        (Key::Delete, 46),
        (Key::Home, 36),
        (Key::End, 35),
        (Key::PageUp, 33),
        (Key::PageDown, 34),
        (Key::F9, 120),
        (Key::F24, 135),
        (Key::S, 83),
        (Key::Num0, 48),
    ] {
        assert_eq!(key_code(key), Some(number), "{key:?}");
    }
}
