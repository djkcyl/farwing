use super::{
    model::{FileEntry, FileInfo, PartialFile, entry},
    wire,
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
pub(super) use farwing_client_core::features::file_transfer::plan::{Holding, MAX_FILES};
use farwing_client_core::features::file_transfer::plan::{self as resume, Conflict, Existing};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
#[cfg(windows)]
use std::fs::OpenOptions;
#[cfg(windows)]
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
pub(super) mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::{Directory as ReceiveRoot, local_path};
#[cfg(target_os = "linux")]
use linux::{
    Directory as ReceiveParent, canonical_source, cleanup_partial, inspect_partial,
    make_directory_at, not_link, open_partial, open_source_file, save_partial, scan_dir,
};
#[cfg(windows)]
pub(super) type ReceiveRoot = Path;
#[cfg(windows)]
type ReceiveParent = Vec<File>;

#[cfg(windows)]
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(windows)]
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

pub(crate) fn default_local_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
    }
    #[cfg(target_os = "linux")]
    {
        let home = linux::home_directory()?;
        let downloads = home.join("Downloads");
        Some(if linux::Directory::open(&downloads).is_ok() { downloads } else { home })
    }
}

pub(super) fn safe_relative(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && name.encode_utf16().count() < 30_000,
        "{}", t().features.transfer_name_empty_or_long
    );
    let mut result = PathBuf::new();
    for part in name.split(['\\', '/']) {
        ensure!(
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| c < ' ' || ":<>\"|?*".contains(c)),
            "{}", t().features.transfer_unsafe_path
        );
        let stem = part.split('.').next().unwrap_or("").to_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
            ) && !(stem.starts_with("COM") || stem.starts_with("LPT"))
                .then(|| &stem[3..])
                .is_some_and(|n| matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )),
            "{}", t().features.transfer_reserved_name
        );
        result.push(part);
    }
    Ok(result)
}
pub(super) fn validate_manifest(files: &[FileInfo]) -> Result<u64> {
    resume::validate_manifest(files, |name| {
        safe_relative(name)?;
        Ok(name.replace('/', "\\").to_lowercase())
    })
}
/// Modification time in nanoseconds since the Unix epoch.
pub(super) fn modified_ns(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| u64::try_from(v.as_nanos()).unwrap_or(0))
}

