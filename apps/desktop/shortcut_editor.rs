//! Profile-backed shortcut editing; each window system records its own key events.
use super::{Action, Binding, RUNTIME, Settings, binding_label, lock_file};
use crate::i18n::t;

#[derive(Default)]
pub(crate) struct Editor {
    draft: Option<Settings>,
    baseline: Option<Settings>,
    expected: Option<Vec<u8>>,
    pub(super) recording: Option<Action>,
    pub(super) pending_binding: Option<Binding>,
    pub(super) pending_unsupported: bool,
    pub(super) held_modifiers: u8,
    #[cfg(windows)]
    capture: Option<super::Capture>,
    pub(super) error: Option<String>,
}

impl Editor {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn cancel_recording(&mut self) {
        #[cfg(windows)]
        self.capture.take();
        self.recording = None;
        self.pending_binding = None;
        self.pending_unsupported = false;
        self.held_modifiers = 0;
    }
    pub(super) fn finish_recording(&mut self, released: bool) {
        if !released {
            return;
        }
        let Some(action) = self.recording else {
            return;
        };
        if let Some(binding) = self.pending_binding {
            self.draft.as_mut().unwrap().bindings[action.index()] = Some(binding);
            self.error = None;
            self.cancel_recording();
        } else if self.pending_unsupported {
            self.pending_unsupported = false;
            self.error = Some(t().features.shortcut_key_unsupported.into());
        }
    }
    fn reload(&mut self) {
        self.cancel_recording();
        let snapshot = RUNTIME.snapshot();
        self.draft = Some(snapshot.settings.clone());
        self.baseline = Some(snapshot.settings);
        self.expected = snapshot.bytes;
        self.error = snapshot.error;
    }
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        if self.recording.is_none()
            && self.draft.is_some()
            && self.draft == self.baseline
            && RUNTIME.changed_since(self.expected.as_deref())
        {
            self.reload();
        }
        if self.draft.is_none() {
            self.reload();
        }
        if !ui.input(|i| i.viewport().focused.unwrap_or(false)) {
            self.cancel_recording();
        }
        if self.recording.is_some() {
            self.record(ui);
        }
        egui::Frame::new()
            .stroke(egui::Stroke::new(1.0, crate::ui::theme::LINE))
            .corner_radius(crate::ui::theme::PANEL_RADIUS)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.set_width(ui.available_width());
                for (index, &action) in Action::ALL.iter().enumerate() {
                    let binding =
                        self.draft.as_ref().unwrap().bindings[action.index()].map(binding_label);
                    match crate::ui::controls::shortcut_row(
                        ui,
                        index,
                        action.label(),
                        binding.as_deref(),
                        self.recording == Some(action),
                        self.pending_binding
                            .filter(|_| self.recording == Some(action))
                            .map(binding_label)
                            .as_deref(),
                        index + 1 == Action::ALL.len(),
                    ) {
                        crate::ui::controls::ShortcutRowAction::None => {}
                        crate::ui::controls::ShortcutRowAction::Edit => {
                            self.cancel_recording();
                            self.recording = Some(action);
                            #[cfg(windows)]
                            {
                                self.capture = Some(super::Capture::begin());
                            }
                            self.error = None;
                        }
                        crate::ui::controls::ShortcutRowAction::Cancel => self.cancel_recording(),
                        crate::ui::controls::ShortcutRowAction::Clear => {
                            self.draft.as_mut().unwrap().bindings[action.index()] = None;
                            self.cancel_recording();
                            self.error = None;
                        }
                    }
                }
            });
        ui.add_space(16.0);
        let validation = if self.recording.is_none() {
            RUNTIME
                .validate(self.draft.as_ref().unwrap())
                .err()
                .map(|e| e.to_string())
        } else {
            None
        };
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "shortcut-settings-error",
            t().viewer.shortcut_settings,
            crate::ui::controls::DialogIcon::Error,
            validation.as_deref().or(self.error.as_deref()),
        );
        let dirty = self.draft != self.baseline;
        ui.horizontal(|ui| {
            if ui
                .add(crate::ui::controls::quiet_button(
                    t().viewer.restore_defaults,
                ))
                .clicked()
            {
                self.cancel_recording();
                self.draft = Some(Settings::default());
                self.error = None;
            }
            if dirty {
                ui.label(
                    egui::RichText::new(t().viewer.unsaved)
                        .size(crate::ui::theme::SMALL)
                        .color(crate::ui::theme::MUTED),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        validation.is_none()
                            && self.recording.is_none()
                            && (dirty || self.error.is_some()),
                        crate::ui::controls::primary(t().viewer.save_changes),
                    )
                    .clicked()
                {
                    match RUNTIME.save(
                        self.expected.as_deref(),
                        self.draft.as_ref().unwrap(),
                        lock_file,
                    ) {
                        Ok(()) => self.reload(),
                        Err(e) => self.error = Some(e.to_string()),
                    }
                }
                if (dirty || self.recording.is_some())
                    && ui
                        .add(crate::ui::controls::secondary(t().viewer.discard_changes))
                        .clicked()
                {
                    self.reload();
                }
                if self.error.is_some()
                    && ui
                        .add(crate::ui::controls::secondary(t().viewer.reload))
                        .clicked()
                {
                    self.reload();
                }
            });
        });
    }
}
