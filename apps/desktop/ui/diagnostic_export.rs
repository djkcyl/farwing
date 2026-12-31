use super::{Exported, Input, Task};
use crate::i18n::t;
use crate::ui::theme;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct ExportUi {
    task: Option<Task>,
    result: Option<Exported>,
    error: Option<String>,
}

impl ExportUi {
    pub(crate) fn button(&self, ui: &mut egui::Ui) -> bool {
        let text = &t().settings;
        let running = self.task.is_some();
        let start = ui
            .add_enabled(
                !running,
                egui::Button::new(if running {
                    text.exporting
                } else {
                    text.export_diagnostics
                }),
            )
            .clicked();
        if let Some(task) = &self.task
            && ui.button(t().common.cancel).clicked()
        {
            task.cancel();
        }
        start
    }

    pub(crate) fn start(&mut self, ui: &egui::Ui, input: Input) {
        let text = &t().settings;
        self.error = None;
        self.result = None;
        let ctx = ui.ctx().clone();
        match Task::start(input, move || ctx.request_repaint()) {
            Ok(task) => self.task = Some(task),
            Err(e) => self.error = Some((text.export_failed)(&format!("{e:#}"))),
        }
    }

    /// How the export goes, or how it went: nothing while there is none.
    pub(crate) fn status(&mut self, ui: &mut egui::Ui, show_path: bool) {
        let text = &t().settings;
        if let Some(task) = &self.task {
            match task.receiver.try_recv() {
                Ok(Ok(result)) => {
                    self.result = Some(result);
                    self.task = None;
                }
                Ok(Err(error)) => {
                    self.error = Some(error);
                    self.task = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.error = Some(text.export_interrupted.into());
                    self.task = None;
                }
                Err(_) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                }
            }
        }
        if let Some(result) = &self.result {
            let mut open = false;
            ui.horizontal(|ui| {
                ui.label((text.exported)(result.logs, result.warnings > 0));
                open = ui.link(t().app.open_folder).clicked();
            });
            if show_path {
                ui.add(egui::Label::new(result.path.display().to_string()).selectable(true));
            }
            if open && let Err(e) = super::open_folder(&result.path) {
                self.error = Some(format!("{e:#}"));
            }
        }
        if let Some(task) = &self.task {
            let progress = task.progress();
            ui.add(
                egui::ProgressBar::new(progress.fraction())
                    .animate(progress.total == 0)
                    .text(if progress.total == 0 {
                        progress.stage
                    } else {
                        format!("{} · {:.0}%", progress.stage, progress.fraction() * 100.0)
                    }),
            );
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::RED, error);
        }
    }
}
