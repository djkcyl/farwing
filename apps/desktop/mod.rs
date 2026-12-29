//! Desktop application modules shared by the native entry points.

pub mod account;
#[cfg(feature = "controller")]
pub(crate) mod controller;
#[cfg(feature = "controller")]
pub(crate) mod device_status;
pub(crate) mod diagnostics {
    pub mod logging;
    #[cfg(feature = "controller")]
    pub(crate) mod remote;
}
#[cfg(feature = "controller")]
pub(crate) mod media {
    pub(crate) mod decoder_output;
}
#[cfg(feature = "device-center")]
pub(crate) mod port_mapping {
    pub(crate) mod window;
}
pub mod product;
#[cfg(feature = "device-center")]
pub(crate) mod file_transfer {
    pub(crate) mod window;
}
pub mod i18n;
#[cfg(feature = "controller")]
pub(crate) mod remote_upgrade;
pub mod transport;
#[cfg(feature = "controller")]
pub(crate) mod ui;
#[cfg(feature = "device-center")]
pub(crate) mod updates;
#[cfg(feature = "controller")]
pub(crate) mod viewer;
#[cfg(feature = "controller")]
pub(crate) mod viewer_shortcuts;
#[cfg(feature = "controller")]
pub(crate) mod wallpaper;
