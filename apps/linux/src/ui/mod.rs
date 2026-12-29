pub(crate) use crate::desktop::ui::{
    branding, center_icon, controls, device_list, log_settings, login,
};
pub(crate) mod fonts;
pub(crate) mod theme;

pub(crate) const ADAPTIVE_LAYOUT: bool = true;
// Viewer and center windows use a single egui context.
pub(crate) const NOTICES_PER_VIEWPORT: bool = true;
