//! Local support bundles and downloaded remote diagnostics share this profile's destination.

use anyhow::{Context, Result};
use std::path::PathBuf;

mod collect;
#[path = "../../../desktop/diagnostics/export.rs"]
mod export;
pub(crate) use export::{ExportUi, Input, Task, open_folder};

impl Task {
    pub fn start(input: Input, wake: impl FnOnce() + Send + 'static) -> Result<Self> {
        Self::spawn(input, wake, false, ())
    }
}

pub(crate) fn output_directory() -> Result<PathBuf> {
    super::logging::snapshot()
        .context(crate::i18n::t().session.logging_not_ready)?
        .diagnostics_directory()
}

#[cfg(test)]
mod tests;
