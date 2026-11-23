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

pub(crate) fn connection_details_header(ui: &mut egui::Ui, elapsed: &str) -> bool {
    let text = &t().controls;
    viewer::connection_details_header(ui, elapsed, text.connection_details, text.hide_details)
}

pub(crate) fn screen_tab(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    pending: bool,
    draggable: bool,
    closable: bool,
    camera: bool,
) -> (egui::Response, bool) {
    viewer::screen_tab(
        ui,
        label,
        selected,
        pending,
        draggable,
        closable.then_some(t().controls.close_virtual_screen),
        camera,
    )
}

pub(crate) fn screen_add(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    viewer::screen_add(ui, enabled, t().controls.add_virtual_screen)
}

fn paint_mouse(painter: &egui::Painter, center: egui::Pos2, stroke: egui::Stroke) {
    let body = egui::Rect::from_center_size(center, egui::vec2(11.0, 16.0));
    painter.rect_stroke(body, 5.0, stroke, egui::StrokeKind::Inside);
    painter.line_segment(
        [
            center + egui::vec2(0.0, -6.0),
            center + egui::vec2(0.0, -2.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-4.5, -1.0),
            center + egui::vec2(4.5, -1.0),
        ],
        stroke,
    );
}
