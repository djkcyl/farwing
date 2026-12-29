//! Local FILE v2 operations for either role, and the controller's history.
use super::{
    model::{FileEntry, FileInfo, PartialFile},
    plan::Holding,
};
use anyhow::Result;
use std::{
    fs::File,
    future::Future,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

pub enum Change {
    Create(String),
    Rename(String),
    Delete { recursive: bool },
}

/// Implementations validate paths and keep any directory leases in `Receiving`
/// until the completed file has been committed.
pub trait LocalFiles: 'static {
    /// Kept for the entire download; only its path is persisted.
    type DownloadRoot: AsRef<Path> + Clone + Send + Sync + 'static;
    type Receiving: Send + 'static;

    /// False when `change` enforces native path rules distinct from remote names.
    const LOCAL_NAMES_USE_WIRE_RULES: bool = true;

    fn list(path: &str) -> Result<Vec<FileEntry>>;
    fn change(path: &str, action: Change, stop: &CancellationToken) -> Result<()>;
    fn safe_relative(name: &str) -> Result<PathBuf>;
    fn validate_manifest(files: &[FileInfo]) -> Result<u64>;
    /// Downloads to the same destination choose duplicate names serially.
    fn destination_key(path: &str) -> String;

    fn scan(source: &Path, stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)>;
    fn open_source(root: &Path, item: &FileInfo) -> Result<File>;

    fn download_exists(dest: &Path, relative: &Path) -> Result<bool> {
        Ok(dest.join(relative).exists())
    }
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
    fn open(root: &Self::DownloadRoot, key: &str, partial: &PartialFile, offset: u64) -> Result<Self::Receiving>;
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
    crate::i18n::t,
    anyhow::ensure,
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
    pub fn load<F: LocalFiles>(&self) -> Result<Vec<Record>> {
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
            F::validate_manifest(&r.files)?;
            for f in &r.partial {
                F::safe_relative(&f.target)?;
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
