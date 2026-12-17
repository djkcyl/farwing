//! Linux file copies for the shared clipboard and drag wire format.
use super::{FILE_BLOCK, MAX_DATA, MAX_FILES, safe_name, wire::FileItem};
use anyhow::{Result, anyhow, bail, ensure};
use std::{
    collections::HashSet,
    ffi::{CString, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};
use url::Url;

const DIRECTORY: u32 = 0x10;
const NORMAL: u32 = 0x80;
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;

pub(super) fn file_paths(mime: &str, data: &[u8]) -> Result<Vec<PathBuf>> {
    ensure!(data.len() <= MAX_DATA, "clipboard URI list is too large");
    let mut lines = std::str::from_utf8(data)?.lines();
    match mime {
        "text/uri-list" | "application/x-kde4-urilist" => {}
        "x-special/gnome-copied-files" => {
            ensure!(
                matches!(lines.next(), Some("copy" | "cut")),
                "invalid GNOME file list"
            );
        }
        _ => bail!("unsupported clipboard file MIME: {mime}"),
    }
    let mut paths = Vec::new();
    for line in lines.filter(|line| !line.is_empty() && !line.starts_with('#')) {
        ensure!(paths.len() < MAX_FILES, "too many clipboard files");
        paths.push(file_uri_path(line)?);
    }
    ensure!(!paths.is_empty(), "empty clipboard file list");
    Ok(paths)
}

fn file_uri_path(uri: &str) -> Result<PathBuf> {
    let (scheme, rest) = uri
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid file URI"))?;
    ensure!(
        scheme.eq_ignore_ascii_case("file"),
        "expected a local file URI"
    );
    let encoded = if let Some(authority) = rest.strip_prefix("//") {
        let slash = authority
            .find('/')
            .ok_or_else(|| anyhow!("file URI has no path"))?;
        let host = &authority[..slash];
        ensure!(
            host.is_empty() || host.eq_ignore_ascii_case("localhost"),
            "nonlocal file URI"
        );
        &authority[slash..]
    } else {
        rest
    };
    ensure!(
        !encoded
            .bytes()
            .any(|b| b <= b' ' || matches!(b, b'?' | b'#' | b'\\' | 127)),
        "invalid character in file URI"
    );

    // Decode before validating the path, without URL normalization of dot
    // segments or conversion of an escaped separator into a real separator.
    let mut path = Vec::new();
    let mut bytes = encoded.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            path.push(b);
            continue;
        }
        let mut hex = || bytes.next().and_then(|byte| (byte as char).to_digit(16));
        let high = hex().ok_or_else(|| anyhow!("invalid file URI escape"))?;
        let low = hex().ok_or_else(|| anyhow!("invalid file URI escape"))?;
        let decoded = (high * 16 + low) as u8;
        ensure!(decoded != b'/', "escaped path separator in file URI");
        path.push(decoded);
    }
    let path = PathBuf::from(OsStr::from_bytes(&path));
    absolute_path(&path)?;
    offered_name(&path)?;
    Ok(path)
}

pub(super) fn uri_list(paths: &[PathBuf]) -> Result<Vec<u8>> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_FILES,
        "invalid clipboard file count"
    );
    let mut result = Vec::new();
    for path in paths {
        absolute_path(path)?;
        offered_name(path)?;
        let uri = Url::from_file_path(path).map_err(|()| anyhow!("cannot encode file URI"))?;
        ensure!(
            result.len() + uri.as_str().len() + 2 <= MAX_DATA,
            "clipboard URI list is too large"
        );
        result.extend_from_slice(uri.as_str().as_bytes());
        result.extend_from_slice(b"\r\n");
    }
    Ok(result)
}

fn absolute_path(path: &Path) -> Result<()> {
    let bytes = path.as_os_str().as_bytes();
    ensure!(
        bytes.starts_with(b"/")
            && !bytes.starts_with(b"//")
            && !bytes.contains(&0)
            && !bytes
                .split(|&b| b == b'/')
                .any(|part| matches!(part, b"." | b"..")),
        "invalid absolute path for clipboard files"
    );
    Ok(())
}

fn offered_name(path: &Path) -> Result<&str> {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("unsupported clipboard file name"))?;
    ensure!(
        !name.contains('\\') && safe_name(name),
        "unsafe clipboard file name"
    );
    Ok(name)
}

