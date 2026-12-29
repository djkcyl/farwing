//! Desktop application modules shared by the native entry points.

pub mod account;
#[cfg(feature = "controller")]
pub(crate) mod device_status;
pub mod i18n;
#[cfg(feature = "controller")]
pub(crate) mod remote_upgrade;
#[cfg(feature = "controller")]
pub(crate) mod ui;
#[cfg(feature = "controller")]
pub(crate) mod wallpaper;
