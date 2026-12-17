//! Shared control appearance for the center, viewer menus and node editor.
use super::theme::{self, HOVER, LINE, MUTED, TEXT};
use crate::i18n::t;
use egui::{Color32, FontId, RichText, Sense, Stroke, vec2};
mod audio_quality;
#[cfg(all(windows, feature = "desktop"))]
mod diagnostics;
#[cfg(feature = "desktop")]
pub(crate) use audio_quality::audio_quality;
pub(crate) use audio_quality::{
    audio_quality_segments, remote_audio_quality, remote_audio_quality_inline,
};
mod dialogs;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use diagnostics::{
    diagnostics_action, diagnostics_empty, diagnostics_label, diagnostics_row, diagnostics_table,
};
#[cfg(all(windows, feature = "desktop"))]
mod host_notice;
#[cfg(feature = "desktop")]
pub(crate) use host_notice::host_notice;
mod input_rate;
#[cfg(windows)]
pub(crate) use input_rate::input_rate_warning;
mod notices;
#[cfg(feature = "desktop")]
pub(crate) use notices::observe_form_notice;
pub(crate) use notices::{
    clear_notice, notice, notice_answer, notice_with_action, observe_notice, observe_notice_action,
    progress_notice, show_notices,
};
#[cfg(feature = "desktop")]
pub(crate) mod file_icons;
#[cfg(feature = "desktop")]
pub(crate) mod files;
pub(crate) use dialogs::{DialogAction, DialogIcon, dialog_actions, dialog_header};
#[cfg(feature = "desktop")]
mod mapping;
mod performance;
mod updates;
mod viewer_caption;
pub(crate) use farwing_ui::controls::*;
pub(crate) use farwing_ui::viewer::{
    AnnotationIcon, ViewerCaptionIcon, connection_detail_row, connection_indicator,
    connection_stage_row, connection_wallpaper, device_menu_row, paint_annotation_icon,
    viewer_caption_separator, viewer_device_button_width, viewer_participants_button,
};
#[cfg(feature = "desktop")]
pub(crate) use mapping::{
    MappingRow, MappingRowAction, mapping_empty, mapping_row, mapping_table_header,
};
pub(crate) use performance::{
    PerformanceTrace, metric_pair, metric_pair_colored, performance_frame, performance_header,
    performance_trace,
};
pub(crate) use updates::update_actions;
pub(crate) use viewer_caption::{
    connection_details_header, device_menu_header, screen_add, screen_tab, viewer_caption_button,
    viewer_device_button,
};

#[cfg(feature = "desktop")]
/// Pages use the whole remaining viewport for both scrolling and content.
/// Preserve page IDs so each page retains independent scrolling state.
/// A page's scrolling body. It runs to the bottom of the window; the end
/// of its contents keeps a margin there.
pub(crate) fn page_scroll(id: impl egui::AsIdSalt) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .content_margin(egui::Margin {
            bottom: 24,
            ..egui::Margin::ZERO
        })
}

#[cfg(feature = "desktop")]
pub(crate) fn paint_file_icon(p: &egui::Painter, r: egui::Rect, color: Color32, folder: bool) {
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

#[cfg(feature = "desktop")]
pub(crate) fn device_status_badge(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    label: &str,
    color: Color32,
) {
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

#[cfg(feature = "desktop")]
pub(crate) fn paint_port_mapping_icon(p: &egui::Painter, rect: egui::Rect, color: Color32) {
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

#[cfg(any(feature = "desktop", feature = "plugins"))]
pub(crate) fn switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    sized_switch(ui, value, vec2(34.0, 20.0))
}
#[cfg(feature = "desktop")]
pub(crate) fn service_switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    sized_switch(ui, value, theme::SERVICE_SWITCH_SIZE)
}
#[cfg(any(feature = "desktop", feature = "plugins"))]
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

#[cfg(feature = "desktop")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutRowAction {
    None,
    Edit,
    Clear,
    Cancel,
}

#[cfg(feature = "desktop")]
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

#[cfg(feature = "desktop")]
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

#[cfg(feature = "desktop")]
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