/// `O_PATH | O_NOFOLLOW` opens the entry itself, even if it is a symlink or
/// a special file. No byte I/O is done before the entry's type is checked.
fn open_entry(parent: &File, name: &OsStr) -> Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: `parent` owns the directory fd; `name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `openat` returned a fresh descriptor, owned by this `File`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_absolute(path: &Path) -> Result<File> {
    absolute_path(path)?;
    let mut entry = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open("/")?;
    for part in path.components().skip(1) {
        // The next open uses the previous directory fd rather than resolving
        // the pathname again. A symlink fd is not a directory, so it fails.
        entry = open_entry(&entry, part.as_os_str())?;
    }
    Ok(entry)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[derive(PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    /// Detect source changes and inode reuse after the list was prepared.
    changed: (i64, i64),
}

impl From<&Metadata> for FileIdentity {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

fn single_regular_file(meta: &Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1
}

struct LocalFile {
    path: PathBuf,
    item: FileItem,
    identity: FileIdentity,
}

/// Descriptors and indices do not change after preparation. File contents are
/// opened and read on demand; a large offer does not hold one fd per file.
pub(super) struct LocalFiles(Vec<LocalFile>);

impl LocalFiles {
    pub(super) fn prepare(paths: Vec<PathBuf>) -> Result<Self> {
        ensure!(
            !paths.is_empty() && paths.len() <= MAX_FILES,
            "invalid clipboard file count"
        );
        let mut files = Vec::new();
        let mut roots = HashSet::new();
        for path in paths {
            let name = offered_name(&path)?.to_owned();
            ensure!(roots.insert(name.clone()), "duplicate clipboard file name");
            collect(&open_absolute(&path)?, path, name, &mut files)?;
        }
        Ok(Self(files))
    }

    pub(super) fn items(&self) -> Vec<FileItem> {
        self.0.iter().map(|file| file.item.clone()).collect()
    }

    pub(super) fn read(&self, index: u32, offset: u64, length: usize) -> Result<Vec<u8>> {
        let file = self
            .0
            .get(index as usize)
            .ok_or_else(|| anyhow!("invalid clipboard file index"))?;
        ensure!(
            length <= FILE_BLOCK,
            "clipboard file read exceeds the block size"
        );
        ensure!(
            file.item.attributes & DIRECTORY == 0,
            "clipboard directory has no contents"
        );
        let entry = open_absolute(&file.path)?;
        let meta = entry.metadata()?;
        ensure!(
            single_regular_file(&meta) && FileIdentity::from(&meta) == file.identity,
            "clipboard source file changed"
        );
        // Reopen the checked inode rather than following the original path a
        // second time (which could race a rename or symlink substitution).
        let source = File::open(fd_path(&entry))?;
        let size = (length as u64).min(file.item.size.saturating_sub(offset)) as usize;
        let mut block = vec![0; size];
        source.read_exact_at(&mut block, offset)?;
        ensure!(
            FileIdentity::from(&source.metadata()?) == file.identity,
            "clipboard source file changed during the read"
        );
        Ok(block)
    }
}

fn collect(entry: &File, path: PathBuf, name: String, files: &mut Vec<LocalFile>) -> Result<()> {
    ensure!(files.len() < MAX_FILES, "too many clipboard files");
    ensure!(safe_name(&name), "unsafe clipboard file path");
    let meta = entry.metadata()?;
    let directory = meta.is_dir();
    ensure!(
        directory || single_regular_file(&meta),
        "clipboard files cannot be links or special files"
    );
    files.push(LocalFile {
        path: path.clone(),
        item: FileItem {
            path: name.clone(),
            attributes: if directory { DIRECTORY } else { NORMAL },
            mtime: (i128::from(FILETIME_UNIX_EPOCH)
                + i128::from(meta.mtime()) * i128::from(TICKS_PER_SECOND)
                + i128::from(meta.mtime_nsec()) / 100)
                .try_into()
                .unwrap_or(0),
            size: if directory { 0 } else { meta.len() },
        },
        identity: (&meta).into(),
    });
    if directory {
        for child in fs::read_dir(fd_path(entry))? {
            let child_path = path.join(child?.file_name());
            let child_name = offered_name(&child_path)?;
            let descriptor = format!("{name}\\{child_name}");
            let child = open_entry(entry, OsStr::new(child_name))?;
            collect(&child, child_path, descriptor, files)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        time::{Duration, UNIX_EPOCH},
    };

    struct Scratch {
        path: PathBuf,
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn scratch() -> Scratch {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("farwing-clipboard-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Scratch { path }
    }

    #[test]
    fn native_mime_accepts_only_local_unambiguous_filenames() {
        let expected = [PathBuf::from("/tmp/a b#é.txt")];
        assert_eq!(
            file_paths(
                "text/uri-list",
                b"# comment\r\nfile://localhost/tmp/a%20b%23%C3%A9.txt\r\n"
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            file_paths(
                "x-special/gnome-copied-files",
                b"copy\nfile:///tmp/a%20b%23%C3%A9.txt"
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            file_paths(
                "application/x-kde4-urilist",
                b"file:///tmp/a%20b%23%C3%A9.txt\r\n"
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            uri_list(&expected).unwrap(),
            b"file:///tmp/a%20b%23%C3%A9.txt\r\n"
        );
        for bad in [
            "smb://server/share/a",
            "file://server/tmp/a",
            "file:////server/a",
            "file:relative",
            "file:///tmp/../a",
            "file:///tmp/%2E%2e/a",
            "file:///tmp/a%2Fb",
            "file:///tmp/a%5Cb",
            "file:///tmp/AUX.txt",
            "file:///tmp/a%00b",
            "file:///tmp/a%Z0",
            "file:///tmp/a?ignored",
        ] {
            assert!(
                file_paths("text/uri-list", bad.as_bytes()).is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn directory_offer_serves_the_original_indices_and_filetime() {
        let scratch = scratch();
        let src = scratch.path.join("project");
        fs::create_dir_all(src.join("nested/empty")).unwrap();
        let source = src.join("nested/data.bin");
        let mut bytes = vec![0x4c; FILE_BLOCK];
        bytes.extend_from_slice(b"last block");
        fs::write(&source, &bytes).unwrap();
        let modified = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700);
        File::open(&source).unwrap().set_modified(modified).unwrap();
        File::open(src.join("nested"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let local = LocalFiles::prepare(vec![src]).unwrap();
        let items = local.items();
        let file_index = items
            .iter()
            .position(|item| item.attributes == 0x80)
            .unwrap() as u32;
        assert_eq!(items[file_index as usize].path, "project\\nested\\data.bin");
        assert_eq!(items[file_index as usize].mtime, 133_444_736_001_234_567);
        assert_eq!(
            local.read(file_index, (FILE_BLOCK - 1) as u64, 3).unwrap(),
            b"Lla"
        );
        assert_eq!(local.read(file_index, bytes.len() as u64, 1).unwrap(), b"");
        assert!(local.read(file_index, 0, FILE_BLOCK + 1).is_err());
        assert!(local.read(0, 0, 1).is_err());
    }

    #[test]
    fn source_links_and_swapped_paths_are_not_read() {
        let scratch = scratch();
        let root = scratch.path.join("offered");
        let other = scratch.path.join("elsewhere");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(root.join("document"), b"mine").unwrap();
        fs::write(other.join("document"), b"oops").unwrap();
        symlink(&other, scratch.path.join("alias")).unwrap();
        assert!(LocalFiles::prepare(vec![scratch.path.join("alias/document")]).is_err());
        symlink(other.join("document"), root.join("link")).unwrap();
        assert!(LocalFiles::prepare(vec![root.clone()]).is_err());
        fs::remove_file(root.join("link")).unwrap();
        fs::hard_link(other.join("document"), root.join("alias")).unwrap();
        assert!(LocalFiles::prepare(vec![root.clone()]).is_err());
        fs::remove_file(root.join("alias")).unwrap();

        let files = LocalFiles::prepare(vec![root.clone()]).unwrap();
        let moved = scratch.path.join("hidden");
        fs::rename(&root, &moved).unwrap();
        symlink(&other, &root).unwrap();
        assert!(files.read(1, 0, 4).is_err());
        fs::remove_file(&root).unwrap();
        fs::rename(&other, &root).unwrap();
        assert!(files.read(1, 0, 4).is_err());
    }
}