fn wire_modified_ns(m: &std::fs::Metadata) -> u64 {
    let ns = modified_ns(m);
    #[cfg(target_os = "linux")]
    return ns / 100 * 100;
    #[cfg(windows)]
    return ns;
}
#[cfg(windows)]
fn not_link(p: &Path) -> Result<std::fs::Metadata> {
    let m = std::fs::symlink_metadata(p)?;
    ensure!(
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "{}",
        (t().features.transfer_link_not_allowed)(&p.display().to_string())
    );
    Ok(m)
}
#[cfg(windows)]
pub(super) fn local_path(value: &str) -> Result<PathBuf> {
    let path = if value == ":/Default" {
        default_local_directory().context(t().features.transfer_downloads_unavailable)?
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
#[cfg(windows)]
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
#[cfg(windows)]
pub(super) fn canonical_dir(p: &Path) -> Result<PathBuf> {
    ensure!(p.is_absolute(), "{}", t().features.transfer_local_dir_not_absolute);
    ensure!(not_link(p)?.is_dir(), "{}", t().features.transfer_local_path_not_directory);
    Ok(dunce::canonicalize(p)?)
}
#[cfg(windows)]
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
#[cfg(windows)]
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

#[cfg(windows)]
fn canonical_source(source: &Path) -> Result<PathBuf> {
    Ok(dunce::canonicalize(source)?)
}

#[cfg(windows)]
fn scan_dir(source: &Path) -> Result<std::fs::ReadDir> {
    Ok(std::fs::read_dir(source)?)
}

fn wire_path(path: &Path) -> Result<String> {
    let name = path.to_str().context(t().features.transfer_file_name_invalid)?;
    #[cfg(windows)]
    return Ok(name.replace('\\', "/"));
    #[cfg(target_os = "linux")]
    {
        // Backslash is a literal POSIX filename character, not a separator.
        ensure!(!name.contains('\\'), "{}", t().features.transfer_unsafe_path);
        Ok(name.to_owned())
    }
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
    let m = not_link(source)?;
    let source = canonical_source(source)?;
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
        source.parent().context(t().features.transfer_no_parent_folder)?.to_owned()
    };
    #[cfg(target_os = "linux")]
    if !folder.is_empty() {
        wire_path(Path::new(&folder))?;
        safe_relative(&folder)?;
    }
    let relative = |path: &Path| wire_path(path.strip_prefix(&root)?);
    let mut files = Vec::new();
    let mut pending = vec![source];
    let mut visited = 0usize;
    while let Some(path) = pending.pop() {
        ensure!(!cancel.is_cancelled(), "{}", t().features.transfer_scan_cancelled);
        visited += 1;
        ensure!(visited <= MAX_FILES * 2, "{}", t().features.transfer_folder_too_many_items);
        let m = not_link(&path)?;
        if m.is_dir() {
            let before = pending.len();
            for e in scan_dir(&path)? {
                pending.push(path.join(e?.file_name()));
            }
            // The root itself becomes the receiver's top-level folder.
            if pending.len() == before && path != root {
                files.push(FileInfo::directory(relative(&path)?));
            }
        } else if m.is_file() {
            files.push(FileInfo::file(relative(&path)?, m.len(), wire_modified_ns(&m)));
        }
        ensure!(files.len() <= MAX_FILES, "{}", t().features.transfer_too_many_files);
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((root, folder, files))
}
pub(super) fn open_source(root: &Path, item: &FileInfo) -> Result<File> {
    ensure!(!item.directory, "{}", t().features.transfer_directory_has_no_content);
    let relative = safe_relative(&item.rel_path)?;
    let f = open_source_file(root, &relative)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.len() == item.size && item.same_time(wire_modified_ns(&m)),
        wire::Failure::new(wire::code::CHANGED, t().features.transfer_source_changed)
    );
    Ok(f)
}

#[cfg(windows)]
fn open_source_file(root: &Path, relative: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(relative))?;
    check_handle(&f, root)?;
    Ok(f)
}
// Hold ancestor directory handles without FILE_SHARE_DELETE until finalization.
// This prevents a selected parent being swapped for a junction during a write.
#[cfg(windows)]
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
/// An item being written to its hidden partial file.
pub(super) struct Receiving {
    pub file: tokio::fs::File,
    pub partial: PartialFile,
    pub position: u64,
    parent: ReceiveParent,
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
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "{}", t().features.transfer_resume_task_invalid);
    let relative = safe_relative(&item.rel_path)?;
    #[cfg(windows)]
    let exists = || root.join(&relative).exists();
    #[cfg(target_os = "linux")]
    let exists = {
        let present = old.is_none() && !item.directory && policy == wire::conflict::SKIP
            && root.contains(&relative)?;
        move || present
    };
    resume::plan(item, policy, old, exists, |name| {
        inspect_partial(root, key, name, item.size)
    })
}

