//! Destination for downloaded remote diagnostics.

use anyhow::{Context, Result};
use std::path::PathBuf;

pub(crate) fn open_folder(path: &std::path::Path) -> Result<()> {
    let parent = path.parent().context(crate::i18n::t().session.diag_path_invalid)?;
    super::logging::open_folder(parent)
}

pub(crate) fn output_directory() -> Result<PathBuf> {
    let snapshot =
        super::logging::snapshot().context(crate::i18n::t().session.logging_not_ready)?;
    Ok(snapshot
        .directory
        .parent()
        .context(crate::i18n::t().session.diag_output_folder_invalid)?
        .join("diagnostics"))
}
