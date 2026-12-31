//! Windows OS and GPU drivers. No account/session ownership in this layer.
mod adapter_type;
#[cfg(feature = "publish")]
pub(crate) mod amf;
#[cfg(feature = "host")]
pub(crate) mod annotation;
#[cfg(feature = "publish")]
pub(crate) mod capture;
#[cfg(feature = "host")]
pub(crate) mod capture_service;
#[cfg(feature = "host")]
pub(crate) mod components;
pub(crate) mod credentials;
pub(crate) mod desktop_state;
#[cfg(feature = "publish")]
pub(crate) mod cursor;
#[cfg(feature = "publish")]
pub(crate) mod cursor_shape;
pub(crate) mod deadline;
#[cfg(feature = "controller")]
pub(crate) mod decoder;
pub(crate) mod device_profile;
pub(crate) mod display;
pub(crate) mod display_hdr;
pub(crate) mod drag_drop;
#[cfg(feature = "publish")]
pub(crate) mod encoder;
#[cfg(feature = "controller")]
pub(crate) mod file_dialog;
pub(crate) mod file_locations;
#[cfg(feature = "publish")]
pub(crate) mod gdi;
#[cfg(feature = "publish")]
pub(crate) mod gpu_conversion;
#[cfg(feature = "publish")]
mod gpu_readback;
#[cfg(feature = "publish")]
mod gpu_scheduling;
pub(crate) mod host_lifecycle;
#[cfg(feature = "host")]
pub(crate) mod host_service;
pub(crate) mod input;
#[cfg(feature = "publish")]
pub(crate) mod loopback;
#[cfg(feature = "controller")]
pub(crate) mod mixer;
pub(crate) mod network;
#[cfg(feature = "desktop")]
pub(crate) mod notifications;
#[cfg(feature = "publish")]
pub(crate) mod nvenc;
#[cfg(feature = "host")]
pub(crate) mod participant_overlay;
#[cfg(feature = "publish")]
pub(crate) mod preprocess;
#[cfg(any(feature = "controller", feature = "host"))]
pub(crate) mod presence;
#[cfg(any(feature = "host", feature = "plugins"))]
pub(crate) mod process_job;
#[cfg(feature = "publish")]
pub(crate) mod process_loopback;
pub(crate) mod call_sound;
#[cfg(feature = "publish")]
pub(crate) mod qsv;
#[cfg(feature = "publish")]
pub(crate) mod qsv_allocator;
#[cfg(feature = "publish")]
mod software_encoder;
#[cfg(feature = "publish")]
pub(crate) mod camera;
#[cfg(feature = "host")]
pub(crate) mod camera_notice;
#[cfg(feature = "publish")]
pub(crate) mod source;
#[cfg(feature = "controller")]
pub(crate) mod surface;
#[cfg(feature = "host")]
pub(crate) mod system_power;
#[cfg(feature = "publish")]
pub(crate) mod transfer;
#[cfg(feature = "host")]
pub(crate) mod virtual_audio;
#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) mod voice_video;
#[cfg(feature = "host")]
pub(crate) mod interface_mtu;
#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) mod window_capture;
pub(crate) mod wol;

#[cfg(feature = "publish")]
use crate::media::encoding as format;
#[cfg(feature = "publish")]
use crate::media::encoding::rate as encoder_rate;
#[cfg(feature = "publish")]
use crate::media::geometry::{fit_size, output_size};
fn lock<T>(value: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) mod graphics;
#[cfg(feature = "controller")]
pub(crate) mod swapchain;
pub(crate) mod video_shader;

use windows::Win32::Foundation::{CloseHandle, HANDLE};

pub(crate) struct Handle(pub HANDLE);
#[cfg(feature = "host")]
impl Handle {
    /// The handle, no longer closed on drop.
    pub(crate) fn into_raw(self) -> HANDLE {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
