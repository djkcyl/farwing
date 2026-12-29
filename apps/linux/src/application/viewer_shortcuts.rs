//! Linux keyboard and file ownership for the shared shortcut profile.
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::viewer_shortcuts::{self as shortcuts, Binding, Runtime, Settings};
pub(crate) use shortcuts::Action;
use std::{path::PathBuf, sync::LazyLock};

#[path = "viewer_shortcuts/linux.rs"]
mod linux;
pub(crate) use linux::WindowShortcuts;
use linux::label as binding_label;
#[path = "viewer_shortcuts/watcher.rs"]
mod watcher;
use watcher::Watcher;

fn check_platform(binding: Binding) -> Result<()> {
    ensure!(linux::supports(binding.key), t().features.shortcut_key_unsupported);
    Ok(())
}

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    let runtime = Runtime::new(check_platform);
    runtime.refresh(path);
    if let Some(bytes) = runtime.snapshot().bytes
        && let Some(settings) = legacy_settings(&bytes)
        && let Err(error) = runtime.save(Some(&bytes), &settings, lock_file)
    {
        tracing::warn!(%error, "could not migrate Linux shortcut settings");
    }
    runtime
});

pub(crate) fn bound(action: Action) -> Option<String> {
    RUNTIME.binding(action).map(binding_label)
}

fn path() -> Result<PathBuf> {
    let base = crate::product::local_data_dir().context(t().viewer.no_local_settings_dir)?;
    Ok(base.join(shortcuts::FILE_NAME))
}

fn lock_file() -> Result<(PathBuf, std::fs::File)> {
    let path = path()?;
    let guard = linux::lock_settings(&path)?;
    Ok((path, guard))
}

// Earlier Linux profiles predate MiniWindow. Leave it unbound so even a
// custom binding for Ctrl+Alt+Shift+M survives the transition.
fn legacy_settings(bytes: &[u8]) -> Option<Settings> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Legacy {
        schema: u8,
        bindings: [Option<Binding>; 4],
    }
    let saved: Legacy = serde_json::from_slice(bytes).ok()?;
    if saved.schema != 1 {
        return None;
    }
    let mut settings = Settings::default();
    settings.bindings[..4].copy_from_slice(&saved.bindings);
    settings.bindings[Action::MiniWindow.index()] = None;
    Some(settings)
}

fn refresh() {
    RUNTIME.refresh(path);
}

#[derive(Default)]
pub(crate) struct Editor {
    draft: Option<Settings>,
    baseline: Option<Settings>,
    expected: Option<Vec<u8>>,
    recording: Option<Action>,
    pending_binding: Option<Binding>,
    pending_unsupported: bool,
    held_modifiers: u8,
    error: Option<String>,
}

impl Editor {
    pub fn cancel_recording(&mut self) {
        self.recording = None;
        self.pending_binding = None;
        self.pending_unsupported = false;
        self.held_modifiers = 0;
    }
    fn finish_recording(&mut self, released: bool) {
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
        refresh();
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
            self.record_linux(ui);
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
