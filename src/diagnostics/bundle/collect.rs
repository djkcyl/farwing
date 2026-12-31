//! Windows file sharing, service lifetime and hardware inventory for support bundles.
use super::export::{Input, LogFile, Task, cancelled};
use crate::diagnostics::logging;
use crate::platform::windows::host_service::activity::Work;
use anyhow::{Result, ensure};
use farwing_client_core::diagnostics::bundle::{Progress, Step};
use serde_json::json;
use std::{
    fs::{self, OpenOptions},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

static REMOTE_EXPORTING: AtomicBool = AtomicBool::new(false);
struct RemotePermit;
impl Drop for RemotePermit {
    fn drop(&mut self) {
        REMOTE_EXPORTING.store(false, Ordering::Release);
    }
}

impl Task {
    #[cfg(feature = "device-center")]
    pub fn start(input: Input, wake: impl FnOnce() + Send + 'static) -> Result<Self> {
        Self::spawn(input, wake, false, Work::new())
    }

    pub fn remote(input: Input) -> Result<Self> {
        ensure!(
            REMOTE_EXPORTING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "{}",
            crate::i18n::t().session.diag_busy
        );
        Self::spawn(input, || {}, true, (RemotePermit, Work::new()))
    }
}

pub(super) fn create_archive(path: &Path) -> Result<fs::File> {
    Ok(OpenOptions::new().write(true).create_new(true).open(path)?)
}

fn regular(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
}

pub(super) fn collect(
    input: &mut Input,
    snapshot: &logging::Snapshot,
    cancel: &AtomicBool,
    progress: &Mutex<Progress>,
    warnings: &mut Vec<String>,
) -> Result<Vec<LogFile>> {
    let mut roots = vec![snapshot.directory.clone()];
    if let Ok(local) = crate::product::local_data_dir() {
        let path = local.join("logs");
        if path != snapshot.directory {
            roots.push(path);
        }
    }
    if crate::platform::windows::host_service::vault::applies().unwrap_or(false) {
        if let Ok(root) = crate::platform::windows::host_service::vault::root() {
            roots.push(root.join("logs"));
        }
    }
    roots.sort();
    roots.dedup();
    let mut candidates = Vec::new();
    for root in roots {
        cancelled(cancel)?;
        use std::os::windows::fs::MetadataExt;
        if !fs::symlink_metadata(&root)
            .is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0)
        {
            continue;
        }
        let entries = match fs::read_dir(root) {
            Ok(v) => v,
            Err(_) => {
                warnings.push("一个日志目录无法读取".to_owned());
                continue;
            }
        };
        for entry in entries.flatten() {
            cancelled(cancel)?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("farwing-") && name.ends_with(".log") || path == snapshot.file)
                || !regular(&path)
            {
                continue;
            }
            // Directory enumeration can retain a stale (even zero) length while
            // the logger keeps its write handle open. Capture length and identity
            // from a shared read handle, and keep it through rotation/deletion.
            use std::os::windows::fs::OpenOptionsExt;
            match OpenOptions::new()
                .read(true)
                .share_mode(1 | 2 | 4)
                .custom_flags(0x00200000)
                .open(&path)
            {
                Ok(file) => match file.metadata() {
                    Ok(m) if m.is_file() && m.file_attributes() & 0x400 == 0 => {
                        let stamp = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                        candidates.push((stamp, path, m.len(), file));
                    }
                    _ => warnings.push("一个日志快照不可读取或是重解析目标".into()),
                },
                Err(_) => warnings.push("一个日志文件无法读取或已轮转删除".into()),
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.dedup_by(|a, b| a.1 == b.1);
    {
        let mut progress = progress.lock().unwrap_or_else(|e| e.into_inner());
        progress.stage = crate::i18n::t().session.diag_reading_hardware.into();
        progress.step = Step::ReadingHardware;
    }
    // Hardware collection is read-only and does not enumerate windows or capture content.
    if let Ok(h) = crate::platform::device_profile::Hardware::read() {
        input.private_values.push(h.name);
        input.summary["hardware"] =
            json!({"os":h.os,"cpu":h.cpu,"base_board":h.base_board,"memory_mib":h.memory});
    } else {
        warnings.push("硬件摘要读取失败".into());
    }
    cancelled(cancel)?;
    use crate::platform::windows::components::{self, Kind};
    let mut components = serde_json::Map::new();
    for (label, kind) in [
        ("service", Kind::HostService),
        ("input", Kind::InputDriver),
        ("display", Kind::DisplayDriver),
        ("audio", Kind::AudioDriver),
    ] {
        cancelled(cancel)?;
        *progress.lock().unwrap_or_else(|e| e.into_inner()) = Progress {
            stage: crate::i18n::t().session.diag_checking_components.into(),
            step: Step::CheckingComponents,
            completed: components.len() as u64,
            total: 4,
        };
        components.insert(
            label.into(),
            match components::status(kind) {
                Ok(s) => json!({"installed":s.installed,"ready":s.ready,"status":s.label}),
                Err(_) => json!({"status":"unavailable"}),
            },
        );
    }
    input.summary["components"] = components.into();
    for key in ["USERNAME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            input.private_values.push(value);
        }
    }
    Ok(candidates)
}
