//! Desktop filesystem implementation for FILE v2 controller and host tasks.
use super::{
    model::{FileEntry, FileInfo, PartialFile},
    native, storage,
};
use anyhow::Result;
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
    type DownloadRoot = native::ReceiveRoot;
    type Receiving = storage::Receiving;

    fn list(path: &str) -> Result<Vec<FileEntry>> {
        storage::local_list(path)
    }
    fn change(path: &str, action: Change, stop: &CancellationToken) -> Result<()> {
        native::manage(path, action, stop)
    }
    fn destination_key(path: &str) -> String {
        native::destination_key(path)
    }
    fn scan(source: &Path, stop: &CancellationToken) -> Result<(PathBuf, String, Vec<FileInfo>)> {
        storage::scan_entries(source, stop)
    }
    fn open_source(root: &Path, item: &FileInfo) -> Result<File> {
        storage::open_source(root, item)
    }
    fn download_exists(dest: &Path, relative: &Path) -> Result<bool> {
        native::download_exists(dest, relative)
    }
    fn download_root(dest: &Path, folder: &str, policy: i32) -> Result<Self::DownloadRoot> {
        native::download_target(dest, folder, policy)
    }
    fn resume_root(dest: &Path, selected: &Path) -> Result<Option<Self::DownloadRoot>> {
        native::resume_target(dest, selected)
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
    fn open(
        root: &Self::DownloadRoot,
        key: &str,
        partial: &PartialFile,
        offset: u64,
    ) -> Result<Self::Receiving> {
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
