//! Linux pathname operations. Remote names are walked relative to the open
//! download directory; local names use POSIX rules, not FILE v2/Win32 rules.
use super::{
    model::{FileEntry, entry},
    storage::{push_entry, safe_relative, temp_name, wire_modified_ns},
    wire::conflict,
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::{
    plan::{Existing, numbered_names},
    storage::Change,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CString, OsStr},
    fs::{self, File, Metadata, OpenOptions, ReadDir},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

pub(super) type ReceiveRoot = Directory;
pub(super) type ParentLease = Directory;

fn home_directory() -> Option<PathBuf> {
    let path = std::env::home_dir()?;
    path.to_str()?;
    Directory::open(&path).ok().map(|dir| dir.path)
}

pub(super) fn default_local_directory() -> Option<PathBuf> {
    let home = home_directory()?;
    let downloads = home.join("Downloads");
    Some(if Directory::open(&downloads).is_ok() {
        downloads
    } else {
        home
    })
}

pub(super) fn locations() -> Vec<FileEntry> {
    let mut entries = vec![FileEntry {
        entry_type: entry::DRIVE,
        name: "/".into(),
        full_path: "/".into(),
        icon_type: "disk".into(),
        ..Default::default()
    }];
    if let Some(home) = home_directory().filter(|p| p.as_path() != Path::new("/")) {
        let full_path = home.to_str().expect("home directory validated");
        entries.push(FileEntry {
            entry_type: entry::DIRECTORY,
            name: home.file_name().and_then(|n| n.to_str()).unwrap_or(full_path).to_owned(),
            full_path: full_path.to_owned(),
            icon_type: String::new(),
            ..Default::default()
        });
    }
    entries
}

pub(super) fn directory_entries(path: &str) -> Result<Vec<FileEntry>> {
    let root = Directory::open(&local_path(path)?)?;
    let mut entries = Vec::new();
    for entry in root.entries()? {
        let file_name = entry?.file_name();
        // A lossy conversion could address another file with a similar name.
        let Some(name) = file_name.to_str() else { continue };
        let metadata = root.local_metadata(&file_name)?;
        push_entry(
            &mut entries,
            &root.path.join(&file_name),
            name.to_owned(),
            &metadata,
            metadata.is_symlink(),
            name.starts_with('.'),
        )?;
    }
    Ok(entries)
}

fn local_path(value: &str) -> Result<PathBuf> {
    if value == ":/Default" {
        return default_local_directory().context(t().features.transfer_downloads_unavailable);
    }
    absolute(Path::new(value))
}

fn absolute(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "{}", t().features.transfer_local_absolute_only);
    let bytes = path.as_os_str().as_bytes();
    ensure!(
        !bytes.contains(&0) && !bytes.split(|&b| b == b'/').any(|p| matches!(p, b"." | b"..")),
        "{}", t().features.transfer_unsafe_path
    );
    let path: PathBuf = path.components().collect();
    check_unprotected(&path, false)?;
    Ok(path)
}

fn check_unprotected(path: &Path, include_ancestors: bool) -> Result<()> {
    if let Ok(base) = crate::product::local_app_data() {
        let protected = base.join(crate::product::PRODUCT_NAME);
        let intersects = |root: &Path| {
            path.starts_with(root) || include_ancestors && root.starts_with(path)
        };
        ensure!(
            !intersects(&protected) && !fs::canonicalize(protected).is_ok_and(|p| intersects(&p)),
            "{}", t().features.transfer_protected_path
        );
    }
    Ok(())
}

fn c_name(name: &OsStr) -> Result<CString> {
    let bytes = name.as_bytes();
    ensure!(
        !bytes.is_empty() && !matches!(bytes, b"." | b"..") && !bytes.contains(&b'/'),
        "{}", t().features.transfer_unsafe_path
    );
    Ok(CString::new(bytes).context(t().features.transfer_unsafe_path)?)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn opened(fd: libc::c_int) -> Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: the call returned a fresh descriptor; File takes sole ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn status(result: libc::c_int) -> Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn if_present<T>(value: Result<T>) -> Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

fn exists_error(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
}

fn open_at(parent: &File, name: &OsStr, flags: libc::c_int, mode: libc::mode_t, confined: bool) -> Result<File> {
    let name = c_name(name)?;
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = if confined {
        // SAFETY: open_how is a C struct of three integers; all zero bits are valid.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = flags as u64;
        how.mode = mode as u64;
        // Bind mounts also redirect path resolution. Users can select a mount
        // as their destination, but remote entries cannot cross into one.
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;
        // SAFETY: the directory fd is live and both pointers are valid for the syscall.
        unsafe {
            libc::syscall(
                libc::SYS_openat2,
                parent.as_raw_fd(),
                name.as_ptr(),
                &raw const how,
                std::mem::size_of_val(&how),
            ) as libc::c_int
        }
    } else {
        // SAFETY: the directory fd is live and the name is NUL-terminated.
        unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, mode) }
    };
    opened(fd)
}

