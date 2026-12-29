//! Local FILE v2 operations for either role, and the controller's history.
use super::{
    model::{FileEntry, FileInfo, PartialFile},
    plan::{self, Holding},
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    fs::File,
    future::Future,
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[cfg(all(test, feature = "controller"))]
mod tests;

pub enum Change {
    Create(String),
    Rename(String),
    Delete { recursive: bool },
}

impl Change {
    /// Remote operations and local Windows operations use FILE v2 names.
    pub fn validate_wire(&self, path: &str) -> Result<()> {
        if let Self::Create(name) | Self::Rename(name) = self {
            ensure!(
                plan::safe_relative(name)?.components().count() == 1,
                "{}",
                t().features.transfer_name_has_path
            );
        }
        if !matches!(self, Self::Create(_)) {
            let target = path.trim_end_matches(['\\', '/']);
            ensure!(
                !target.is_empty() && !target.ends_with(':'),
                "{}",
                t().features.transfer_cannot_change_drive_root
            );
        }
        Ok(())
    }
}

/// A download selects the destination itself or a single (possibly renamed)
/// folder under it. The backend supplies the normalized local paths.
pub fn resume_child<'a>(destination: &Path, selected: &'a Path) -> Result<Option<&'a OsStr>> {
    let outside = t().features.transfer_location_outside;
    let relative = selected.strip_prefix(destination).context(outside)?;
    let mut parts = relative.components();
    match (parts.next(), parts.next()) {
        (None, None) => Ok(None),
        (Some(Component::Normal(name)), None) => Ok(Some(name)),
        _ => anyhow::bail!(outside),
    }
}

/// Implementations validate paths and keep any directory leases in `Receiving`
/// until the completed file has been committed.
pub trait LocalFiles: 'static {
    /// Kept for the entire download; only its path is persisted.
    type DownloadRoot: AsRef<Path> + Clone + Send + Sync + 'static;
    type Receiving: Send + 'static;

    fn list(path: &str) -> Result<Vec<FileEntry>>;
    /// Validate both the local path and the new name under native rules.
    fn change(path: &str, action: Change, stop: &CancellationToken) -> Result<()>;
    /// Downloads to the same destination choose duplicate names serially.
    fn destination_key(path: &str) -> String;

    fn scan(source: &Path, stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)>;
    fn open_source(root: &Path, item: &FileInfo) -> Result<File>;

    fn download_exists(dest: &Path, relative: &Path) -> Result<bool>;
    fn download_root(dest: &Path, folder: &str, policy: i32) -> Result<Self::DownloadRoot>;
    /// Reopen a saved selection under its destination. Missing roots need no cleanup.
    fn resume_root(dest: &Path, selected: &Path) -> Result<Option<Self::DownloadRoot>>;
    fn plan(
        root: &Self::DownloadRoot,
        key: &str,
        item: &FileInfo,
        policy: i32,
        old: Option<&PartialFile>,
    ) -> Result<Holding>;
    fn make_directory(root: &Self::DownloadRoot, item: &FileInfo) -> Result<()>;
    fn open(
        root: &Self::DownloadRoot,
        key: &str,
        partial: &PartialFile,
        offset: u64,
    ) -> Result<Self::Receiving>;
    fn output(receiving: &mut Self::Receiving) -> (&mut tokio::fs::File, &mut u64);
    fn finish(
        receiving: Self::Receiving,
        root: &Self::DownloadRoot,
        key: &str,
        policy: i32,
    ) -> impl Future<Output = Result<PartialFile>> + Send;
    fn cleanup(root: &Self::DownloadRoot, key: &str, items: &[PartialFile]) -> Result<()>;
}

#[cfg(feature = "controller")]
use {
    super::state::Record,
    sha2::{Digest, Sha256},
    std::io::Read,
};

#[cfg(feature = "controller")]
pub struct Store(PathBuf);
#[cfg(feature = "controller")]
impl Store {
    pub fn new(data_dir: &Path, account: &str, device: &str) -> Result<Self> {
        crate::account::api::validate_device_id(device)?;
        ensure!(
            !account.is_empty(),
            "{}",
            t().features.transfer_account_unknown
        );
        Ok(Self(
            data_dir
                .join("file-transfer")
                .join(format!("{:x}", Sha256::digest(account)))
                .join(format!("{device}.json")),
        ))
    }
    pub fn load(&self) -> Result<Vec<Record>> {
        let f = match File::open(&self.0) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut b = Vec::new();
        f.take(64 * 1024 * 1024 + 1).read_to_end(&mut b)?;
        ensure!(
            b.len() <= 64 * 1024 * 1024,
            "{}",
            t().features.transfer_history_too_large
        );
        let records: Vec<Record> = serde_json::from_slice(&b)?;
        ensure!(
            records.len() <= 256,
            "{}",
            t().features.transfer_history_too_long
        );
        for r in &records {
            ensure!(
                uuid::Uuid::parse_str(&r.key).is_ok(),
                "{}",
                t().features.transfer_record_id_invalid
            );
            plan::validate_manifest(&r.files)?;
            for f in &r.partial {
                plan::safe_relative(&f.target)?;
            }
        }
        Ok(records)
    }
    pub fn save(&self, r: &[Record]) -> Result<()> {
        ensure!(r.len() <= 256, "{}", t().features.transfer_records_full);
        let b = serde_json::to_vec(r)?;
        ensure!(
            b.len() <= 64 * 1024 * 1024,
            "{}",
            t().features.transfer_records_too_large
        );
        crate::storage::write_bytes(&self.0, &b)
    }
}
