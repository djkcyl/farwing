//! Device-center controls with labels supplied by the application.
use super::{ACCENT, HEIGHT, icon_button_area, secondary};
use crate::theme::{self, LINE, MUTED, TEXT};
use egui::{Color32, FontId, RichText, Sense, Stroke, vec2};

pub mod file_icons;
pub mod files;

/// Pages use the whole remaining viewport for both scrolling and content.
/// Preserve page IDs so each page retains independent scrolling state.
/// A page's scrolling body. It runs to the bottom of the window; the end
/// of its contents keeps a margin there.
pub fn page_scroll(id: impl egui::AsIdSalt) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .content_margin(egui::Margin {
            bottom: 24,
            ..egui::Margin::ZERO
        })
}

pub fn paint_file_icon(p: &egui::Painter, r: egui::Rect, color: Color32, folder: bool) {
    let c = r.center();
    let s = Stroke::new(theme::ICON_STROKE, color);
    let points = if folder {
        vec![
            c + vec2(-8., -5.),
            c + vec2(-2., -5.),
            c + vec2(0., -2.),
            c + vec2(8., -2.),
            c + vec2(8., 7.),
            c + vec2(-8., 7.),
            c + vec2(-8., -5.),
        ]
    } else {
        vec![
            c + vec2(-6., -8.),
            c + vec2(2., -8.),
            c + vec2(6., -4.),
            c + vec2(6., 8.),
            c + vec2(-6., 8.),
            c + vec2(-6., -8.),
        ]
    };
    p.add(egui::Shape::line(points, s));
}

pub fn device_status_badge(ui: &mut egui::Ui, rect: egui::Rect, label: &str, color: Color32) {
    ui.painter()
        .rect_filled(rect, theme::CONTROL_RADIUS, color.gamma_multiply(0.09));
    ui.painter()
        .circle_filled(rect.left_center() + vec2(10.0, 0.0), 2.5, color);
    let mut badge = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_max(
                rect.min + vec2(18.0, 2.0),
                rect.max - vec2(4.0, 2.0),
            ))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    badge.add(egui::Label::new(RichText::new(label).size(theme::SMALL).color(color)).truncate());
}

pub fn paint_port_mapping_icon(p: &egui::Painter, rect: egui::Rect, color: Color32) {
    let center = rect.center();
    let scale = rect.width().min(rect.height()) / 20.0;
    let point = |x, y| center + vec2(x, y) * scale;
    let stroke = Stroke::new(theme::ICON_STROKE, color);
    for direction in [1.0, -1.0] {
        let y = -4.0 * direction;
        p.line_segment(
            [point(-8.0 * direction, y), point(8.0 * direction, y)],
            stroke,
        );
        p.add(egui::Shape::line(
            vec![
                point(4.0 * direction, y - 4.0),
                point(8.0 * direction, y),
                point(4.0 * direction, y + 4.0),
            ],
            stroke,
        ));
    }
}

pub fn switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    sized_switch(ui, value, vec2(34.0, 20.0))
}
pub fn service_switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    sized_switch(ui, value, theme::device_center::SERVICE_SWITCH_SIZE)
}
fn sized_switch(ui: &mut egui::Ui, value: &mut bool, size: egui::Vec2) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    ui.painter().rect_filled(
        rect,
        size.y / 2.0,
        if *value { theme::ACCENT } else { theme::LINE },
    );
    ui.painter().circle_filled(
        egui::pos2(
            if *value {
                rect.right() - size.y / 2.0
            } else {
                rect.left() + size.y / 2.0
            },
            rect.center().y,
        ),
        size.y / 2.0 - 3.0,
        theme::TEXT,
    );
    response
}

pub fn paint_keyboard(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let center = rect.center();
    painter.rect_stroke(
        egui::Rect::from_center_size(center, vec2(21.0, 15.0)),
        2.0,
        Stroke::new(1.5, color),
        egui::StrokeKind::Inside,
    );
    for y in [-3.5, 0.0] {
        for x in [-6.0, -2.0, 2.0, 6.0] {
            painter.rect_filled(
                egui::Rect::from_center_size(center + vec2(x, y), vec2(1.8, 1.8)),
                0.0,
                color,
            );
        }
    }
    painter.line_segment(
        [center + vec2(-4.0, 4.0), center + vec2(4.0, 4.0)],
        Stroke::new(1.5, color),
    );
}

pub fn centered_button(label: &str) -> egui::Button<'_> {
    egui::Button::new((egui::Atom::grow(), label, egui::Atom::grow()))
        .gap(0.0)
        .min_size(vec2(64.0, theme::CONTROL_HEIGHT))
}

pub fn centered_primary(label: &str) -> egui::Button<'_> {
    egui::Button::new((
        egui::Atom::grow(),
        RichText::new(label).color(Color32::WHITE),
        egui::Atom::grow(),
    ))
    .gap(0.0)
    .fill(ACCENT)
    .stroke(Stroke::NONE)
    .min_size(vec2(64.0, HEIGHT))
}

pub fn section_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(theme::PANEL_RADIUS)
}

pub fn card() -> egui::Frame {
    section_frame().inner_margin(egui::Margin::symmetric(14, 12))
}

pub fn chip(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.into(), FontId::proportional(theme::TINY), color);
    let (rect, response) = ui.allocate_exact_size(galley.size() + vec2(14.0, 6.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, rect.height() / 2.0, color.gamma_multiply(0.16));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    response
}

pub fn edit_button(ui: &mut egui::Ui, hint: &str, size: f32) -> egui::Response {
    let (rect, response) = icon_button_area(ui, size);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), hint));
    let center = rect.center();
    let color = if response.hovered() { TEXT } else { MUTED };
    let stroke = Stroke::new(theme::ICON_STROKE, color);
    ui.painter().add(egui::Shape::closed_line(
        vec![
            center + vec2(-6.0, 6.0),
            center + vec2(-5.0, 1.0),
            center + vec2(2.0, -6.0),
            center + vec2(6.0, -2.0),
            center + vec2(-1.0, 5.0),
        ],
        stroke,
    ));
    ui.painter()
        .line_segment([center + vec2(0.0, -4.0), center + vec2(4.0, 0.0)], stroke);
    response.on_hover_text(hint)
}

/// An unobtrusive button with the same hover/pressed states as icon controls.
pub fn value_button(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    label: impl Into<egui::WidgetText>,
) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = vec2(0.0, 0.0);
        let disabled = &mut ui.visuals_mut().widgets.noninteractive;
        disabled.weak_bg_fill = Color32::TRANSPARENT;
        disabled.bg_fill = Color32::TRANSPARENT;
        disabled.bg_stroke = Stroke::NONE;
        let inactive = &mut ui.visuals_mut().widgets.inactive;
        inactive.weak_bg_fill = Color32::TRANSPARENT;
        inactive.bg_fill = Color32::TRANSPARENT;
        inactive.bg_stroke = Stroke::NONE;
        ui.add_sized(
            size,
            egui::Button::new((label.into(), egui::Atom::grow())).gap(0.0),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

/// Transient status and optional action share a fixed row without moving the form.
pub fn status_row(ui: &mut egui::Ui, message: &str, color: Color32, action: Option<&str>) -> bool {
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), HEIGHT), egui::Sense::hover());
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    let clicked = action.is_some_and(|label| row.add(secondary(label)).clicked());
    row.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add(egui::Label::new(RichText::new(message).color(color)).truncate())
            .on_hover_text(message);
    });
    clicked
}
