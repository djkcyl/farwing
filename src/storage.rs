//! Resolve the active profile here. Record formats and atomic I/O are shared.
#[cfg(feature = "host")]
pub(crate) use farwing_client_core::storage::{read, write};
#[cfg(any(feature = "desktop", feature = "plugins"))]
pub(crate) use farwing_client_core::storage::write_bytes;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use farwing_client_core::storage::{read_bytes, remove};
#[cfg(all(test, target_os = "linux", feature = "controller"))]
pub(crate) use farwing_client_core::storage::remove;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// `relative` inside this profile's data directory.
pub(crate) fn path(relative: impl AsRef<Path>) -> Result<PathBuf> {
    Ok(crate::product::local_data_dir()?.join(relative))
}
