//! Windows GUI ownership and shared application controls.
pub(crate) mod branding;

#[cfg(feature = "desktop")]
mod app;
#[cfg(feature = "desktop")]
pub(crate) use app::{App, WindowConfig};
#[cfg(feature = "controller")]
pub(crate) mod chrome;
#[cfg(feature = "controller")]
pub(crate) mod controls;
#[cfg(feature = "controller")]
pub(crate) mod fonts;
#[cfg(feature = "controller")]
pub(crate) mod shortcuts;
#[cfg(feature = "controller")]
pub(crate) mod theme;
#[cfg(feature = "controller")]
pub(crate) mod window_manager;
#[cfg(feature = "controller")]
use crate::platform::graphics as d3d11;

#[cfg(feature = "desktop")]
pub(crate) mod tray;
#[cfg(feature = "desktop")]
mod windows;
#[cfg(feature = "desktop")]
pub(crate) use crate::platform::voice_video::textures as video_textures;
#[cfg(feature = "desktop")]
use app::{AppFactory, AppSession};
#[cfg(feature = "desktop")]
use anyhow::Result;

#[cfg(feature = "desktop")]
pub(crate) fn run(config: WindowConfig, factory: AppFactory) -> Result<()> {
    windows::run(config, factory)
}
