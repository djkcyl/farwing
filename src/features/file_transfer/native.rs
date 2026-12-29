//! Windows file access. Keep ancestor locks until the partial has been committed.
use super::{
    model::{FileEntry, entry},
    storage::{modified_ns, push_entry, safe_relative, temp_path},
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::plan::{self as resume, Conflict, Existing};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
};
pub(super) use std::fs::read_dir as scan_dir;

pub(super) type ReceiveRoot = PathBuf;
pub(super) type ParentLease = Vec<File>;

#[cfg(any(feature = "controller", feature = "host"))]
mod management;
#[cfg(any(feature = "controller", feature = "host"))]
pub(super) use management::{destination_key, download_target, manage, resume_target};

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

pub(super) fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    let value = unsafe {
        windows::Win32::UI::Shell::SHGetKnownFolderPath(
            id,
            windows::Win32::UI::Shell::KF_FLAG_DEFAULT,
            None,
        )
    }
    .ok()?;
    let path = unsafe { value.to_string() }.ok().map(PathBuf::from);
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(value.0.cast())) };
    path.filter(|p| p.is_dir())
}
pub(super) fn not_link(p: &Path) -> Result<std::fs::Metadata> {
    let m = std::fs::symlink_metadata(p)?;
    ensure!(
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "{}",
        (t().features.transfer_link_not_allowed)(&p.display().to_string())
    );
    Ok(m)
}
pub(super) fn local_path(value: &str) -> Result<PathBuf> {
    let path = if value == ":/Default" {
        known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
            .context(t().features.transfer_downloads_unavailable)?
    } else if value.len() == 2
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':'
    {
        // A drive item is a volume root, never a process-relative drive cwd.
        PathBuf::from(format!("{value}\\"))
    } else {
        PathBuf::from(value)
    };
    let text = path.to_str().context(t().features.transfer_file_path_invalid)?;
    let bytes = text.as_bytes();
    ensure!(
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'),
        "{}", t().features.transfer_local_absolute_only
    );
    let mut result = PathBuf::from(format!("{}:\\", bytes[0] as char));
    let tail = text[3..].trim_end_matches(['\\', '/']);
    if !tail.is_empty() {
        result.push(safe_relative(tail)?);
    }
    // Every existing ancestor must stay a normal directory, not a junction or device path.
    let mut current = PathBuf::new();
    for part in result.components() {
        current.push(part);
        if !current.is_absolute() {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(m) => ensure!(
                m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "{}", t().features.transfer_reparse_access_denied
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(!protected(&result), "{}", t().features.transfer_protected_path);
    Ok(result)
}

/// Farwing's own state (device keys, trusted devices, settings): never
/// reached by file operations. Compared in long form: the deepest existing
/// ancestor is resolved (short names, case), the rest appended.
fn protected(path: &Path) -> bool {
    let resolve = |path: &Path| -> PathBuf {
        let mut existing = path.to_path_buf();
        let mut rest = Vec::new();
        while !existing.exists() {
            match (existing.file_name().map(ToOwned::to_owned), existing.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name);
                    existing = parent.to_path_buf();
                }
                _ => return path.to_path_buf(),
            }
        }
        let mut resolved = dunce::canonicalize(&existing).unwrap_or(existing);
        resolved.extend(rest.into_iter().rev());
        resolved
    };
    let path = resolve(path);
    [
        crate::product::local_app_data()
            .ok()
            .map(|p| p.join(crate::product::PRODUCT_NAME)),
        crate::product::program_data_dir().ok(),
    ]
    .into_iter()
    .flatten()
    .any(|root| underneath(&path, &resolve(&root)))
}
pub(super) fn canonical_dir(p: &Path) -> Result<PathBuf> {
    ensure!(p.is_absolute(), "{}", t().features.transfer_local_dir_not_absolute);
    ensure!(not_link(p)?.is_dir(), "{}", t().features.transfer_local_path_not_directory);
    Ok(dunce::canonicalize(p)?)
}
fn underneath(path: &Path, root: &Path) -> bool {
    let a = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    let b = root
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    a.starts_with(&b)
}
fn check_handle(f: &File, root: &Path) -> Result<()> {
    ensure!(
        f.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "{}", t().features.transfer_opened_file_became_link
    );
    let mut path = vec![0u16; 32768];
    let n = unsafe {
        windows::Win32::Storage::FileSystem::GetFinalPathNameByHandleW(
            windows::Win32::Foundation::HANDLE(f.as_raw_handle()),
            &mut path,
            windows::Win32::Storage::FileSystem::FILE_NAME_NORMALIZED,
        )
    } as usize;
    ensure!(n > 0 && n < path.len(), "{}", t().features.transfer_location_unverifiable);
    let actual = PathBuf::from(String::from_utf16(&path[..n])?);
    ensure!(
        underneath(dunce::simplified(&actual), root),
        "{}", t().features.transfer_location_outside
    );
    Ok(())
}
pub(super) fn canonical_source(path: &Path, _: &std::fs::Metadata) -> Result<PathBuf> {
    Ok(dunce::canonicalize(path)?)
}

pub(super) fn wire_path(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context(t().features.transfer_file_name_invalid)?
        .replace('\\', "/"))
}

