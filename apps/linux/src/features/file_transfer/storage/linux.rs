//! Linux pathname operations. Remote names are walked relative to the open
//! download directory; local names use POSIX rules, not FILE v2/Win32 rules.
use super::{Existing, safe_relative, temp_name, wire::conflict, wire_modified_ns};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_client_core::features::file_transfer::storage::Change;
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

pub(in crate::features::file_transfer) fn home_directory() -> Option<PathBuf> {
    let path = std::env::home_dir()?;
    path.to_str()?;
    Directory::open(&path).ok().map(|dir| dir.path)
}

pub(in crate::features::file_transfer) fn local_path(value: &str) -> Result<PathBuf> {
    if value == ":/Default" {
        return super::default_local_directory().context(t().features.transfer_downloads_unavailable);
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
pub(in crate::features::file_transfer) struct Directory {
    path: PathBuf,
    fd: Arc<File>,
}

impl AsRef<Path> for Directory {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Directory {
    pub(in crate::features::file_transfer) fn open(path: &Path) -> Result<Self> {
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

    pub(in crate::features::file_transfer) fn entries(&self) -> Result<ReadDir> {
        // Reopen the already checked directory; never resolve its old name.
        Ok(fs::read_dir(fd_path(&self.fd))?)
    }

    pub(in crate::features::file_transfer) fn local_metadata(&self, name: &OsStr) -> Result<Metadata> {
        Ok(open_at(&self.fd, name, libc::O_PATH, 0, false)?.metadata()?)
    }

    fn entry(&self, name: &OsStr) -> Result<Option<File>> {
        check_unprotected(&self.path.join(name), false)?;
        if_present(open_at(&self.fd, name, libc::O_PATH, 0, true))
    }

    pub(in crate::features::file_transfer) fn contains(&self, relative: &Path) -> Result<bool> {
        Ok(self.find(relative)?.is_some())
    }

    fn find(&self, relative: &Path) -> Result<Option<File>> {
        match if_present(self.parent(relative, false))? {
            Some(parent) => parent.entry(leaf(relative)),
            None => Ok(None),
        }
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

pub(super) fn canonical_source(path: &Path) -> Result<PathBuf> {
    absolute(path)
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

pub(in crate::features::file_transfer) fn download_target(destination: &Path, folder: &str, policy: i32) -> Result<Directory> {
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

pub(in crate::features::file_transfer) fn resume_target(destination: &Path, selected: &Path) -> Result<Option<Directory>> {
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

fn numbered_names(relative: &Path) -> Result<impl Iterator<Item = String> + '_> {
    let stem = relative
        .file_stem()
        .and_then(|s| s.to_str())
        .context(t().features.transfer_file_name_invalid)?;
    let ext = relative
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    Ok((1..10000).map(move |n| format!("{stem} ({n}){ext}")))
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

pub(in crate::features::file_transfer) fn manage(path: &str, action: Change, stop: &CancellationToken) -> Result<()> {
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