#[cfg(feature = "desktop")]
pub(crate) fn centered_button(label: &str) -> egui::Button<'_> {
    egui::Button::new((egui::Atom::grow(), label, egui::Atom::grow()))
        .gap(0.0)
        .min_size(vec2(64.0, theme::CONTROL_HEIGHT))
}

#[cfg(feature = "desktop")]
pub(crate) fn centered_primary(label: &str) -> egui::Button<'_> {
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

#[cfg(feature = "desktop")]
pub(crate) fn section_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(theme::PANEL_RADIUS)
}

#[cfg(feature = "desktop")]
pub(crate) fn card() -> egui::Frame {
    section_frame().inner_margin(egui::Margin::symmetric(14, 12))
}

pub(crate) fn chip(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        text.into(),
        FontId::proportional(theme::TINY),
        color,
    );
    let (rect, response) =
        ui.allocate_exact_size(galley.size() + vec2(14.0, 6.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, rect.height() / 2.0, color.gamma_multiply(0.16));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    response
}

#[cfg(feature = "desktop")]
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

#[cfg(feature = "desktop")]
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

#[cfg(feature = "desktop")]
pub(crate) fn edit_button(ui: &mut egui::Ui, hint: &str, size: f32) -> egui::Response {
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

#[cfg(feature = "desktop")]
/// An unobtrusive button with the same hover/pressed states as icon controls.
pub(crate) fn value_button(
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

#[cfg(feature = "desktop")]
/// Transient status and optional action share a fixed row without moving the form.
pub(crate) fn status_row(
    ui: &mut egui::Ui,
    message: &str,
    color: Color32,
    action: Option<&str>,
) -> bool {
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

/// Keep setting edits inside the same menu row, without adding a button footer.
pub fn setting_row(
    ui: &mut egui::Ui,
    label: &str,
    detail: &str,
    edited: bool,
    pending: bool,
) -> (egui::Response, bool, bool) {
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::MENU_HEIGHT),
        egui::Sense::hover(),
    );
    let actions_width = if edited || pending {
        2.0 * COMPACT_HEIGHT + 4.0
    } else {
        0.0
    };
    let mut row = ui.new_child(egui::UiBuilder::new().id_salt(("setting", label)).max_rect(
        egui::Rect::from_min_max(rect.min, rect.right_bottom() - vec2(actions_width, 0.0)),
    ));
    let response = menu_row(&mut row, label, detail, None, true, !edited && !pending);
    if !edited && !pending {
        return (response, false, false);
    }
    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("setting-actions", label))
            .max_rect(egui::Rect::from_min_max(
                rect.right_top() - vec2(actions_width, 0.0),
                rect.max,
            ))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 4.0;
    let cancel = close_button(
        &mut actions,
        &if edited {
            (t().controls.undo_setting)(label)
        } else {
            t().controls.stop_waiting.into()
        },
        COMPACT_HEIGHT,
    )
    .clicked();
    let apply = if edited {
        let response = actions.add_sized(
            vec2(COMPACT_HEIGHT, COMPACT_HEIGHT),
            egui::Button::new("")
                .fill(theme::SELECTED)
                .stroke(Stroke::NONE),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                actions.is_enabled(),
                (t().controls.apply_setting)(label),
            )
        });
        let center = response.rect.center();
        actions.painter().line(
            vec![
                center + vec2(-4.0, 0.0),
                center + vec2(-1.0, 3.0),
                center + vec2(5.0, -3.0),
            ],
            Stroke::new(1.6, ACCENT),
        );
        response
            .on_hover_text((t().controls.apply_setting)(label))
            .clicked()
    } else {
        actions.add_sized(
            vec2(COMPACT_HEIGHT, COMPACT_HEIGHT),
            egui::Spinner::new().size(16.0).color(MUTED),
        );
        false
    };
    (response, apply, cancel)
}
mod annotation;
mod annotation_color;
pub(crate) use annotation::{
    annotation_board, annotation_button, annotation_clear_dialog, annotation_color,
    annotation_frame, annotation_header, annotation_tool_button, annotation_tool_frame,
    annotation_width,
};

#[cfg(all(windows, feature = "desktop"))]
mod task_status;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use task_status::task_button_progress;
