use super::*;
use crate::ui::log_settings::LogSettings;

#[derive(Default)]
pub(super) struct LogUi {
    pub(super) export: super::diagnostic_export::ExportUi,
    settings: LogSettings,
}

impl DeviceCenterApp {
    pub(super) fn log_folder_button(&mut self, ui: &mut egui::Ui) {
        self.center_ui.logs.settings.folder_button(ui);
    }

    pub(super) fn logs_page(&mut self, ui: &mut egui::Ui) {
        let LogUi { settings, export } = &mut self.center_ui.logs;
        settings.show_with_header(ui, |ui| export.status(ui, false));
    }
}
