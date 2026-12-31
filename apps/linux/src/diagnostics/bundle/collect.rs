//! Snapshot only regular log segments created by the active profile's logger.
use super::export::{Input, LogFile, cancelled};
use crate::diagnostics::logging;
use anyhow::{Result, ensure};
use farwing_client_core::diagnostics::bundle::{Progress, Step};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Mutex, atomic::AtomicBool},
    time::SystemTime,
};

pub(super) fn create_archive(path: &Path) -> Result<fs::File> {
    let directory = path
        .parent()
        .expect("archive under the diagnostics directory");
    ensure!(
        fs::symlink_metadata(directory)?.is_dir(),
        "{}",
        crate::i18n::t().session.diag_output_folder_invalid
    );
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

pub(super) fn collect(
    input: &mut Input,
    snapshot: &logging::Snapshot,
    cancel: &AtomicBool,
    progress: &Mutex<Progress>,
    warnings: &mut Vec<String>,
) -> Result<Vec<LogFile>> {
    // The logger canonicalizes both directories. A redirected logs directory
    // must not expand the export to a different profile or arbitrary files.
    ensure!(
        snapshot.managed
            && snapshot
                .config
                .parent()
                .is_some_and(|base| base.join("logs") == snapshot.directory)
            && fs::symlink_metadata(&snapshot.directory)?.is_dir(),
        "{}",
        crate::i18n::t().session.log_folder_unresolved
    );
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&snapshot.directory)? {
        cancelled(cancel)?;
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(logging::managed_name)
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let path = entry.path();
        // Rotation can change the path. Validate the handle we actually read.
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(_) => {
                warnings.push("一个日志文件无法读取或已轮转删除".into());
                continue;
            }
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            continue;
        }
        let stamp = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((stamp, path, meta.len(), file));
    }
    candidates.sort_by_key(|file| std::cmp::Reverse(file.0));
    cancelled(cancel)?;
    *progress.lock().unwrap_or_else(|e| e.into_inner()) = Progress {
        stage: crate::i18n::t().session.diag_reading_hardware.into(),
        step: Step::ReadingHardware,
        ..Progress::default()
    };
    match crate::platform::device_profile::Hardware::read() {
        Ok(hardware) => {
            input.private_values.push(hardware.name);
            input.summary["hardware"] = serde_json::json!({"os": hardware.os});
        }
        Err(_) => warnings.push("硬件摘要读取失败".into()),
    }
    for key in ["USER", "LOGNAME", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            input.private_values.push(value);
        }
    }
    Ok(candidates)
}