pub(super) fn open_source_file(root: &Path, relative: &Path) -> Result<File> {
    let path = root.join(relative);
    let f = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    check_handle(&f, root)?;
    Ok(f)
}
// Hold ancestor directory handles without FILE_SHARE_DELETE until finalization.
// This prevents a selected parent being swapped for a junction during a write.
pub(super) fn parents(root: &Path, relative: &Path, create: bool) -> Result<Vec<File>> {
    let mut locks = Vec::new();
    let mut p = root.to_path_buf();
    let lock_dir = |p: &Path| -> Result<File> {
        ensure!(not_link(p)?.is_dir(), "{}", t().features.transfer_target_parent_not_directory);
        let f = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000 | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)?;
        check_handle(&f, root)?;
        Ok(f)
    };
    locks.push(lock_dir(&p)?);
    if let Some(parent) = relative.parent() {
        for c in parent.components() {
            p.push(c);
            if create && !p.exists() {
                std::fs::create_dir(&p)?;
            }
            locks.push(lock_dir(&p)?);
        }
    }
    Ok(locks)
}

pub(super) fn contains(root: &Path, relative: &Path) -> Result<bool> {
    Ok(root.join(relative).exists())
}

pub(super) use contains as download_exists;

pub(super) fn inspect_partial(root: &Path, key: &str, name: &str, size: u64) -> Result<Existing> {
    let target = safe_relative(name)?;
    let temp = temp_path(root, &target, key);
    match std::fs::symlink_metadata(&temp) {
        Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {
            let _locks = parents(root, &target, false)?;
            let mut file = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&temp)?;
            check_handle(&file, root)?;
            let offset = file.metadata()?.len();
            Existing::partial(&mut file, offset, size)
        }
        Ok(_) => anyhow::bail!("{}", t().features.transfer_resume_temp_replaced),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(root.join(&target)) {
                Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {
                    Ok(Existing::Saved { size: m.len(), modified_ns: modified_ns(&m) })
                }
                _ => Ok(Existing::Missing),
            }
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) fn open_partial(root: &Path, target: &Path, key: &str) -> Result<(ParentLease, File)> {
    let locks = parents(root, target, true)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(1)
        .attributes(FILE_ATTRIBUTE_HIDDEN)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(temp_path(root, target, key))?;
    check_handle(&file, root)?;
    Ok((locks, file))
}

pub(super) fn make_directory_at(root: &Path, relative: &Path) -> Result<()> {
    let _locks = parents(root, relative, true)?;
    let path = root.join(relative);
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(not_link(&path)?.is_dir(), "{}", t().features.transfer_target_not_directory);
    Ok(())
}