#[derive(Clone)]
pub(super) struct Directory {
    path: PathBuf,
    fd: Arc<File>,
}

impl AsRef<Path> for Directory {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let mut fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open("/")?;
        for name in path.components().skip(1) {
            fd = open_at(&fd, name.as_os_str(), libc::O_PATH | libc::O_DIRECTORY, 0, false)?;
        }
        Ok(Self { path, fd: Arc::new(fd) })
    }

    fn child(&self, name: &OsStr, create: bool) -> Result<Self> {
        let path = self.path.join(name);
        check_unprotected(&path, false)?;
        let open = || open_at(&self.fd, name, libc::O_PATH | libc::O_DIRECTORY, 0, true);
        let fd = if create {
            match if_present(open())? {
                Some(fd) => fd,
                None => {
                    if let Err(e) = self.mkdir(name) {
                        if !exists_error(&e) {
                            return Err(e);
                        }
                    }
                    open()?
                }
            }
        } else {
            open()?
        };
        Ok(Self { path, fd: Arc::new(fd) })
    }

    fn parent(&self, relative: &Path, create: bool) -> Result<Self> {
        let mut parent = self.clone();
        for part in relative.parent().expect("checked relative name").components() {
            parent = parent.child(part.as_os_str(), create)?;
        }
        Ok(parent)
    }

    fn entries(&self) -> Result<ReadDir> {
        // Reopen the already checked directory; never resolve its old name.
        Ok(fs::read_dir(fd_path(&self.fd))?)
    }

    fn local_metadata(&self, name: &OsStr) -> Result<Metadata> {
        Ok(open_at(&self.fd, name, libc::O_PATH, 0, false)?.metadata()?)
    }

    fn entry(&self, name: &OsStr) -> Result<Option<File>> {
        check_unprotected(&self.path.join(name), false)?;
        if_present(open_at(&self.fd, name, libc::O_PATH, 0, true))
    }

    fn mkdir(&self, name: &OsStr) -> Result<()> {
        check_unprotected(&self.path.join(name), false)?;
        let name = c_name(name)?;
        // SAFETY: the directory fd is live and the name is NUL-terminated.
        status(unsafe { libc::mkdirat(self.fd.as_raw_fd(), name.as_ptr(), 0o777) })
    }

    fn rename(&self, old: &OsStr, new: &OsStr, replace: bool) -> Result<()> {
        check_unprotected(&self.path.join(new), false)?;
        let (old, new) = (c_name(old)?, c_name(new)?);
        let fd = self.fd.as_raw_fd();
        // SAFETY: the directory fd is live and both names are NUL-terminated.
        status(unsafe {
            if replace {
                libc::renameat(fd, old.as_ptr(), fd, new.as_ptr())
            } else {
                libc::renameat2(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_NOREPLACE)
            }
        })
    }

    fn unlink(&self, name: &OsStr, directory: bool) -> Result<()> {
        let name = c_name(name)?;
        // SAFETY: the directory fd is live and the name is NUL-terminated.
        status(unsafe {
            libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), if directory { libc::AT_REMOVEDIR } else { 0 })
        })
    }

    fn partial_name(&self, relative: &Path, key: &str) -> String {
        let name = leaf(relative).to_str().expect("checked manifest name");
        let partial = temp_name(name, key);
        // SAFETY: the directory fd is live; fpathconf takes no pointers.
        let max = unsafe { libc::fpathconf(self.fd.as_raw_fd(), libc::_PC_NAME_MAX) };
        if max >= 0 && partial.len() > max as usize {
            // The final name itself may fit NAME_MAX without room for the suffix.
            // Keep the alternative stable across pause/cleanup, without new record fields.
            let digest = Sha256::digest(name.as_bytes());
            // The different suffix shape cannot collide with a normal partial.
            format!(".{key}-{digest:x}.downloading")
        } else {
            partial
        }
    }
}

fn leaf(path: &Path) -> &OsStr {
    path.file_name().expect("checked relative name")
}

fn reopen_file(entry: &File, writable: bool) -> Result<File> {
    Ok(OpenOptions::new().read(true).write(writable).open(fd_path(entry))?)
}

fn partial_metadata(entry: &File, replaced: &'static str) -> Result<Metadata> {
    let meta = entry.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1, "{replaced}");
    Ok(meta)
}

fn local_entry(path: &Path) -> Result<File> {
    let path = absolute(path)?;
    if let Some(parent) = path.parent() {
        let parent = Directory::open(parent)?;
        open_at(&parent.fd, leaf(&path), libc::O_PATH, 0, false)
    } else {
        Ok(Directory::open(&path)?.fd.try_clone()?)
    }
}

