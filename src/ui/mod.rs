//! Shared application controls and the Windows window backend.
#[cfg(feature = "desktop")]
pub(crate) mod center_icon;
#[cfg(feature = "desktop")]
pub(crate) mod device_list;
#[cfg(feature = "desktop")]
pub(crate) mod device_visuals;
#[cfg(feature = "desktop")]
pub(crate) mod login;
#[cfg(feature = "desktop")]
pub(crate) mod log_settings;
pub(crate) mod branding;

#[cfg(all(windows, feature = "desktop"))]
mod app;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use app::{App, WindowConfig};
#[cfg(all(windows, feature = "controller"))]
pub(crate) mod chrome;
#[cfg(feature = "controller")]
pub(crate) mod controls;
#[cfg(feature = "controller")]
pub(crate) mod fonts;
#[cfg(feature = "controller")]
pub(crate) mod shortcuts;
#[cfg(feature = "controller")]
pub(crate) mod theme;
#[cfg(all(windows, feature = "controller"))]
pub(crate) mod window_manager;
#[cfg(all(windows, feature = "controller"))]
use crate::platform::graphics as d3d11;

#[cfg(all(windows, feature = "desktop"))]
pub(crate) mod tray;
#[cfg(all(windows, feature = "desktop"))]
mod windows;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use crate::platform::voice_video::textures as video_textures;
#[cfg(all(windows, feature = "desktop"))]
use app::{AppFactory, AppSession};

#[cfg(all(windows, feature = "desktop"))]
pub(crate) fn run(config: WindowConfig, factory: AppFactory) -> anyhow::Result<()> {
    windows::run(config, factory)
}
