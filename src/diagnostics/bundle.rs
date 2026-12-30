//! Windows bundle export and profile-specific diagnostics directory.
#![cfg(any(feature = "host", feature = "controller"))]

use anyhow::{Context, Result};
use std::path::PathBuf;

#[cfg(feature = "host")]
mod collect;
#[cfg(feature = "host")]
#[path = "../../apps/desktop/diagnostics/export.rs"]
mod export;
#[cfg(feature = "desktop")]
pub(crate) use export::{ExportUi, open_folder};
#[cfg(feature = "host")]
pub(crate) use export::{Input, Task};

pub(crate) fn output_directory() -> Result<PathBuf> {
    super::logging::snapshot()
        .context(crate::i18n::t().session.logging_not_ready)?
        .diagnostics_directory()
}
