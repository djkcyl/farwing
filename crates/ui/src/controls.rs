//! Appearance and sizing shared by the viewer and device center.
use crate::theme::{self, HOVER, LINE, MUTED, SURFACE, TEXT};
use egui::{Color32, RichText, Stroke, vec2};
pub mod center;
mod inputs;
pub use inputs::{number_input, singleline};

pub const HEIGHT: f32 = theme::CONTROL_HEIGHT;
pub const COMPACT_HEIGHT: f32 = theme::COMPACT_HEIGHT;
pub const ACCENT: Color32 = theme::ACCENT;

pub fn quiet_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).size(theme::SMALL).color(MUTED))
        .frame(false)
        .min_size(vec2(84.0, HEIGHT))
}

pub fn configure(style: &mut egui::Style, height: f32) {
    theme::typography(style, height);
    style.drag_value_text_style = egui::TextStyle::Body;
    style.spacing.interact_size.y = height;
    style.spacing.button_padding = if height >= HEIGHT {
        vec2(12.0, 6.0)
    } else {
        vec2(8.0, 4.0)
    };
    style.visuals.extreme_bg_color = theme::SIDEBAR;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.weak_text_color = Some(MUTED);
    style.visuals.selection.bg_fill = theme::SELECTION;
    style.visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    for widgets in [
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.open,
    ] {
        widgets.bg_fill = SURFACE;
        widgets.weak_bg_fill = SURFACE;
        widgets.bg_stroke = Stroke::new(1.0, LINE);
        widgets.fg_stroke.color = TEXT;
        widgets.corner_radius = theme::CONTROL_RADIUS.into();
    }
    let hovered = &mut style.visuals.widgets.hovered;
    hovered.bg_fill = theme::HOVER;
    hovered.weak_bg_fill = hovered.bg_fill;
    hovered.bg_stroke = Stroke::new(1.0, theme::BORDER_FOCUS);
    hovered.fg_stroke.color = TEXT;
    hovered.corner_radius = theme::CONTROL_RADIUS.into();
    let active = &mut style.visuals.widgets.active;
    active.bg_fill = ACCENT;
    active.weak_bg_fill = theme::ACTIVE;
    active.bg_stroke = Stroke::new(1.0, ACCENT);
    active.fg_stroke.color = TEXT;
    active.corner_radius = theme::CONTROL_RADIUS.into();
}

pub fn dialog_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::BG)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(theme::PANEL_RADIUS)
        .inner_margin(egui::Margin::same(theme::DIALOG_MARGIN))
}

pub fn primary(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(Color32::WHITE))
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .min_size(vec2(64.0, HEIGHT))
}

pub fn paint_close(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let center = rect.center();
    let stroke = Stroke::new(1.4, color);
    for sign in [-1.0, 1.0] {
        painter.line_segment(
            [
                center + vec2(-4.5, -4.5 * sign),
                center + vec2(4.5, 4.5 * sign),
            ],
            stroke,
        );
    }
}

pub fn icon_button_area(ui: &mut egui::Ui, size: f32) -> (egui::Rect, egui::Response) {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    if ui.is_enabled()
        && (response.hovered() || response.is_pointer_button_down_on() || response.has_focus())
    {
        ui.painter().rect(
            rect,
            theme::CONTROL_RADIUS,
            visuals.weak_bg_fill,
            if response.has_focus() {
                visuals.bg_stroke
            } else {
                Stroke::NONE
            },
            egui::StrokeKind::Inside,
        );
    }
    (
        rect,
        response.on_hover_cursor(egui::CursorIcon::PointingHand),
    )
}

pub fn close_button(ui: &mut egui::Ui, hint: &str, size: f32) -> egui::Response {
    let (rect, response) = icon_button_area(ui, size);
    paint_close(
        ui.painter(),
        rect,
        if !ui.is_enabled() {
            theme::DISABLED
        } else if response.hovered() {
            TEXT
        } else {
            MUTED
        },
    );
    response.on_hover_text(hint)
}

pub fn audio_output_button(ui: &mut egui::Ui, hint: &str, size: f32) -> egui::Response {
    let (rect, response) = icon_button_area(ui, size);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), hint));
    let color = if !ui.is_enabled() {
        theme::DISABLED
    } else if response.hovered() {
        TEXT
    } else {
        MUTED
    };
    paint_headphones(ui.painter(), rect, color);
    response.on_hover_text(hint)
}