pub(super) fn wire_path(path: &Path) -> Result<String> {
    let name = path.to_str().context(t().features.transfer_file_name_invalid)?;
    // Backslash is a literal POSIX filename character, not a separator.
    ensure!(!name.contains('\\'), "{}", t().features.transfer_unsafe_path);
    Ok(name.to_owned())
}

pub(super) fn canonical_source(path: &Path, metadata: &Metadata) -> Result<PathBuf> {
    let path = absolute(path)?;
    if metadata.is_dir() && let Some(folder) = path.file_name() {
        let folder = folder.to_str().context(t().features.transfer_folder_name_invalid)?;
        ensure!(!folder.contains('\\'), "{}", t().features.transfer_unsafe_path);
        safe_relative(folder)?;
    }
    Ok(path)
}

pub(super) fn not_link(path: &Path) -> Result<Metadata> {
    let meta = local_entry(path)?.metadata()?;
    ensure!(
        meta.is_dir() || meta.is_file(),
        "{}", (t().features.transfer_link_not_allowed)(&path.display().to_string())
    );
    Ok(meta)
}

pub(super) fn scan_dir(path: &Path) -> Result<ReadDir> {
    Directory::open(path)?.entries()
}

pub(super) fn open_source_file(root: &Path, relative: &Path) -> Result<File> {
    let entry = local_entry(&root.join(relative))?;
    ensure!(entry.metadata()?.is_file(), "{}", t().features.transfer_source_changed);
    reopen_file(&entry, false)
}

pub(super) fn destination_key(path: &str) -> String {
    Path::new(path).components().collect::<PathBuf>().to_string_lossy().into_owned()
}

pub(super) fn download_exists(dest: &Path, relative: &Path) -> Result<bool> {
    contains(&Directory::open(dest)?, relative)
}

pub(super) fn contains(root: &Directory, relative: &Path) -> Result<bool> {
    match if_present(root.parent(relative, false))? {
        Some(parent) => Ok(parent.entry(leaf(relative))?.is_some()),
        None => Ok(false),
    }
}

pub(super) fn download_target(destination: &Path, folder: &str, policy: i32) -> Result<Directory> {
    let root = Directory::open(destination)?;
    if folder.is_empty() {
        return Ok(root);
    }
    let relative = safe_relative(folder)?;
    ensure!(relative.components().count() == 1, "{}", t().features.transfer_remote_folder_has_path);
    let name = relative.as_os_str();
    if policy != conflict::RENAME {
        return root.child(name, true);
    }
    for n in 0..10000 {
        let candidate = if n == 0 { folder.to_owned() } else { format!("{folder} ({n})") };
        match root.mkdir(OsStr::new(&candidate)) {
            Ok(()) => return root.child(OsStr::new(&candidate), false),
            Err(e) if exists_error(&e) => {}
            Err(e) => return Err(e),
        }
    }
    anyhow::bail!("{}", t().features.transfer_target_folder_unavailable)
}

pub(super) fn resume_target(destination: &Path, selected: &Path) -> Result<Option<Directory>> {
    let destination = absolute(destination)?;
    let selected = absolute(selected)?;
    let relative = selected.strip_prefix(&destination).context(t().features.transfer_location_outside)?;
    ensure!(relative.components().count() <= 1, "{}", t().features.transfer_location_outside);
    let Some(root) = if_present(Directory::open(&destination))? else {
        return Ok(None);
    };
    if relative.as_os_str().is_empty() {
        Ok(Some(root))
    } else {
        if_present(root.child(relative.as_os_str(), false))
    }
}

pub(super) fn inspect_partial(root: &Directory, key: &str, name: &str, size: u64) -> Result<Existing> {
    let relative = safe_relative(name)?;
    let Some(parent) = if_present(root.parent(&relative, false))? else {
        return Ok(Existing::Missing);
    };
    let name = parent.partial_name(&relative, key);
    if let Some(entry) = parent.entry(OsStr::new(&name))? {
        let offset = partial_metadata(&entry, t().features.transfer_resume_temp_replaced)?.len();
        return Existing::partial(&mut reopen_file(&entry, false)?, offset, size);
    }
    if let Some(entry) = parent.entry(leaf(&relative))? {
        let meta = entry.metadata()?;
        if meta.is_file() {
            return Ok(Existing::Saved { size: meta.len(), modified_ns: wire_modified_ns(&meta) });
        }
    }
    Ok(Existing::Missing)
}

