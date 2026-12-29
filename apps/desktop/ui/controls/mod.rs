//! Localized controls shared by the center and viewer.
use crate::i18n::t;
use crate::ui::theme::{self, HOVER, LINE, MUTED, TEXT};
use egui::{Color32, RichText, Stroke, vec2};

mod annotation;
mod annotation_color;
mod audio_quality;
mod dialogs;
mod notices;
mod performance;
mod updates;
mod viewer_caption;

pub(crate) use annotation::{
    annotation_board, annotation_button, annotation_clear_dialog, annotation_color,
    annotation_frame, annotation_header, annotation_tool_button, annotation_tool_frame,
    annotation_width,
};
pub(crate) use audio_quality::{
    audio_quality_segments, remote_audio_quality, remote_audio_quality_inline,
};
pub(crate) use dialogs::{DialogAction, DialogIcon, dialog_actions, dialog_header};
pub(crate) use farwing_ui::controls::*;
pub(crate) use farwing_ui::viewer::{
    AnnotationIcon, ViewerCaptionIcon, device_menu_row, paint_annotation_icon,
    viewer_participants_button,
};
pub(crate) use notices::{
    clear_notice, notice, notice_answer, notice_with_action, observe_notice, observe_notice_action,
    progress_notice, show_notices,
};
pub(crate) use performance::{
    PerformanceTrace, metric_pair, metric_pair_colored, performance_frame, performance_header,
    performance_trace,
};
pub(crate) use updates::update_actions;
#[cfg(windows)]
pub(crate) use viewer_caption::{connection_details_header, screen_add, screen_tab};
pub(crate) use viewer_caption::{device_menu_header, viewer_caption_button, viewer_device_button};

#[cfg_attr(windows, cfg(feature = "desktop"))]
mod device_center;
#[cfg_attr(windows, cfg(feature = "desktop"))]
mod mapping;
#[cfg(windows)]
#[cfg(feature = "desktop")]
pub(crate) use audio_quality::audio_quality;
#[cfg_attr(windows, cfg(feature = "desktop"))]
pub(crate) use device_center::*;
#[cfg_attr(windows, cfg(feature = "desktop"))]
pub(crate) use farwing_ui::controls::center::*;
#[cfg_attr(windows, cfg(feature = "desktop"))]
pub(crate) use mapping::{
    MappingRow, MappingRowAction, mapping_empty, mapping_row, mapping_table_header,
};
#[cfg(windows)]
#[cfg(feature = "desktop")]
pub(crate) use notices::observe_form_notice;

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