pub fn paint_headphones(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let center = rect.center();
    let stroke = Stroke::new(theme::ICON_STROKE, color);
    let band = (0..=20)
        .map(|step| {
            let angle = std::f32::consts::PI * (1.0 + step as f32 / 20.0);
            center + vec2(6.0 * angle.cos(), 6.0 * angle.sin() - 1.0)
        })
        .collect();
    painter.add(egui::Shape::line(band, stroke));
    // Join the band at each earcup's top center, away from its rounded corners.
    for x in [-6.0, 6.0] {
        painter.rect_stroke(
            egui::Rect::from_center_size(center + vec2(x, 2.5), vec2(4.0, 7.0)),
            1.0,
            stroke,
            egui::StrokeKind::Middle,
        );
    }
}

/// Standard viewer menu row, shared by setting pages and their choice lists.
pub fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    detail: &str,
    selected: Option<bool>,
    enabled: bool,
    more: bool,
) -> egui::Response {
    let enabled = enabled && ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::MENU_HEIGHT),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    if selected == Some(true) || (response.hovered() && enabled) {
        ui.painter().rect_filled(
            rect,
            theme::CONTROL_RADIUS,
            if selected == Some(true) {
                theme::SELECTED
            } else {
                HOVER
            },
        );
    }
    let color = if enabled || selected == Some(true) {
        TEXT
    } else {
        theme::DISABLED
    };
    if selected == Some(true) {
        let origin = rect.left_center() + vec2(13.0, 0.0);
        let stroke = Stroke::new(1.5, ACCENT);
        ui.painter()
            .line_segment([origin + vec2(-3.0, 0.0), origin + vec2(-0.5, 2.5)], stroke);
        ui.painter()
            .line_segment([origin + vec2(-0.5, 2.5), origin + vec2(4.5, -3.0)], stroke);
    }
    let label_left = rect.left() + if selected.is_some() { 28.0 } else { 10.0 };
    let detail_color = if enabled || selected == Some(true) {
        MUTED
    } else {
        theme::DISABLED
    };
    let mut detail_job = egui::text::LayoutJob::simple_singleline(
        detail.to_owned(),
        egui::FontId::proportional(theme::SMALL),
        detail_color,
    );
    detail_job.wrap.max_width = rect.width() * 0.5;
    detail_job.wrap.max_rows = 1;
    detail_job.wrap.break_anywhere = true;
    let detail_galley = ui.painter().layout_job(detail_job);
    let detail_width = detail_galley.size().x;
    let label_width =
        (rect.right() - label_left - detail_width - if more { 36.0 } else { 20.0 }).max(0.0);
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_owned(),
        egui::FontId::proportional(theme::COMPACT_TEXT),
        color,
    );
    job.wrap.max_width = label_width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    // A label or detail cut short (longer translations) shows in full on hover.
    let elided = galley.elided || detail_galley.elided;
    ui.painter().galley(
        egui::pos2(label_left, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    ui.painter().galley(
        rect.right_center()
            - vec2(
                (if more { 26.0 } else { 10.0 }) + detail_width,
                detail_galley.size().y / 2.0,
            ),
        detail_galley,
        if enabled || selected == Some(true) {
            MUTED
        } else {
            theme::DISABLED
        },
    );
    if more {
        let center = rect.right_center() - vec2(12.0, 0.0);
        let stroke = Stroke::new(1.1, MUTED);
        ui.painter()
            .line_segment([center + vec2(-2.0, -3.5), center + vec2(1.5, 0.0)], stroke);
        ui.painter()
            .line_segment([center + vec2(1.5, 0.0), center + vec2(-2.0, 3.5)], stroke);
    }
    if elided {
        return response.on_hover_ui(|ui| {
            ui.label(label);
            if !detail.is_empty() {
                ui.label(RichText::new(detail).color(MUTED));
            }
        });
    }
    response
}

pub fn secondary(label: &str) -> egui::Button<'_> {
    egui::Button::new(label).min_size(vec2(64.0, HEIGHT))
}
