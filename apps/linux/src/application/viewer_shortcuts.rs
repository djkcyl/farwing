//! Linux keyboard and file ownership for the shared shortcut profile.
use crate::i18n::t;
use anyhow::{Result, ensure};
use farwing_client_core::features::viewer_shortcuts::{
    self as shortcuts, Binding, Runtime, Settings,
};
pub(crate) use shortcuts::Action;
use std::{path::PathBuf, sync::LazyLock};

#[path = "viewer_shortcuts/linux.rs"]
mod linux;
pub(crate) use linux::{record_key, release_bound, shortcut};
use linux::{Capture, label as binding_label};
use crate::desktop::viewer_shortcuts as profile;
use profile::path;
pub(crate) use profile::{Watcher, fullscreen_hint};

fn check_platform(binding: Binding) -> Result<()> {
    ensure!(
        linux::supports(binding.key),
        t().features.shortcut_key_unsupported
    );
    Ok(())
}

pub(crate) static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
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

#[path = "../../../desktop/shortcut_editor.rs"]
mod editor;
pub(crate) use editor::Editor;
