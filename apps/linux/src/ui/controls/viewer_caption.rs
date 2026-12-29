//! Labels for the shared viewer controls follow the current application language.
use crate::i18n::t;
use farwing_ui::viewer::{self, ViewerCaptionIcon};

pub(crate) fn viewer_caption_button(
    ui: &mut egui::Ui,
    icon: ViewerCaptionIcon,
    selected: bool,
    tooltip: &str,
) -> egui::Response {
    let fallback = match icon {
        ViewerCaptionIcon::Minimize => t().controls.minimize,
        ViewerCaptionIcon::Close => t().common.close,
        _ => t().controls.window_actions,
    };
    viewer::viewer_caption_button(ui, icon, selected, tooltip, fallback)
}

pub(crate) fn viewer_device_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    viewer::viewer_device_button(ui, label, t().controls.switch_online_device)
}

pub(crate) fn device_menu_header(ui: &mut egui::Ui, busy: bool) -> bool {
    let text = &t().controls;
    viewer::device_menu_header(ui, busy, text.switch_device, text.refresh_devices)
}
