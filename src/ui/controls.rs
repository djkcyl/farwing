//! Windows desktop controls and the shared viewer controls.
#[path = "../../apps/desktop/ui/controls/mod.rs"]
mod shared;
pub(crate) use shared::*;

use super::theme;
#[cfg(feature = "desktop")]
use egui::vec2;
#[cfg(feature = "desktop")]
use theme::{LINE, MUTED, TEXT};

#[cfg(all(feature = "plugins", not(feature = "desktop")))]
pub(crate) use farwing_ui::controls::center::switch;
pub(crate) use farwing_ui::viewer::{
    connection_detail_row, connection_indicator, connection_stage_row, connection_wallpaper,
    viewer_caption_separator, viewer_device_button_width,
};

#[cfg(feature = "desktop")]
mod diagnostics;

#[cfg(feature = "desktop")]
pub(crate) use diagnostics::{
    diagnostics_action, diagnostics_empty, diagnostics_label, diagnostics_row, diagnostics_table,
};
#[cfg(feature = "desktop")]
mod host_notice;
#[cfg(feature = "desktop")]
pub(crate) use host_notice::host_notice;
mod input_rate;
pub(crate) use input_rate::input_rate_warning;

#[cfg(feature = "desktop")]
mod task_status;
#[cfg(feature = "desktop")]
pub(crate) use task_status::task_button_progress;
