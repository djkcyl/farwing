use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutRowAction {
    None,
    Edit,
    Clear,
    Cancel,
}

pub(crate) fn shortcut_row(
    ui: &mut egui::Ui,
    id: usize,
    label: &str,
    binding: Option<&str>,
    recording: bool,
    pending: Option<&str>,
    last: bool,
) -> ShortcutRowAction {
    use egui::{Align2, FontId, Rect, Sense, pos2};
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::SHORTCUT_ROW_HEIGHT),
        Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.text(
        rect.left_center() + vec2(16.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(theme::BODY),
        TEXT,
    );
    if !last {
        painter.line_segment(
            [
                rect.left_bottom() + vec2(16.0, 0.0),
                rect.right_bottom() - vec2(16.0, 0.0),
            ],
            Stroke::new(0.5, LINE),
        );
    }
    let keys = Rect::from_min_max(
        pos2(
            rect.left() + theme::SHORTCUT_LABEL_WIDTH,
            rect.center().y - 19.0,
        ),
        pos2(rect.right() - 56.0, rect.center().y + 19.0),
    );
    let clear = Rect::from_center_size(
        pos2(rect.right() - 28.0, rect.center().y),
        vec2(COMPACT_HEIGHT, COMPACT_HEIGHT),
    );
    let response = ui
        .interact(keys, ui.id().with((id, "binding")), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            (t().controls.shortcut_change)(label),
        )
    });
    if recording || response.hovered() {
        painter.rect_filled(
            keys,
            theme::CONTROL_RADIUS,
            if recording {
                theme::SELECTED
            } else {
                theme::SURFACE
            },
        );
    }
    if recording {
        painter.rect_stroke(
            keys,
            theme::CONTROL_RADIUS,
            Stroke::new(1.0, ACCENT),
            egui::StrokeKind::Inside,
        );
        painter.text(
            keys.center() + vec2(0.0, -7.0),
            Align2::CENTER_CENTER,
            pending.unwrap_or(t().controls.shortcut_press),
            FontId::proportional(theme::SMALL),
            TEXT,
        );
        painter.text(
            keys.center() + vec2(0.0, 9.0),
            Align2::CENTER_CENTER,
            t().controls.shortcut_esc_cancel,
            FontId::proportional(theme::TINY),
            MUTED,
        );
    } else if let Some(binding) = binding {
        let key_painter = ui.painter_at(keys);
        let caps: Vec<_> = binding
            .split(" + ")
            .map(|key| {
                let galley = key_painter.layout_no_wrap(
                    key.into(),
                    FontId::proportional(theme::SMALL),
                    TEXT,
                );
                let width = (galley.size().x + 16.0).max(28.0);
                (galley, width)
            })
            .collect();
        let total = caps.iter().map(|(_, width)| width).sum::<f32>()
            + 6.0 * caps.len().saturating_sub(1) as f32;
        let mut x = keys.center().x - total * 0.5;
        for (galley, width) in caps {
            let cap = Rect::from_min_size(pos2(x, keys.center().y - 13.0), vec2(width, 26.0));
            key_painter.rect_filled(cap, theme::CONTROL_RADIUS, theme::SURFACE);
            key_painter.rect_stroke(
                cap,
                theme::CONTROL_RADIUS,
                Stroke::new(1.0, LINE),
                egui::StrokeKind::Inside,
            );
            key_painter.galley(cap.center() - galley.size() * 0.5, galley, TEXT);
            x += width + 6.0;
        }
    } else {
        painter.text(
            keys.center(),
            Align2::CENTER_CENTER,
            t().controls.shortcut_unbound,
            FontId::proportional(theme::SMALL),
            MUTED,
        );
    }
    let clear_response = ui
        .scope_builder(egui::UiBuilder::new().max_rect(clear), |ui| {
            ui.add_enabled_ui(binding.is_some(), |ui| {
                close_button(ui, t().controls.shortcut_clear, COMPACT_HEIGHT)
            })
            .inner
        })
        .inner;
    let action = if clear_response.clicked() {
        ShortcutRowAction::Clear
    } else if response.clicked() {
        if recording {
            ShortcutRowAction::Cancel
        } else {
            ShortcutRowAction::Edit
        }
    } else {
        ShortcutRowAction::None
    };
    ui.advance_cursor_after_rect(rect);
    action
}

/// Release text is displayed locally; it never loads remote images or HTML.
pub(crate) fn release_notes(ui: &mut egui::Ui, notes: &str) {
    if notes.trim().is_empty() {
        ui.label(RichText::new(t().controls.no_release_notes).color(MUTED));
        return;
    }
    for line in notes.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            ui.add_space(6.0);
            continue;
        }
        let heading = line.trim_start_matches('#');
        if heading.len() != line.len() && heading.starts_with(' ') {
            ui.add(
                egui::Label::new(RichText::new(heading.trim()).strong().size(theme::BODY))
                    .wrap()
                    .selectable(true),
            );
        } else if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            ui.horizontal_top(|ui| {
                ui.label(RichText::new("•").color(MUTED));
                ui.add(egui::Label::new(item).wrap().selectable(true));
            });
        } else {
            ui.add(egui::Label::new(line).wrap().selectable(true));
        }
    }
}

pub(crate) fn visibility_button(ui: &mut egui::Ui, visible: &mut bool) -> egui::Response {
    let (_, response) = icon_button_area(ui, HEIGHT);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            if *visible {
                t().controls.hide_access_code
            } else {
                t().controls.show_access_code
            },
        )
    });
    if response.clicked() {
        *visible = !*visible;
    }
    let center = response.rect.center();
    let color = if !ui.is_enabled() {
        theme::DISABLED
    } else if response.hovered() || response.has_focus() {
        TEXT
    } else {
        MUTED
    };
    let stroke = Stroke::new(theme::ICON_STROKE, color);
    let points = [
        (-9., 0.),
        (-5., -5.),
        (0., -6.),
        (5., -5.),
        (9., 0.),
        (5., 5.),
        (0., 6.),
        (-5., 5.),
    ]
    .map(|(x, y)| center + vec2(x, y))
    .to_vec();
    ui.painter().add(egui::Shape::closed_line(points, stroke));
    ui.painter().circle_stroke(center, 2.5, stroke);
    if !*visible {
        ui.painter()
            .line_segment([center + vec2(-8., 8.), center + vec2(8., -8.)], stroke);
    }
    response
}

/// A full button target with a vector chevron, independent of font glyphs.
pub fn back_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let text =
        ui.painter()
            .layout_no_wrap(label.into(), egui::FontId::proportional(theme::BODY), TEXT);
    let response = ui.add_sized(
        vec2(text.size().x + 48.0, HEIGHT),
        egui::Button::new("").frame(false),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let center = response.rect.left_center() + vec2(18.0, 0.0);
    let color = ui.style().interact(&response).fg_stroke.color;
    ui.painter().add(egui::Shape::line(
        vec![
            center + vec2(3.0, -5.0),
            center + vec2(-2.0, 0.0),
            center + vec2(3.0, 5.0),
        ],
        Stroke::new(1.6, color),
    ));
    ui.painter().galley(
        response.rect.left_center() + vec2(34.0, -text.size().y / 2.0),
        text,
        color,
    );
    response.on_hover_text(t().controls.back_esc)
}
