//! X11 and Wayland expose the same evdev slots through winit. Only usages
//! understood by the host's INPUT v2 keyboard backend go on the wire.
use crate::protocol::keyboard::{CONSUMER, KEYBOARD};
use winit::keyboard::{KeyCode, NativeKeyCode, PhysicalKey};

pub(super) fn usage(key: PhysicalKey) -> Option<u32> {
    use KeyCode::*;
    let code = match key {
        PhysicalKey::Code(code) => code,
        // Winit leaves these Linux keys unnamed, preserving the evdev code.
        PhysicalKey::Unidentified(NativeKeyCode::Xkb(scan)) => {
            return Some(
                CONSUMER
                    | match scan {
                        140 => 0x192, // KEY_CALC
                        155 => 0x18a, // KEY_MAIL
                        156 => 0x22a, // KEY_BOOKMARKS
                        157 => 0x194, // KEY_COMPUTER
                        158 => 0x224, // KEY_BACK
                        159 => 0x225, // KEY_FORWARD
                        172 => 0x223, // KEY_HOMEPAGE
                        173 => 0x227, // KEY_REFRESH
                        217 => 0x221, // KEY_SEARCH
                        226 => 0x183, // KEY_MEDIA
                        _ => return None,
                    },
            );
        }
        _ => return None,
    };
    let id = match code {
        _ if (KeyA..=KeyZ).contains(&code) => 0x04 + (code as u32 - KeyA as u32),
        _ if (Digit1..=Digit9).contains(&code) => 0x1e + (code as u32 - Digit1 as u32),
        Digit0 => 0x27,
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2a,
        Tab => 0x2b,
        Space => 0x2c,
        Minus => 0x2d,
        Equal => 0x2e,
        BracketLeft => 0x2f,
        BracketRight => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backquote => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        CapsLock => 0x39,
        _ if (F1..=F12).contains(&code) => 0x3a + (code as u32 - F1 as u32),
        PrintScreen => 0x46,
        ScrollLock => 0x47,
        Pause => 0x48,
        Insert => 0x49,
        Home => 0x4a,
        PageUp => 0x4b,
        Delete => 0x4c,
        End => 0x4d,
        PageDown => 0x4e,
        ArrowRight => 0x4f,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        NumLock => 0x53,
        NumpadDivide => 0x54,
        NumpadMultiply => 0x55,
        NumpadSubtract => 0x56,
        NumpadAdd => 0x57,
        NumpadEnter => 0x58,
        _ if (Numpad1..=Numpad9).contains(&code) => 0x59 + (code as u32 - Numpad1 as u32),
        Numpad0 => 0x62,
        NumpadDecimal => 0x63,
        IntlBackslash => 0x64,
        ContextMenu => 0x65,
        NumpadEqual => 0x67,
        _ if (F13..=F24).contains(&code) => 0x68 + (code as u32 - F13 as u32),
        NumpadComma => 0x85,
        IntlRo => 0x87,
        KanaMode => 0x88,
        IntlYen => 0x89,
        Convert => 0x8a,
        NonConvert => 0x8b,
        Lang1 => 0x90,
        Lang2 => 0x91,
        ControlLeft => 0xe0,
        ShiftLeft => 0xe1,
        AltLeft => 0xe2,
        SuperLeft => 0xe3,
        ControlRight => 0xe4,
        ShiftRight => 0xe5,
        AltRight => 0xe6,
        SuperRight => 0xe7,
        MediaTrackPrevious => return Some(CONSUMER | 0xb6),
        MediaTrackNext => return Some(CONSUMER | 0xb5),
        MediaPlayPause => return Some(CONSUMER | 0xcd),
        MediaStop => return Some(CONSUMER | 0xb7),
        AudioVolumeMute => return Some(CONSUMER | 0xe2),
        AudioVolumeDown => return Some(CONSUMER | 0xea),
        AudioVolumeUp => return Some(CONSUMER | 0xe9),
        _ => return None,
    };
    Some(KEYBOARD | id)
}

#[test]
fn evdev_positions_use_the_hosts_keyboard_and_consumer_pages() {
    use winit::platform::scancode::PhysicalKeyExtScancode;
    for (scan, expected) in [
        (29, 0x700e0),
        (42, 0x700e1),
        (56, 0x700e2),
        (125, 0x700e3),
        (97, 0x700e4),
        (54, 0x700e5),
        (100, 0x700e6),
        (126, 0x700e7),
        (28, 0x70028),
        (96, 0x70058),
        (2, 0x7001e),
        (79, 0x70059),
        (73, 0x70061),
        (82, 0x70062),
        (83, 0x70063),
        (98, 0x70054),
        (86, 0x70064),
        (99, 0x70046),
        (119, 0x70048),
        (194, 0x70073),
        (113, 0xc00e2),
        (164, 0xc00cd),
        (158, 0xc0224),
    ] {
        assert_eq!(
            usage(PhysicalKey::from_scancode(scan)),
            Some(expected),
            "evdev {scan}"
        );
    }
    assert_eq!(usage(PhysicalKey::from_scancode(0)), None);
}
