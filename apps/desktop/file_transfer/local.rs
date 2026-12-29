//! Desktop filesystem implementation for FILE v2 controller and host tasks.
use super::{self as storage, FileEntry, FileInfo, PartialFile, native};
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

#[cfg(feature = "controller")]
#[path = "service.rs"]
pub(crate) mod service;

pub(in crate::features::file_transfer) struct NativeFiles;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::file_transfer::wire::conflict;
    use std::fs;

    #[test]
    fn resume_only_reopens_the_selected_download_directory() -> Result<()> {
        let scratch = std::env::temp_dir().join(format!("farwing-resume-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&scratch)?;
        let root = dunce::canonicalize(&scratch)?;
        let dest = root.join("downloads");
        fs::create_dir_all(dest.join("docs"))?;
        let direct = NativeFiles::resume_root(&dest, &dest)?.unwrap();
        let path: &Path = direct.as_ref();
        assert_eq!(path, dest);
        drop(direct);

        let selection = NativeFiles::download_root(&dest, "docs", conflict::RENAME)?;
        let path: &Path = selection.as_ref();
        let selected = path.to_owned();
        drop(selection);
        assert_ne!(selected, dest.join("docs"));
        let resumed = NativeFiles::resume_root(&dest, &selected)?.unwrap();
        let path: &Path = resumed.as_ref();
        assert_eq!(path, selected);
        drop(resumed);

        let nested = dest.join("docs/sub");
        fs::create_dir(&nested)?;
        assert!(NativeFiles::resume_root(&dest, &nested).is_err());
        assert!(NativeFiles::resume_root(&dest, &root).is_err());
        fs::remove_dir(&selected)?;
        assert!(NativeFiles::resume_root(&dest, &selected)?.is_none());
        assert!(!selected.exists());
        fs::write(&selected, b"replaced")?;
        assert!(NativeFiles::resume_root(&dest, &selected).is_err());
        fs::remove_dir_all(&scratch)?;
        assert!(NativeFiles::resume_root(&dest, &dest)?.is_none());
        Ok(())
    }
}
