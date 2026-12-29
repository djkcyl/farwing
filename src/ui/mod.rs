//! Windows GUI ownership and shared application controls.
pub(crate) mod branding;
#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/ui/center_icon.rs"]
pub(crate) mod center_icon;
#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/ui/device_list.rs"]
pub(crate) mod device_list;
#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/ui/device_visuals.rs"]
pub(crate) mod device_visuals;
#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/ui/log_settings.rs"]
pub(crate) mod log_settings;
#[cfg(feature = "desktop")]
#[path = "../../apps/desktop/ui/login.rs"]
pub(crate) mod login;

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
#[path = "../../apps/desktop/ui/shortcuts.rs"]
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
