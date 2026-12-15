//! Process mixer state for the current playback device.
use windows::Win32::Media::Audio::ISimpleAudioVolume;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

pub(crate) fn initialize() {
    // WASAPI and the volume session run on the same worker.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

pub(crate) struct Mixer {
    session: ISimpleAudioVolume,
    last: Option<f32>,
}

impl Mixer {
    pub(crate) fn open(id: &str) -> Option<Self> {
        Some(Self {
            session: mixer_session(id)?,
            last: None,
        })
    }

    pub(crate) fn muted(&mut self, call: bool) -> bool {
        // SAFETY: both queries use the session held by this worker.
        let (muted, level) = unsafe {
            (
                self.session.GetMute().is_ok_and(|m| m.as_bool()),
                self.session.GetMasterVolume().ok(),
            )
        };
        if let Some(level) = level {
            // The mixer owns the gain curve. Its movement resets the echo estimate.
            if self
                .last
                .replace(level)
                .is_some_and(|last| (level - last).abs() > 0.001)
                && call
                && let Some(writer) = super::call_sound::writer()
            {
                writer.mixer_moved();
            }
        }
        muted
    }
}

/// This process's default audio session on output `id` (the one its streams
/// join): named for the volume mixer, and its volume control.
fn mixer_session(id: &str) -> Option<ISimpleAudioVolume> {
    use windows::Win32::Media::Audio::{
        IAudioSessionManager, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::core::HSTRING;
    // SAFETY: plain COM calls on interfaces this function holds.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDevice(&HSTRING::from(id)).ok()?;
        let manager: IAudioSessionManager = device.Activate(CLSCTX_ALL, None).ok()?;
        if let Ok(control) = manager.GetAudioSessionControl(None, 0) {
            let _ = control.SetDisplayName(
                &HSTRING::from(crate::product::PRODUCT_NAME),
                std::ptr::null(),
            );
            if let Ok(exe) = std::env::current_exe() {
                let _ = control.SetIconPath(
                    &HSTRING::from(format!("{},0", exe.display())),
                    std::ptr::null(),
                );
            }
        }
        manager.GetSimpleAudioVolume(None, 0).ok()
    }
}

#[cfg(feature = "publish")]
/// Sets this process's mixer volume and mute on output `id` (`dev call-sound`).
pub(crate) fn set_mixer(id: &str, volume: f32, mute: bool) {
    initialize();
    if let Some(session) = mixer_session(id) {
        // SAFETY: plain calls on the session's volume control.
        unsafe {
            let _ = session.SetMasterVolume(volume, std::ptr::null());
            let _ = session.SetMute(mute, std::ptr::null());
        }
    }
}
