//! Desktop filesystem policy. Native operations retain their directory handles
//! from selection through inspecting, writing and committing each partial.
use super::{
    model::{FileEntry, FileInfo, PartialFile, entry},
    native::{self, ReceiveRoot},
    wire,
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::plan as resume;
pub(super) use farwing_client_core::features::file_transfer::plan::{
    Holding, MAX_FILES, safe_relative, validate_manifest,
};
use std::{
    fs::File,
    io::{self, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio_util::sync::CancellationToken;

#[path = "local.rs"]
pub(super) mod local;

pub(super) fn if_present<T>(value: Result<T>) -> Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Modification time in nanoseconds since the Unix epoch.
pub(super) fn modified_ns(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| u64::try_from(v.as_nanos()).unwrap_or(0))
}

pub(super) fn wire_modified_ns(m: &std::fs::Metadata) -> u64 {
    modified_ns(m) / 100 * 100
}
/// The manifest of `source`: its root directory, the top-level folder name
/// (empty for a single file) and every file and empty directory below it.
pub(super) fn scan(
    source: &Path,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String, Vec<FileInfo>)> {
    let entries = scan_entries(source, cancel)?;
    validate_manifest(&entries.2)?;
    Ok(entries)
}
/// The controller validates and totals the manifest when it creates the transfer.
pub(super) fn scan_entries(
    source: &Path,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String, Vec<FileInfo>)> {
    let m = native::not_link(source)?;
    let source = native::canonical_source(source, &m)?;
    let folder = if m.is_dir() {
        source
            .file_name()
            .context(t().features.transfer_cannot_transfer_drive)?
            .to_str()
            .context(t().features.transfer_folder_name_invalid)?
            .to_owned()
    } else {
        String::new()
    };
    let root = if m.is_dir() {
        source.clone()
    } else {
        source
            .parent()
            .context(t().features.transfer_no_parent_folder)?
            .to_owned()
    };
    let relative = |path: &Path| native::wire_path(path.strip_prefix(&root)?);
    let mut files = Vec::new();
    let mut pending = vec![source];
    let mut visited = 0usize;
    while let Some(path) = pending.pop() {
        ensure!(
            !cancel.is_cancelled(),
            "{}",
            t().features.transfer_scan_cancelled
        );
        visited += 1;
        ensure!(
            visited <= MAX_FILES * 2,
            "{}",
            t().features.transfer_folder_too_many_items
        );
        let m = native::not_link(&path)?;
        if m.is_dir() {
            let before = pending.len();
            for e in native::scan_dir(&path)? {
                pending.push(path.join(e?.file_name()));
            }
            // The root itself becomes the receiver's top-level folder.
            if pending.len() == before && path != root {
                files.push(FileInfo::directory(relative(&path)?));
            }
        } else if m.is_file() {
            files.push(FileInfo::file(
                relative(&path)?,
                m.len(),
                wire_modified_ns(&m),
            ));
        }
        ensure!(
            files.len() <= MAX_FILES,
            "{}",
            t().features.transfer_too_many_files
        );
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((root, folder, files))
}
pub(super) fn open_source(root: &Path, item: &FileInfo) -> Result<File> {
    ensure!(
        !item.directory,
        "{}",
        t().features.transfer_directory_has_no_content
    );
    let relative = safe_relative(&item.rel_path)?;
    let f = native::open_source_file(root, &relative)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.len() == item.size && item.same_time(wire_modified_ns(&m)),
        wire::Failure::new(wire::code::CHANGED, t().features.transfer_source_changed)
    );
    Ok(f)
}

/// An item being written to its hidden partial file.
pub(super) struct Receiving {
    pub file: tokio::fs::File,
    pub partial: PartialFile,
    pub position: u64,
    parent: native::ParentLease,
}
/// Decide where receiving `item` under `root` starts: its partial file (with
/// the tail digest), already saved, skipped by `policy`, or from the start.
pub(super) fn plan(
    root: &ReceiveRoot,
    key: &str,
    item: &FileInfo,
    policy: i32,
    old: Option<&PartialFile>,
) -> Result<Holding> {
    ensure!(
        uuid::Uuid::parse_str(key).is_ok(),
        "{}",
        t().features.transfer_resume_task_invalid
    );
    let relative = safe_relative(&item.rel_path)?;
    resume::plan(
        item,
        policy,
        old,
        || native::contains(root, &relative),
        |name| native::inspect_partial(root, key, name, item.size),
    )
}

/// Open the partial file of `partial` positioned at `offset`; the bytes
/// after `offset` are discarded.
pub(super) fn open(
    root: &ReceiveRoot,
    key: &str,
    partial: &PartialFile,
    offset: u64,
) -> Result<Receiving> {
    ensure!(
        uuid::Uuid::parse_str(key).is_ok(),
        "{}",
        t().features.transfer_resume_task_invalid
    );
    ensure!(
        !partial.info.directory,
        "{}",
        t().features.transfer_directory_has_no_content
    );
    let target = safe_relative(&partial.target)?;
    let (parent, mut file) = native::open_partial(root, &target, key)?;
    let length = file.metadata()?.len();
    ensure!(
        offset <= length && offset <= partial.info.size,
        wire::Failure::new(
            wire::code::CHANGED,
            t().features.transfer_resume_offset_beyond_received
        )
    );
    if length != offset {
        file.set_len(offset)?;
    }
    file.seek(SeekFrom::Start(offset))?;
    Ok(Receiving {
        file: tokio::fs::File::from_std(file),
        partial: partial.clone(),
        position: offset,
        parent,
    })
}

/// Create the empty directory `item` under `root`.
pub(super) fn make_directory(root: &ReceiveRoot, item: &FileInfo) -> Result<()> {
    let relative = safe_relative(&item.rel_path)?;
    native::make_directory_at(root, &relative)
}

pub(super) fn temp_path(root: &Path, relative: &Path, key: &str) -> PathBuf {
    let mut p = root.join(relative);
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    p.set_file_name(temp_name(&name, key));
    p
}

pub(super) fn temp_name(name: &str, key: &str) -> String {
    format!(".{name}.{key}.downloading")
}
/// Save a complete partial file under its final name per `policy`: replace
/// (overwrite), pick a free "name (n)" (rename) or drop it (skip) when the
/// name is taken by then.
pub(super) async fn finish(
    v: Receiving,
    root: &ReceiveRoot,
    key: &str,
    policy: i32,
) -> Result<PartialFile> {
    ensure!(
        v.position == v.partial.info.size,
        "{}",
        t().features.transfer_received_size_mismatch
    );
    let Receiving {
        file,
        mut partial,
        parent,
        ..
    } = v;
    file.sync_all().await?;
    let file = file.into_std().await;
    let root = root.to_owned();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || -> Result<PartialFile> {
        let relative = safe_relative(&partial.target)?;
        let saved = native::save_partial(
            file,
            root,
            parent,
            &relative,
            &key,
            policy,
            partial.info.mtime_ns(),
        )?;
        if let Some(target) = saved {
            partial.target = native::wire_path(&target)?;
            partial.done = true;
        } else {
            partial.skipped = true;
        }
        Ok(partial)
    })
    .await?
}

pub(super) fn cleanup(root: &ReceiveRoot, key: &str, items: &[PartialFile]) -> Result<()> {
    ensure!(
        uuid::Uuid::parse_str(key).is_ok(),
        "{}",
        t().features.transfer_resume_task_invalid
    );
    for item in items
        .iter()
        .filter(|i| !i.done && !i.skipped && !i.info.directory)
    {
        let rel = safe_relative(&item.target)?;
        native::cleanup_partial(root, &rel, key)?;
    }
    Ok(())
}

pub(super) fn local_list(path: &str) -> Result<Vec<FileEntry>> {
    if path == ":/" {
        return Ok(native::locations());
    }
    let mut entries = native::directory_entries(path)?;
    entries.sort_by(|a, b| {
        (a.entry_type >= entry::FILE, a.name.to_lowercase())
            .cmp(&(b.entry_type >= entry::FILE, b.name.to_lowercase()))
    });
    Ok(entries)
}

pub(super) fn push_entry(
    entries: &mut Vec<FileEntry>,
    path: &Path,
    name: String,
    metadata: &std::fs::Metadata,
    link: bool,
    hidden: bool,
) -> Result<()> {
    ensure!(
        entries.len() < MAX_FILES,
        "{}",
        t().features.transfer_too_many_entries
    );
    let directory = metadata.is_dir();
    entries.push(FileEntry {
        entry_type: match (directory, link) {
            (true, true) => entry::DIRECTORY_LINK,
            (true, false) => entry::DIRECTORY,
            (false, true) => entry::FILE_LINK,
            (false, false) => entry::FILE,
        },
        name,
        size: metadata.len(),
        modified_ns: modified_ns(metadata),
        full_path: path.to_string_lossy().into_owned(),
        icon_type: if directory {
            String::new()
        } else {
            path.extension()
                .filter(|v| !v.is_empty())
                .map(|v| format!(".{}", v.to_string_lossy()))
                .unwrap_or_default()
        },
        hidden,
    });
    Ok(())
}
