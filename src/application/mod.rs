//! Application ownership and module boundaries.

#[cfg(feature = "desktop")]
pub mod app;
pub mod cli;
#[cfg(feature = "controller")]
#[path = "../../apps/desktop/device_status.rs"]
mod device_status;
#[cfg(feature = "controller")]
pub(crate) mod dev_input;
#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) mod dev_camera;
#[cfg(feature = "plugins")]
pub(crate) mod dev_plugins;
#[cfg(feature = "controller")]
pub(crate) mod dev_video;
pub mod bootstrap;
#[cfg(feature = "controller")]
pub mod viewer;
#[cfg(feature = "controller")]
pub(crate) mod viewer_shortcuts;
#[cfg(feature = "controller")]
#[path = "../../apps/desktop/wallpaper/mod.rs"]
pub(crate) mod wallpaper;

#[cfg(feature = "desktop")]
mod windows;
#[cfg(feature = "desktop")]
pub use windows::*;

#[cfg(feature = "host")]
/// The encoder probe of a host, in a process of its own.
pub fn encoder_probe() -> anyhow::Result<()> {
    crate::features::host::desktop::probe_process()
}

#[cfg(feature = "host")]
/// Internal crash-recovery role of the same executable.
pub fn display_recovery(token: &str) -> anyhow::Result<()> {
    crate::features::host::displays::recovery::watch(token)
}
