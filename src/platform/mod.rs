//! Native OS/driver implementations. Product policy belongs to sessions/features.
//! Select the real backend here; no placeholder implementations for future OSes.
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    credentials, deadline, device_profile, display, display_hdr, graphics, network,
    wol,
};
#[cfg(all(windows, any(feature = "controller", feature = "host")))]
pub(crate) use windows::presence;
#[cfg(all(windows, feature = "controller"))]
pub(crate) use windows::{call_sound, decoder, mixer, surface, swapchain, video_shader};
#[cfg(all(windows, feature = "publish"))]
pub(crate) use windows::{camera, capture, source};
#[cfg(all(windows, feature = "controller", feature = "publish"))]
pub(crate) use windows::{input::keyboard::key_down, voice_video, window_capture};
#[cfg(all(windows, feature = "host"))]
pub(crate) use windows::{
    desktop_state, encoder, host_service::service::secure_attention_available,
    input::pointer::available as pointer_input_available, transfer,
};

pub(crate) use farwing_client_core::account::DeviceProfile;

pub(crate) fn system_language() -> crate::i18n::Language {
    use crate::i18n::Language;
    // SAFETY: no arguments; returns the user's UI language ID.
    let id = unsafe { ::windows::Win32::Globalization::GetUserDefaultUILanguage() };
    const LANG_CHINESE: u16 = 0x04;
    if id & 0x3ff == LANG_CHINESE {
        Language::ZhCn
    } else {
        Language::En
    }
}
