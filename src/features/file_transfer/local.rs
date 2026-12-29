//! Windows file access for the shared transfer tasks of both roles.
use super::{
    model::{FileEntry, FileInfo, PartialFile},
    storage, wire,
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::{
    plan::Holding,
    storage::{Change, LocalFiles},
};
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

pub(super) struct NativeFiles;

impl LocalFiles for NativeFiles {
    type DownloadRoot = PathBuf;
    type Receiving = storage::Receiving;

    fn list(path: &str) -> Result<Vec<FileEntry>> {
        storage::local_list(path)
    }
    fn change(path: &str, action: Change, stop: &CancellationToken) -> Result<()> {
        let p = Path::new(path);
        let (parent, relative) = match &action {
            Change::Create(name) => (p, PathBuf::from(name)),
            _ => (
                p.parent()
                    .context(t().features.transfer_cannot_use_drive_root)?,
                storage::safe_relative(
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .context(t().features.transfer_file_name_invalid)?,
                )?,
            ),
        };
        let parent = storage::canonical_dir(parent)?;
        let _locks = storage::parents(&parent, &relative, false)?;
        let target = parent.join(relative);
        match action {
            Change::Create(_) => std::fs::create_dir(target)?,
            Change::Rename(name) => {
                ensure!(
                    !parent.join(&name).exists(),
                    "{}",
                    t().features.transfer_name_exists
                );
                std::fs::rename(target, parent.join(name))?;
            }
            Change::Delete { recursive: false } => std::fs::remove_file(target)?,
            Change::Delete { recursive: true } => {
                let _ = storage::scan(&target, stop)?;
                ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
                std::fs::remove_dir_all(target)?;
            }
        }
        Ok(())
    }
    fn safe_relative(name: &str) -> Result<PathBuf> {
        storage::safe_relative(name)
    }
    fn validate_manifest(files: &[FileInfo]) -> Result<u64> {
        storage::validate_manifest(files)
    }
    fn destination_key(path: &str) -> String {
        path.to_lowercase()
    }
    fn scan(source: &Path, stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)> {
        storage::scan_entries(source, stop)
    }
    fn open_source(root: &Path, item: &FileInfo) -> Result<File> {
        storage::open_source(root, item)
    }
    fn download_root(dest: &Path, folder: &str, policy: i32) -> Result<PathBuf> {
        let root = storage::canonical_dir(dest)?;
        if folder.is_empty() {
            return Ok(root);
        }
        let relative = storage::safe_relative(folder)?;
        ensure!(
            relative.components().count() == 1,
            "{}",
            t().features.transfer_remote_folder_has_path
        );
        let mut target = root.join(relative);
        if target.exists() && policy == wire::conflict::RENAME {
            for i in 1..10000 {
                target = root.join(format!("{folder} ({i})"));
                if !target.exists() {
                    break;
                }
            }
            ensure!(
                !target.exists(),
                "{}",
                t().features.transfer_target_folder_unavailable
            );
        }
        if !target.exists() {
            std::fs::create_dir(&target)?;
        }
        storage::canonical_dir(&target)
    }
    fn resume_root(_dest: &Path, selected: &Path) -> Result<Option<Self::DownloadRoot>> {
        Ok(Some(selected.to_owned()))
    }
    fn plan(
        root: &Self::DownloadRoot,
        key: &str,
        item: &FileInfo,
        policy: i32,
        old: Option<&PartialFile>,
    ) -> Result<Holding> {
        storage::plan(root, key, item, policy, old)
    }
    fn make_directory(root: &Self::DownloadRoot, item: &FileInfo) -> Result<()> {
        storage::make_directory(root, item)
    }
    fn open(root: &Self::DownloadRoot, key: &str, partial: &PartialFile, offset: u64) -> Result<Self::Receiving> {
        storage::open(root, key, partial, offset)
    }
    fn output(receiving: &mut Self::Receiving) -> (&mut tokio::fs::File, &mut u64) {
        (&mut receiving.file, &mut receiving.position)
    }
    async fn finish(
        receiving: Self::Receiving,
        root: &Self::DownloadRoot,
        key: &str,
        policy: i32,
    ) -> Result<PartialFile> {
        storage::finish(receiving, root, key, policy).await
    }
    fn cleanup(root: &Self::DownloadRoot, key: &str, items: &[PartialFile]) -> Result<()> {
        storage::cleanup(root, key, items)
    }
}
