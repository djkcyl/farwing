//! Desktop application modules shared by the native entry points.

pub mod account;
#[cfg(feature = "controller")]
pub(crate) mod controller;
#[cfg(feature = "controller")]
pub(crate) mod device_status;
pub mod i18n;
#[cfg(feature = "controller")]
pub(crate) mod remote_upgrade;
pub mod transport;
#[cfg(feature = "controller")]
pub(crate) mod ui;
#[cfg(feature = "controller")]
pub(crate) mod viewer;
#[cfg(feature = "controller")]
pub(crate) mod wallpaper;
