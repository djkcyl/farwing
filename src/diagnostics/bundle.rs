//! Windows bundle export and profile-specific diagnostics directory.
#![cfg(any(feature = "host", feature = "controller"))]

use anyhow::{Context, Result};
use std::path::PathBuf;

#[cfg(feature = "host")]
mod export;
#[cfg(feature = "desktop")]
pub(crate) use export::{Exported, open_folder};
#[cfg(feature = "host")]
pub(crate) use export::{Input, Task};

#[cfg(feature = "host")]
pub(crate) use farwing_client_core::diagnostics::bundle::{ARCHIVE_LIMIT, Progress, Step};

pub(crate) fn output_directory() -> Result<PathBuf> {
    let snapshot =
        super::logging::snapshot().context(crate::i18n::t().session.logging_not_ready)?;
    Ok(snapshot
        .directory
        .parent()
        .context(crate::i18n::t().session.diag_output_folder_invalid)?
        .join("diagnostics"))
}
