//! Shared controls. The application owns the windows, fonts and theme.
#[cfg(feature = "device-center")]
use crate::ui::theme;

pub(crate) mod branding;
pub(crate) mod controls;
pub(crate) mod fonts;
pub(crate) mod shortcuts;

#[cfg(feature = "device-center")]
pub(crate) mod center_icon;
#[cfg(feature = "device-center")]
pub(crate) mod device_list;
#[cfg(feature = "device-center")]
pub(crate) mod device_visuals;
#[cfg(feature = "device-center")]
pub(crate) mod log_settings;
#[cfg(feature = "device-center")]
pub(crate) mod login;