/// Set the final modification time (100 ns precision) and drop the hidden
/// attribute of a finished partial file.
fn seal(file: &File, mtime_ns: u64) -> Result<()> {
    use windows::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx, SetFileInformationByHandle,
    };
    let handle = windows::Win32::Foundation::HANDLE(file.as_raw_handle());
    let size = std::mem::size_of::<FILE_BASIC_INFO>() as u32;
    let mut current = FILE_BASIC_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(handle, FileBasicInfo, (&raw mut current).cast(), size)
    }?;
    let attributes = current.FileAttributes & !FILE_ATTRIBUTE_HIDDEN;
    let update = FILE_BASIC_INFO {
        // Zero leaves a time unchanged.
        LastWriteTime: if mtime_ns > 0 {
            (mtime_ns / 100) as i64 + 116_444_736_000_000_000
        } else {
            0
        },
        // FILE_ATTRIBUTE_NORMAL is only valid alone.
        FileAttributes: if attributes == 0 { 0x80 } else { attributes },
        ..Default::default()
    };
    unsafe { SetFileInformationByHandle(handle, FileBasicInfo, (&raw const update).cast(), size) }?;
    Ok(())
}
pub(super) fn save_partial(
    file: File,
    root: ReceiveRoot,
    _locks: ParentLease,
    relative: &Path,
    key: &str,
    policy: i32,
    mtime_ns: u64,
) -> Result<Option<PathBuf>> {
    seal(&file, mtime_ns)?;
    drop(file);
    let source = temp_path(&root, relative, key);
    let mut target = relative.to_owned();
    let mut replace = false;
    if std::fs::symlink_metadata(root.join(&target)).is_ok() {
        ensure!(
            not_link(&root.join(&target))?.is_file(),
            "{}", t().features.transfer_target_became_directory
        );
        match resume::on_conflict(relative, policy, |name| {
            std::fs::symlink_metadata(root.join(name)).is_ok()
        })? {
            Conflict::Overwrite => replace = true,
            Conflict::Skip => {
                std::fs::remove_file(&source)?;
                return Ok(None);
            }
            Conflict::Rename(name) => target = name,
        }
    }
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let (from, to) = (wide(&source), wide(&root.join(&target)));
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let flags = if replace {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    unsafe {
        MoveFileExW(
            windows::core::PCWSTR(from.as_ptr()),
            windows::core::PCWSTR(to.as_ptr()),
            flags,
        )
    }
    .context(t().features.transfer_save_failed)?;
    Ok(Some(target))
}

pub(super) fn cleanup_partial(root: &Path, rel: &Path, key: &str) -> Result<()> {
    let _locks = match parents(root, rel, false) {
        Ok(locks) => locks,
        // The folder of a partial that never started does not exist.
        Err(e)
            if e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let p = temp_path(root, rel, key);
    match std::fs::symlink_metadata(&p) {
        Ok(m) => {
            ensure!(
                m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "{}", t().features.transfer_temp_replaced
            );
            std::fs::remove_file(p)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub(super) fn locations() -> Vec<FileEntry> {
    let mut entries: Vec<_> = ('A'..='Z')
        .filter_map(|c| {
            let path = format!("{c}:\\");
            PathBuf::from(&path).is_dir().then(|| FileEntry {
                entry_type: entry::DRIVE,
                name: format!("({c}:)"),
                full_path: path,
                icon_type: "disk".into(),
                ..Default::default()
            })
        })
        .collect();
    entries.extend(
        crate::platform::windows::file_locations::known_folders()
            .into_iter()
            .map(|(path, name, icon)| FileEntry {
                entry_type: entry::DIRECTORY,
                name: name.into(),
                full_path: path.to_string_lossy().into_owned(),
                icon_type: icon.into(),
                ..Default::default()
            }),
    );
    entries
}

pub(super) fn directory_entries(path: &str) -> Result<Vec<FileEntry>> {
    let root = canonical_dir(Path::new(path))?;
    let mut entries = vec![];
    for e in std::fs::read_dir(root)? {
        let e = e?;
        let path = e.path();
        let m = std::fs::symlink_metadata(&path)?;
        push_entry(
            &mut entries,
            &path,
            e.file_name().to_string_lossy().into_owned(),
            &m,
            m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0,
        )?;
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{
        model::FileInfo,
        storage::{finish, open, open_source, plan, scan},
        wire::{self, conflict},
    };
    use tokio_util::sync::CancellationToken;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("farwing-ft-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(dir).unwrap()
    }

    #[test]
    fn local_paths_require_an_absolute_drive_path() {
        assert!(local_path("C:\\Windows\\..\\x").is_err());
        assert!(local_path("\\\\server\\share").is_err());
        assert!(local_path("relative\\path").is_err());
        assert_eq!(local_path("C:").unwrap(), PathBuf::from("C:\\"));
    }

    #[test]
    fn scan_lists_files_and_empty_directories() {
        let root = scratch("scan");
        let source = root.join("tree");
        std::fs::create_dir_all(source.join("sub/empty")).unwrap();
        std::fs::create_dir_all(source.join("blank")).unwrap();
        std::fs::write(source.join("sub/a.txt"), b"abc").unwrap();
        std::fs::write(source.join("zero.bin"), b"").unwrap();
        let (base, folder, files) = scan(&source, &CancellationToken::new()).unwrap();
        assert_eq!(base, source);
        assert_eq!(folder, "tree");
        let names = files
            .iter()
            .map(|f| (f.rel_path.as_str(), f.directory, f.size))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                ("blank", true, 0),
                ("sub/a.txt", false, 3),
                ("sub/empty", true, 0),
                ("zero.bin", false, 0)
            ]
        );
        assert!(files[1].modified_ns > 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn plan_resumes_from_the_partial_and_finish_applies_the_policy() {
        let root = scratch("plan");
        let key = uuid::Uuid::new_v4().to_string();
        let item = FileInfo::file("d/f.bin".into(), 6, 1_600_000_000_123_456_700);
        // Nothing received yet: start at zero.
        let fresh = plan(&root, &key, &item, conflict::RENAME, None).unwrap();
        assert_eq!(fresh.plan, wire::ItemPlan::default());
        let mut receiving = open(&root, &key, &fresh.partial, 0).unwrap();
        let temp = temp_path(&root, Path::new("d/f.bin"), &key);
        assert!(std::fs::metadata(&temp).unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncWriteExt;
            receiving.file.write_all(b"abcd").await.unwrap();
            receiving.file.flush().await.unwrap();
        });
        drop(receiving);
        // A resume offers the partial length and the digest of its tail.
        let resumed = plan(&root, &key, &item, conflict::RENAME, Some(&fresh.partial)).unwrap();
        assert_eq!(resumed.plan.offset, 4);
        assert_eq!(resumed.plan.tail_sha256, Sha256::digest(b"abcd").to_vec());
        // The sender confirms the offset only when its own bytes match.
        let source = scratch("source");
        let mut same = FileInfo::file("d/f.bin".into(), 6, 0);
        std::fs::create_dir_all(source.join("d")).unwrap();
        std::fs::write(source.join("d/f.bin"), b"abcdef").unwrap();
        same.modified_ns = modified_ns(&std::fs::metadata(source.join("d/f.bin")).unwrap());
        assert_eq!(
            resume::confirm(&same, &resumed.plan, || open_source(&source, &same)).unwrap(),
            4
        );
        std::fs::write(source.join("d/f.bin"), b"abXdef").unwrap();
        same.modified_ns = modified_ns(&std::fs::metadata(source.join("d/f.bin")).unwrap());
        assert_eq!(
            resume::confirm(&same, &resumed.plan, || open_source(&source, &same)).unwrap(),
            0
        );
        // An existing target is kept under the rename policy.
        std::fs::write(root.join("d/f.bin"), b"old").unwrap();
        let mut receiving = open(&root, &key, &resumed.partial, 4).unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncWriteExt;
            receiving.file.write_all(b"ef").await.unwrap();
            receiving.position = 6;
            let done = finish(receiving, &root, &key, conflict::RENAME).await.unwrap();
            assert!(done.done);
            assert_eq!(done.target, "d/f (1).bin");
        });
        assert_eq!(std::fs::read(root.join("d/f (1).bin")).unwrap(), b"abcdef");
        assert_eq!(std::fs::read(root.join("d/f.bin")).unwrap(), b"old");
        let saved = std::fs::metadata(root.join("d/f (1).bin")).unwrap();
        assert_eq!(saved.file_attributes() & FILE_ATTRIBUTE_HIDDEN, 0);
        assert_eq!(modified_ns(&saved), 1_600_000_000_123_456_700);
        assert!(!temp.exists());
        // The skip policy skips an existing target up front.
        let skipped = plan(&root, &key, &FileInfo::file("d/f.bin".into(), 1, 0), conflict::SKIP, None).unwrap();
        assert!(skipped.plan.skip && skipped.partial.skipped);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(source);
    }
}