#[cfg(windows)]
fn inspect_partial(root: &Path, key: &str, name: &str, size: u64) -> Result<Existing> {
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

/// Open the partial file of `partial` positioned at `offset`; the bytes
/// after `offset` are discarded.
pub(super) fn open(root: &ReceiveRoot, key: &str, partial: &PartialFile, offset: u64) -> Result<Receiving> {
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "{}", t().features.transfer_resume_task_invalid);
    ensure!(!partial.info.directory, "{}", t().features.transfer_directory_has_no_content);
    let target = safe_relative(&partial.target)?;
    let (parent, mut file) = open_partial(root, &target, key)?;
    let length = file.metadata()?.len();
    ensure!(
        offset <= length && offset <= partial.info.size,
        wire::Failure::new(wire::code::CHANGED, t().features.transfer_resume_offset_beyond_received)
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

#[cfg(windows)]
fn open_partial(root: &Path, target: &Path, key: &str) -> Result<(ReceiveParent, File)> {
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
/// Create the empty directory `item` under `root`.
pub(super) fn make_directory(root: &ReceiveRoot, item: &FileInfo) -> Result<()> {
    let relative = safe_relative(&item.rel_path)?;
    make_directory_at(root, &relative)
}

#[cfg(windows)]
fn make_directory_at(root: &Path, relative: &Path) -> Result<()> {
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
#[cfg(any(windows, test))]
pub(super) fn temp_path(root: &Path, relative: &Path, key: &str) -> PathBuf {
    let mut p = root.join(relative);
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    p.set_file_name(temp_name(&name, key));
    p
}

fn temp_name(name: &str, key: &str) -> String {
    format!(".{name}.{key}.downloading")
}
/// Set the final modification time (100 ns precision) and drop the hidden
/// attribute of a finished partial file.
#[cfg(windows)]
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
        "{}", t().features.transfer_received_size_mismatch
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
        #[cfg(windows)]
        let _locks = parent;
        #[cfg(windows)]
        let saved = save_partial(file, &root, &partial, &key, policy)?;
        #[cfg(target_os = "linux")]
        let saved = {
            let relative = safe_relative(&partial.target)?;
            save_partial(file, root, parent, &relative, &key, policy, partial.info.mtime_ns())?
        };
        if let Some(target) = saved {
            #[cfg(windows)]
            let target = target.to_str().context(t().features.transfer_target_name_invalid)?.replace('\\', "/");
            #[cfg(target_os = "linux")]
            let target = wire_path(&target)?;
            partial.target = target;
            partial.done = true;
        } else {
            partial.skipped = true;
        }
        Ok(partial)
    })
    .await?
}

#[cfg(windows)]
fn save_partial(
    file: File,
    root: &Path,
    partial: &PartialFile,
    key: &str,
    policy: i32,
) -> Result<Option<PathBuf>> {
    seal(&file, partial.info.mtime_ns())?;
    drop(file);
    let relative = safe_relative(&partial.target)?;
    let source = temp_path(root, &relative, key);
    let mut target = relative.clone();
    let mut replace = false;
    if std::fs::symlink_metadata(root.join(&target)).is_ok() {
        ensure!(
            not_link(&root.join(&target))?.is_file(),
            "{}", t().features.transfer_target_became_directory
        );
        match resume::on_conflict(&relative, policy, |name| {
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
pub(super) fn cleanup(root: &ReceiveRoot, key: &str, items: &[PartialFile]) -> Result<()> {
    ensure!(uuid::Uuid::parse_str(key).is_ok(), "{}", t().features.transfer_resume_task_invalid);
    for item in items
        .iter()
        .filter(|i| !i.done && !i.skipped && !i.info.directory)
    {
        let rel = safe_relative(&item.target)?;
        cleanup_partial(root, &rel, key)?;
    }
    Ok(())
}

#[cfg(windows)]
fn cleanup_partial(root: &Path, rel: &Path, key: &str) -> Result<()> {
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
pub(super) fn local_list(path: &str) -> Result<Vec<FileEntry>> {
    #[cfg(target_os = "linux")]
    if path == ":/" {
        let mut entries = vec![FileEntry {
            entry_type: entry::DRIVE,
            name: "/".into(),
            full_path: "/".into(),
            icon_type: "disk".into(),
            ..Default::default()
        }];
        if let Some(home) = linux::home_directory().filter(|p| p.as_path() != std::path::Path::new("/")) {
            let full_path = home.to_str().expect("home directory validated");
            entries.push(FileEntry {
                entry_type: entry::DIRECTORY,
                name: home.file_name().and_then(|n| n.to_str()).unwrap_or(full_path).to_owned(),
                full_path: full_path.to_owned(),
                icon_type: String::new(),
                ..Default::default()
            });
        }
        return Ok(entries);
    }
    #[cfg(windows)]
    if path == ":/" {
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
        return Ok(entries);
    }
    #[cfg(windows)]
    let entries_on_disk = std::fs::read_dir(canonical_dir(std::path::Path::new(path))?)?;
    #[cfg(target_os = "linux")]
    let root = ReceiveRoot::open(&local_path(path)?)?;
    #[cfg(target_os = "linux")]
    let entries_on_disk = root.entries()?;
    let mut entries = vec![];
    for e in entries_on_disk {
        let e = e?;
        let file_name = e.file_name();
        #[cfg(windows)]
        let (entry_path, m, name, link, hidden) = {
            use std::os::windows::fs::MetadataExt;
            let path = e.path();
            let m = std::fs::symlink_metadata(&path)?;
            let flags = m.file_attributes();
            (path, m, file_name.to_string_lossy().into_owned(), flags & 0x400 != 0, flags & 0x2 != 0)
        };
        #[cfg(target_os = "linux")]
        let (entry_path, m, name, link, hidden) = {
            // This browser's String paths cannot address invalid UTF-8 names
            // without risking operations on a different, similarly named file.
            let Some(name) = file_name.to_str() else { continue };
            let m = root.local_metadata(&file_name)?;
            let link = m.is_symlink();
            (root.path().join(&file_name), m, name.to_owned(), link, name.starts_with('.'))
        };
        entries.push(FileEntry {
            entry_type: match (m.is_dir(), link) {
                (true, true) => entry::DIRECTORY_LINK,
                (true, false) => entry::DIRECTORY,
                (false, true) => entry::FILE_LINK,
                (false, false) => entry::FILE,
            },
            name,
            size: m.len(),
            modified_ns: modified_ns(&m),
            full_path: entry_path.to_string_lossy().into_owned(),
            // Files carry their extension (with the dot) as the icon; the
            // root locations above use named icons instead.
            icon_type: if m.is_dir() {
                String::new()
            } else {
                entry_path.extension()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!(".{}", v.to_string_lossy()))
                    .unwrap_or_default()
            },
            hidden,
        });
        ensure!(entries.len() <= MAX_FILES, "{}", t().features.transfer_too_many_entries);
    }
    entries.sort_by(|a, b| {
        (a.entry_type >= entry::FILE, a.name.to_lowercase())
            .cmp(&(b.entry_type >= entry::FILE, b.name.to_lowercase()))
    });
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::wire::conflict;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("farwing-ft-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(dir).unwrap()
    }

    #[cfg(feature = "controller")]
    #[test]
    fn shared_history_reads_and_preserves_windows_resume_records() -> Result<()> {
        use super::super::local::NativeFiles;
        use farwing_client_core::features::file_transfer::storage::Store;

        let root = scratch("history");
        let folder = root
            .join("file-transfer")
            .join("2bd806c97f0e00af1a1fc3328fa763a9269723c8db8fac4f93af71db186d6e90");
        std::fs::create_dir_all(&folder)?;
        let path = folder.join("a2b3c4d5e6f7g2h3.json");
        let saved = serde_json::json!([{
            "key": "73024ca3-8011-427a-a60d-46821b67c939",
            "direction": "Download", "source": "D:\\data.bin", "destination": "C:\\Downloads",
            "policy": 2, "state": "Paused", "error": null, "total": 100, "confirmed": 40,
            "folder": "", "initialized": true, "started": true, "local_root": "C:\\Downloads",
            "files": [{"rel_path": "data.bin", "size": 100, "modified_ns": 12300, "directory": false}],
            "partial": [{
                "info": {"rel_path": "data.bin", "size": 100, "modified_ns": 12300, "directory": false},
                "target": "data (1).bin", "done": false, "skipped": false
            }]
        }]);
        std::fs::write(&path, serde_json::to_vec(&saved)?)?;
        let store = Store::new(&root, "alice", "a2b3c4d5e6f7g2h3")?;
        let mut records = store.load::<NativeFiles>()?;
        assert_eq!(serde_json::to_value(&records)?, saved);
        records[0].confirmed = 80;
        store.save(&records)?;
        let mut expected = saved;
        expected[0]["confirmed"] = 80.into();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?, expected);
        assert!(Store::new(&root, "bob", "a2b3c4d5e6f7g2h3")?.load::<NativeFiles>()?.is_empty());
        expected[0]["partial"][0]["target"] = "../outside.bin".into();
        std::fs::write(&path, serde_json::to_vec(&expected)?)?;
        assert!(store.load::<NativeFiles>().is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn unsafe_paths_and_device_names_are_rejected() {
        assert!(safe_relative("a/b/c.txt").is_ok());
        assert!(safe_relative("/absolute").is_err());
        assert!(safe_relative("a\0b").is_err());
        assert!(validate_manifest(&[
            FileInfo::directory("a/b".into()),
            FileInfo::file("A\\B".into(), 1, 0),
        ]).is_err());
        for bad in ["", "../x", "a/../b", "a//b", "con", "LPT1.txt", "a/nul.txt", "x:y", "dot."] {
            assert!(safe_relative(bad).is_err(), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_local_paths_require_a_drive() {
        assert!(local_path("C:\\Windows\\..\\x").is_err());
        assert!(local_path("\\\\server\\share").is_err());
        assert!(local_path("relative\\path").is_err());
        assert_eq!(local_path("C:").unwrap(), PathBuf::from("C:\\"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn posix_paths_preserve_literal_names_but_do_not_rewrite_them_on_the_wire() {
        assert_eq!(local_path("/").unwrap(), PathBuf::from("/"));
        assert_eq!(local_path("/tmp/ a:\\b. ").unwrap(), PathBuf::from("/tmp/ a:\\b. "));
        for bad in ["/tmp/../x", "/tmp/./x", "C:\\Windows", "relative/path"] {
            assert!(local_path(bad).is_err(), "{bad}");
        }
        let root = scratch("posix-paths");
        let path = root.join("name\\literal.txt");
        std::fs::write(&path, b"literal").unwrap();
        assert!(scan(&path, &CancellationToken::new()).is_err());
        std::fs::remove_file(path).unwrap();
        let path = root.join("directory\\name");
        std::fs::create_dir(&path).unwrap();
        assert!(scan(&path, &CancellationToken::new()).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scan_lists_files_and_empty_directories() {
        let root = scratch("scan");
        let source = root.join("tree");
        std::fs::create_dir_all(source.join("sub/empty")).unwrap();
        std::fs::create_dir_all(source.join("blank")).unwrap();
        std::fs::write(source.join("sub/a.txt"), b"abc").unwrap();
        #[cfg(target_os = "linux")]
        File::open(source.join("sub/a.txt"))
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_nanos(1_600_000_000_123_456_789))
            .unwrap();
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
        #[cfg(target_os = "linux")]
        assert_eq!(files[1].modified_ns, 1_600_000_000_123_456_700);
        let (_, folder, files) = scan(&source.join("blank"), &CancellationToken::new()).unwrap();
        assert_eq!(folder, "blank");
        assert!(files.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn plan_resumes_from_the_partial_and_finish_applies_the_policy() {
        let root = scratch("plan");
        #[cfg(windows)]
        let destination = &root;
        #[cfg(target_os = "linux")]
        let destination = &ReceiveRoot::open(&root).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let item = FileInfo::file("d/f.bin".into(), 6, 1_600_000_000_123_456_700);
        // Nothing received yet: start at zero.
        let fresh = plan(destination, &key, &item, conflict::RENAME, None).unwrap();
        assert_eq!(fresh.plan, wire::ItemPlan::default());
        let mut receiving = open(destination, &key, &fresh.partial, 0).unwrap();
        let temp = temp_path(&root, Path::new("d/f.bin"), &key);
        assert!(temp.is_file());
        #[cfg(windows)]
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
        let resumed = plan(destination, &key, &item, conflict::RENAME, Some(&fresh.partial)).unwrap();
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
        let mut receiving = open(destination, &key, &resumed.partial, 4).unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncWriteExt;
            receiving.file.write_all(b"ef").await.unwrap();
            receiving.position = 6;
            let done = finish(receiving, destination, &key, conflict::RENAME).await.unwrap();
            assert!(done.done);
            assert_eq!(done.target, "d/f (1).bin");
        });
        assert_eq!(std::fs::read(root.join("d/f (1).bin")).unwrap(), b"abcdef");
        assert_eq!(std::fs::read(root.join("d/f.bin")).unwrap(), b"old");
        let saved = std::fs::metadata(root.join("d/f (1).bin")).unwrap();
        #[cfg(windows)]
        assert_eq!(saved.file_attributes() & FILE_ATTRIBUTE_HIDDEN, 0);
        assert_eq!(modified_ns(&saved), 1_600_000_000_123_456_700);
        assert!(!temp.exists());
        // The skip policy skips an existing target up front.
        let skipped = plan(destination, &key, &item, conflict::SKIP, None).unwrap();
        assert!(skipped.plan.skip && skipped.partial.skipped);
        // Overwrite an existing target, then recover a save made just before
        // the record update using its size and mtime.
        let replace = plan(destination, &key, &item, conflict::OVERWRITE, None).unwrap();
        let mut receiving = open(destination, &key, &replace.partial, 0).unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncWriteExt;
            receiving.file.write_all(b"uvwxyz").await.unwrap();
            receiving.position = 6;
            let done = finish(receiving, destination, &key, conflict::OVERWRITE).await.unwrap();
            assert!(done.done);
            assert_eq!(done.target, "d/f.bin");
        });
        assert_eq!(std::fs::read(root.join("d/f.bin")).unwrap(), b"uvwxyz");
        let recovered = plan(destination, &key, &item, conflict::OVERWRITE, Some(&replace.partial)).unwrap();
        assert!(recovered.plan.skip && recovered.partial.done);

        // A collision after planning is also skipped, and its partial is dropped.
        let late = FileInfo::file("d/late.bin".into(), 0, 0);
        let late = plan(destination, &key, &late, conflict::SKIP, None).unwrap();
        assert!(!late.plan.skip);
        let receiving = open(destination, &key, &late.partial, 0).unwrap();
        std::fs::write(root.join("d/late.bin"), b"new").unwrap();
        let done = runtime.block_on(finish(receiving, destination, &key, conflict::SKIP)).unwrap();
        assert!(done.skipped);
        assert_eq!(std::fs::read(root.join("d/late.bin")).unwrap(), b"new");
        assert!(!temp_path(&root, Path::new("d/late.bin"), &key).exists());

        let abandoned = FileInfo::file("d/abandoned.bin".into(), 1, 0);
        let abandoned = plan(destination, &key, &abandoned, conflict::OVERWRITE, None).unwrap();
        drop(open(destination, &key, &abandoned.partial, 0).unwrap());
        let temp = temp_path(&root, Path::new(&abandoned.partial.target), &key);
        assert!(temp.exists());
        cleanup(destination, &key, &[abandoned.partial]).unwrap();
        assert!(!temp.exists());
        make_directory(destination, &FileInfo::directory("nested/empty".into())).unwrap();
        assert!(root.join("nested/empty").is_dir());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(source);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn download_cannot_follow_links_outside_the_selected_directory() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let local = scratch("download-links");
        let outside = scratch("download-outside");
        let root = ReceiveRoot::open(&local).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let item = FileInfo::file("other/f.bin".into(), 0, 0);
        let partial = plan(&root, &key, &item, conflict::OVERWRITE, None).unwrap().partial;
        let outside_partial = temp_path(&outside, Path::new("f.bin"), &key);
        fs::write(&outside_partial, b"untouched").unwrap();
        symlink(&outside, local.join("other")).unwrap();

        assert!(open(&root, &key, &partial, 0).is_err());
        assert!(plan(&root, &key, &item, conflict::OVERWRITE, Some(&partial)).is_err());
        assert!(cleanup(&root, &key, std::slice::from_ref(&partial)).is_err());
        assert!(make_directory(&root, &FileInfo::directory("other/empty".into())).is_err());
        assert!(linux::download_target(&local, "other", conflict::OVERWRITE).is_err());
        assert!(linux::resume_target(&local, &local.join("other")).is_err());
        assert_eq!(fs::read(&outside_partial).unwrap(), b"untouched");
        assert!(!outside.join("empty").exists());

        let renamed = linux::download_target(&local, "other", conflict::RENAME).unwrap();
        assert_eq!(renamed.path(), local.join("other (1)"));

        // A substituted partial can be a link even when all its parents are real.
        fs::remove_file(local.join("other")).unwrap();
        fs::create_dir(local.join("other")).unwrap();
        let local_partial = temp_path(&local, Path::new(&partial.target), &key);
        symlink(&outside_partial, &local_partial).unwrap();
        assert!(open(&root, &key, &partial, 0).is_err());
        assert!(cleanup(&root, &key, std::slice::from_ref(&partial)).is_err());
        fs::remove_file(&local_partial).unwrap();
        // O_NOFOLLOW cannot detect hard links; an existing partial must have one name.
        fs::hard_link(&outside_partial, &local_partial).unwrap();
        assert!(open(&root, &key, &partial, 0).is_err());
        assert!(cleanup(&root, &key, &[partial]).is_err());
        assert_eq!(fs::read(outside_partial).unwrap(), b"untouched");
        fs::remove_dir_all(local).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn long_final_name_survives_a_resumed_download() {
        use tokio::io::AsyncWriteExt;

        let local = scratch("download-long-name");
        let root = ReceiveRoot::open(&local).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let item = FileInfo::file(format!("{}.bin", "x".repeat(240)), 2, 0);
        let fresh = plan(&root, &key, &item, conflict::OVERWRITE, None).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut receiving = open(&root, &key, &fresh.partial, 0).unwrap();
            receiving.file.write_all(b"a").await.unwrap();
            receiving.file.flush().await.unwrap();
            drop(receiving);
            let resume = plan(&root, &key, &item, conflict::OVERWRITE, Some(&fresh.partial)).unwrap();
            assert_eq!(resume.plan.offset, 1);
            let mut receiving = open(&root, &key, &resume.partial, 1).unwrap();
            receiving.file.write_all(b"b").await.unwrap();
            receiving.position = 2;
            let done = finish(receiving, &root, &key, conflict::OVERWRITE).await.unwrap();
            assert_eq!(done.target, item.rel_path);
        });
        assert_eq!(std::fs::read(local.join(&item.rel_path)).unwrap(), b"ab");
        assert_eq!(std::fs::read_dir(&local).unwrap().count(), 1);
        std::fs::remove_dir_all(local).unwrap();
    }
}
