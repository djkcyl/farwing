//! Profile log storage and tracing targets for this desktop backend.
use anyhow::Result;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) fn directories() -> Result<(PathBuf, PathBuf)> {
    let base = crate::product::local_data_dir()?;
    Ok((base.clone(), base.join("logs")))
}

pub(crate) fn state_directory(directory: &Path) -> io::Result<PathBuf> {
    let state = directory.join(".state");
    fs::create_dir_all(&state)?;
    Ok(state)
}

pub(crate) use std::fs::rename as replace_config;

pub(crate) fn open_directory(directory: &Path) -> Result<()> {
    let mut child = std::process::Command::new("xdg-open")
        .arg(directory)
        .spawn()?;
    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => tracing::warn!(%status, "opening folder failed"),
        Err(error) => tracing::warn!(%error, "waiting for folder opener failed"),
        _ => {}
    });
    Ok(())
}

pub(crate) const APP: &[&str] = &[
    "farwing::application",
    "farwing_client_core::session::controller",
    "farwing::session::controller",
    "farwing::desktop::controller",
    "farwing::desktop::updates",
    "farwing::platform::linux::notifications",
    "farwing_client_core::features::chat",
    "farwing::features::chat",
    "farwing::platform::linux::network::wol",
    "farwing_net::chat",
];
pub(crate) const HOST: &[&str] = &[
    "farwing::features::host",
    "farwing_client_core::features::host",
    "farwing_net::send",
];
pub(crate) const DECODER: &[&str] = &[
    "farwing::media::decoder",
    "farwing_client_core::media::decoder",
    "farwing::media::decoder_result",
    "farwing_net::codec_parameters",
    "farwing_codec::decoder",
    "farwing_h264",
    "farwing_av1::bitstream",
    "farwing_av1::decoder",
];
pub(crate) const VIEWER: &[&str] = &[
    "farwing::application::viewer",
    "farwing::desktop::viewer",
    "farwing_client_core::media::present_queue",
    "farwing_net::video_color",
    "farwing_net::video_format",
];
pub(crate) const AUDIO: &[&str] = &[
    "farwing::media::audio",
    "farwing_client_core::media::audio",
    "farwing_audio",
    "farwing::media::microphone",
];
pub(crate) const KEYBOARD: &[&str] = &["farwing::application::viewer_shortcuts"];
pub(crate) const MOUSE: &[&str] = &[
    "farwing::features::remote_cursor",
    "farwing_client_core::features::remote_cursor",
];
pub(crate) const INPUT: &[&str] = &[
    "farwing::ui::remote_input",
    "farwing::features::remote_input",
    "farwing_client_core::features::remote_input",
    "farwing::transport::rtc::input",
];
pub(crate) const PERFORMANCE: &[&str] = &[
    "farwing::diagnostics::performance",
    "farwing_client_core::diagnostics::performance",
    "farwing::features::network_control",
    "farwing_client_core::features::network_control",
    "farwing_net::timing",
    "farwing_net::rtcp_timing",
    "farwing::transport::rtc::clock",
    "farwing_net::rtc::clock",
];
pub(crate) const UI: &[&str] = &["farwing::ui", "farwing::desktop::ui", "farwing_ui"];
