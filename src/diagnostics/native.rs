//! Profile log storage and tracing targets for this desktop backend.
use anyhow::{Context, Result, bail};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) fn directories() -> Result<(PathBuf, PathBuf)> {
    #[cfg(feature = "host")]
    if crate::platform::windows::host_service::vault::applies()? {
        let base = crate::platform::windows::host_service::vault::root()?;
        return Ok((base.clone(), base.join("logs")));
    }
    {
        let base = crate::product::local_data_dir()
            .context("LOCALAPPDATA must be an absolute directory")?;
        Ok((base.clone(), base.join("logs")))
    }
}

pub(super) fn state_directory(directory: &Path) -> io::Result<PathBuf> {
    let state = directory.join(".state");
    fs::create_dir_all(&state)?;

    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW},
            core::PCWSTR,
        };
        let path: Vec<u16> = state.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { SetFileAttributesW(PCWSTR(path.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }
            .map_err(io::Error::other)?;
    }
    Ok(state)
}

pub(super) fn replace_config(temporary: &Path, path: &Path) -> Result<()> {
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            },
            core::PCWSTR,
        };
        let from: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }?;
    }
    Ok(())
}

pub(super) fn open_directory(directory: &Path) -> Result<()> {
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::{PCWSTR, w},
        };
        // Runtime.directory has already been resolved to the physical directory.
        let path: Vec<u16> = directory.as_os_str().encode_wide().chain(Some(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(path.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            bail!(
                "{}",
                (crate::i18n::t().session.log_folder_open_failed)(result.0 as isize)
            );
        }
    }

    Ok(())
}

pub(super) const APP: &[&str] = &[
    "farwing::application::app",
    "farwing_client_core::session::controller",
    "farwing::session::controller",
    "farwing::desktop::controller",
];
pub(super) const HOST: &[&str] = &[
    "farwing::features::host",
    "farwing_codec::encoder",
    "farwing::platform::windows::software_encoder",
    "farwing::media::encoding",
    "farwing::media::publish",
    "farwing_client_core::media::publish",
    "farwing_client_core::media::encoding",
    "farwing_client_core::features::host",
    "farwing_net::send",
    "farwing::platform::windows::capture",
    "farwing::platform::windows::encoder",
    "farwing::platform::windows::nvenc",
    "farwing::platform::windows::amf",
    "farwing::platform::windows::qsv",
    "farwing::platform::windows::gdi",
    "farwing::platform::windows::preprocess",
    "farwing::platform::windows::transfer",
    "farwing::platform::windows::gpu_conversion",
    "farwing::platform::windows::cursor",
    "farwing::platform::windows::wol",
];
pub(super) const DECODER: &[&str] = &[
    "farwing::media::decoder",
    "farwing_client_core::media::decoder",
    "farwing_client_core::media::decoder::pool",
    "farwing::media::decoder_result",
    "farwing_net::codec_parameters",
    "farwing_codec::decoder",
    "farwing_h264",
    "farwing_av1::bitstream",
    "farwing_av1::decoder",
    "farwing::platform::windows::decoder",
    "farwing::platform::windows::surface",
];
pub(super) const VIEWER: &[&str] = &[
    "farwing::application::viewer",
    "farwing::desktop::viewer",
    "farwing_client_core::media::present_queue",
    "farwing_net::video_color",
    "farwing_net::video_format",
    "farwing::platform::windows::video_shader",
    "farwing::platform::windows::swapchain",
];
pub(super) const AUDIO: &[&str] = &[
    "farwing::media::audio",
    "farwing_client_core::media::audio",
    "farwing_client_core::features::voice",
    "farwing_audio::voice",
    "farwing_net::rtc::voice",
    "farwing::platform::windows::voice_video",
    "farwing::media::microphone",
];
pub(super) const KEYBOARD: &[&str] = &["farwing::application::viewer::windows_keyboard"];
pub(super) const MOUSE: &[&str] = &[
    "farwing::application::viewer::windows_mouse",
    "farwing::application::viewer::windows_cursor",
    "farwing::features::remote_cursor",
    "farwing_client_core::features::remote_cursor",
];
pub(super) const INPUT: &[&str] = &[
    "farwing::features::remote_input",
    "farwing::transport::rtc::input",
];
pub(super) const PERFORMANCE: &[&str] = &[
    "farwing::diagnostics::performance",
    "farwing::features::network_control",
    "farwing_client_core::features::network_control",
    "farwing_net::timing",
    "farwing_net::rtcp_timing",
    "farwing::transport::rtc::clock",
    "farwing_net::rtc::clock",
];
pub(super) const UI: &[&str] = &[
    "farwing::ui",
    "farwing::ui_timing",
    "farwing::platform::windows::graphics",
];