pub(super) fn open_partial(root: &Directory, relative: &Path, key: &str) -> Result<(Directory, File)> {
    let parent = root.parent(relative, true)?;
    check_unprotected(&parent.path.join(leaf(relative)), false)?;
    let name = parent.partial_name(relative, key);
    let name = OsStr::new(&name);
    check_unprotected(&parent.path.join(name), false)?;
    let file = match open_at(&parent.fd, name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600, true) {
        Ok(file) => file,
        Err(e) if exists_error(&e) => {
            let entry = parent.entry(name)?.context(t().features.transfer_resume_temp_replaced)?;
            partial_metadata(&entry, t().features.transfer_resume_temp_replaced)?;
            reopen_file(&entry, true)?
        }
        Err(e) => return Err(e),
    };
    partial_metadata(&file, t().features.transfer_resume_temp_replaced)?;
    Ok((parent, file))
}

pub(super) fn make_directory_at(root: &Directory, relative: &Path) -> Result<()> {
    root.parent(relative, true)?.child(leaf(relative), true)?;
    Ok(())
}

fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

pub(super) fn save_partial(
    file: File,
    root: Directory,
    parent: Directory,
    relative: &Path,
    key: &str,
    policy: i32,
    mtime_ns: u64,
) -> Result<Option<PathBuf>> {
    let named_parent = root.parent(relative, false)?;
    ensure!(same_inode(&parent.fd.metadata()?, &named_parent.fd.metadata()?), "{}", t().features.transfer_location_outside);
    let source = parent.partial_name(relative, key);
    let source = OsStr::new(&source);
    let replaced = t().features.transfer_temp_replaced;
    let entry = parent.entry(source)?.context(replaced)?;
    ensure!(same_inode(&partial_metadata(&file, replaced)?, &partial_metadata(&entry, replaced)?), "{replaced}");
    if mtime_ns != 0 {
        file.set_modified(UNIX_EPOCH + Duration::from_nanos(mtime_ns / 100 * 100))?;
        file.sync_all()?;
    }
    let target = leaf(relative);
    if let Some(entry) = parent.entry(target)? {
        ensure!(entry.metadata()?.is_file(), "{}", t().features.transfer_target_became_directory);
    }
    match parent.rename(source, target, policy == conflict::OVERWRITE) {
        Ok(()) => return Ok(Some(relative.to_owned())),
        Err(e) if exists_error(&e) => {}
        Err(e) => return Err(e).context(t().features.transfer_save_failed),
    }
    if policy == conflict::SKIP {
        parent.unlink(source, false)?;
        return Ok(None);
    }
    for name in numbered_names(relative)? {
        match parent.rename(source, OsStr::new(&name), false) {
            Ok(()) => return Ok(Some(relative.with_file_name(name))),
            Err(e) if exists_error(&e) => {}
            Err(e) => return Err(e).context(t().features.transfer_save_failed),
        }
    }
    anyhow::bail!("{}", t().features.transfer_unique_name_unavailable)
}

pub(super) fn cleanup_partial(root: &Directory, relative: &Path, key: &str) -> Result<()> {
    let Some(parent) = if_present(root.parent(relative, false))? else {
        return Ok(());
    };
    let name = parent.partial_name(relative, key);
    let name = OsStr::new(&name);
    if let Some(entry) = parent.entry(name)? {
        partial_metadata(&entry, t().features.transfer_temp_replaced)?;
        if_present(parent.unlink(name, false))?;
    }
    Ok(())
}

pub(super) fn manage(path: &str, action: Change, stop: &CancellationToken) -> Result<()> {
    let path = local_path(path)?;
    ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
    if let Change::Create(name) = &action {
        return Directory::open(&path)?.mkdir(OsStr::new(name));
    }
    check_unprotected(&path, true)?;
    let parent = path.parent().context(t().features.transfer_cannot_use_drive_root)?;
    let parent = Directory::open(parent)?;
    let current = leaf(&path);
    match action {
        Change::Create(_) => unreachable!(),
        Change::Rename(name) => parent.rename(current, OsStr::new(&name), false).map_err(|e| {
            if exists_error(&e) { anyhow::anyhow!("{}", t().features.transfer_name_exists) } else { e }
        }),
        Change::Delete { recursive: false } => parent.unlink(current, false),
        Change::Delete { recursive: true } => remove_tree(&parent, current, stop),
    }
}

fn remove_tree(parent: &Directory, name: &OsStr, stop: &CancellationToken) -> Result<()> {
    let dir = parent.child(name, false)?;
    for entry in dir.entries()? {
        ensure!(!stop.is_cancelled(), "{}", t().features.transfer_cancelled);
        let name = entry?.file_name();
        let file = dir.entry(&name)?.context(t().features.transfer_file_path_invalid)?;
        if file.metadata()?.is_dir() {
            remove_tree(&dir, &name, stop)?;
        } else {
            dir.unlink(&name, false)?;
        }
    }
    parent.unlink(name, true)
}
