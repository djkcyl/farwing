//! Read-only local paths for one remote clipboard file offer.
use super::{FILE_BLOCK, FileItem, MAX_FILES, Result, ensure, safe_name};
use anyhow::Context as _;
use fuser::{
    BackgroundSession, FUSE_ROOT_ID, FileAttr, FileType, Filesystem, MountOption, ReplyAttr,
    ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, Request, consts::FOPEN_DIRECT_IO,
};
use libc::{EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, EROFS};
use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr},
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DIRECTORY: u32 = 0x10; // FILE_ATTRIBUTE_DIRECTORY
const ATTR_TTL: Duration = Duration::from_secs(1);

pub(super) struct MountedFiles {
    paths: Vec<PathBuf>,
    active: Arc<AtomicBool>,
    // Drop in this order: unmount, remove the mountpoint, release the offer.
    _session: BackgroundSession,
    _mountpoint: Mountpoint,
    _released: Release,
}

impl MountedFiles {
    pub(super) fn mount(
        items: Vec<FileItem>,
        read: impl Fn(u32, u64, usize) -> Result<Vec<u8>> + Send + 'static,
        released: impl FnOnce() + Send + 'static,
        root: &Path,
    ) -> Result<Self> {
        let released = Release(Some(Box::new(released)));
        let tree = Tree::new(items)?;
        let path = root
            .canonicalize()
            .context("resolve clipboard mount root")?
            .join(format!("offer-{}", uuid::Uuid::new_v4().simple()));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .context("create clipboard mountpoint")?;
        let mountpoint = Mountpoint(path);
        let paths = tree
            .root()
            .children
            .keys()
            .map(|name| mountpoint.0.join(name))
            .collect();
        let active = Arc::new(AtomicBool::new(true));
        // SAFETY: these libc functions take no arguments and return the process's IDs.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let session = fuser::spawn_mount2(
            OfferFs {
                tree,
                read,
                active: active.clone(),
                uid,
                gid,
            },
            &mountpoint.0,
            &[
                MountOption::FSName("farwing-clipboard".into()),
                MountOption::RO,
                MountOption::NoDev,
                MountOption::NoSuid,
                MountOption::NoExec,
                MountOption::DefaultPermissions,
            ],
        )
        .context("mount remote clipboard files (requires /dev/fuse and fusermount3)")?;
        Ok(Self {
            paths,
            active,
            _session: session,
            _mountpoint: mountpoint,
            _released: released,
        })
    }

    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

impl Drop for MountedFiles {
    fn drop(&mut self) {
        // BackgroundSession drops its mount but does not join its thread. A client
        // can keep a detached mount alive by holding an FD; stop serving its bytes.
        self.active.store(false, Ordering::Release);
    }
}

struct Mountpoint(PathBuf);

impl Drop for Mountpoint {
    fn drop(&mut self) {
        let mut removed = fs::remove_dir(&self.0);
        // fuser's unprivileged helper already detaches busy mounts. Its privileged
        // path uses regular umount, which can leave a mount busy while FDs are open.
        if removed
            .as_ref()
            .err()
            .and_then(std::io::Error::raw_os_error)
            == Some(libc::EBUSY)
            && CString::new(self.0.as_os_str().as_encoded_bytes()).is_ok_and(|path| {
                // SAFETY: path is a live, NUL-terminated mountpoint we just created.
                unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) == 0 }
            })
        {
            removed = fs::remove_dir(&self.0);
        }
        if let Err(error) = removed {
            tracing::warn!(path = %self.0.display(), %error, "cannot remove clipboard mountpoint");
        }
    }
}

struct Release(Option<Box<dyn FnOnce() + Send>>);

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(released) = self.0.take() {
            released();
        }
    }
}

struct Tree(Vec<Node>);

struct Node {
    parent: u64,
    kind: Kind,
}

#[derive(Default)]
struct Directory {
    children: BTreeMap<String, u64>,
    subdirs: u32,
    // None denotes a directory inferred from a descendant, without its own descriptor.
    modified: Option<SystemTime>,
}

enum Kind {
    Dir(Directory),
    File {
        index: u32,
        size: u64,
        modified: SystemTime,
    },
}

impl Kind {
    fn file_type(&self) -> FileType {
        match self {
            Self::Dir(_) => FileType::Directory,
            Self::File { .. } => FileType::RegularFile,
        }
    }
}

impl Tree {
    fn new(items: Vec<FileItem>) -> Result<Self> {
        ensure!(
            !items.is_empty() && items.len() <= MAX_FILES,
            "invalid clipboard file count"
        );
        let mut nodes = vec![Node {
            parent: FUSE_ROOT_ID,
            kind: Kind::Dir(Directory::default()),
        }];
        for (index, item) in items.into_iter().enumerate() {
            ensure!(
                safe_name(&item.path),
                "unsafe clipboard file path: {:?}",
                item.path
            );
            let folder = item.attributes & DIRECTORY != 0;
            ensure!(
                folder || i64::try_from(item.size).is_ok(),
                "invalid clipboard file size"
            );
            let modified = filetime(item.mtime);
            let mut parent = 0;
            let mut parts = item.path.split(['\\', '/']).peekable();
            while let Some(name) = parts.next() {
                let last = parts.peek().is_none();
                let next = nodes.len();
                let Kind::Dir(dir) = &mut nodes[parent].kind else {
                    anyhow::bail!("file used as clipboard directory: {:?}", item.path);
                };
                if let Some(&ino) = dir.children.get(name) {
                    let child = (ino - FUSE_ROOT_ID) as usize;
                    if last {
                        // A directory may be listed after one of its descendants.
                        let Kind::Dir(dir) = &mut nodes[child].kind else {
                            anyhow::bail!(
                                "duplicate or conflicting clipboard path: {:?}",
                                item.path
                            );
                        };
                        ensure!(
                            folder && dir.modified.is_none(),
                            "duplicate or conflicting clipboard path: {:?}",
                            item.path
                        );
                        dir.modified = Some(modified);
                    }
                    parent = child;
                    continue;
                }

                // Count implied directories too, so a compact manifest cannot
                // expand into an unbounded number of filesystem nodes.
                ensure!(next <= MAX_FILES, "invalid clipboard file count");
                let kind = if last && !folder {
                    Kind::File {
                        index: index as u32,
                        size: item.size,
                        modified,
                    }
                } else {
                    Kind::Dir(Directory {
                        modified: last.then_some(modified),
                        ..Directory::default()
                    })
                };
                dir.children.insert(name.into(), FUSE_ROOT_ID + next as u64);
                if matches!(kind, Kind::Dir(_)) {
                    dir.subdirs += 1;
                }
                nodes.push(Node {
                    parent: FUSE_ROOT_ID + parent as u64,
                    kind,
                });
                parent = next;
            }
        }
        Ok(Self(nodes))
    }

    fn node(&self, ino: u64) -> Option<&Node> {
        self.0
            .get(usize::try_from(ino.checked_sub(FUSE_ROOT_ID)?).ok()?)
    }

    fn root(&self) -> &Directory {
        let Kind::Dir(dir) = &self.0[0].kind else {
            unreachable!()
        };
        dir
    }
}

fn filetime(ticks: u64) -> SystemTime {
    const EPOCH: u64 = 116_444_736_000_000_000; // 1601 to 1970, in 100 ns ticks
    const SECOND: u64 = 10_000_000;
    if ticks >= EPOCH {
        let ticks = ticks - EPOCH;
        UNIX_EPOCH
            .checked_add(Duration::new(
                ticks / SECOND,
                ((ticks % SECOND) * 100) as u32,
            ))
            .unwrap_or(UNIX_EPOCH)
    } else if ticks == 0 {
        UNIX_EPOCH // Sender did not provide a timestamp.
    } else {
        // fuser 0.15.1 does not normalize subsecond timestamps before 1970.
        UNIX_EPOCH
            .checked_sub(Duration::from_secs((EPOCH - ticks).div_ceil(SECOND)))
            .unwrap_or(UNIX_EPOCH)
    }
}

struct OfferFs<F> {
    tree: Tree,
    read: F,
    active: Arc<AtomicBool>,
    uid: u32,
    gid: u32,
}

impl<F: Fn(u32, u64, usize) -> Result<Vec<u8>>> OfferFs<F> {
    fn attr(&self, ino: u64, node: &Node) -> FileAttr {
        let (size, modified, perm, nlink) = match &node.kind {
            // The mount itself is read-only. Keep writable owner mode in the
            // metadata so a file manager that preserves mode can paste editable copies.
            Kind::Dir(dir) => (
                0,
                dir.modified.unwrap_or(UNIX_EPOCH),
                0o700,
                2 + dir.subdirs,
            ),
            Kind::File { size, modified, .. } => (*size, *modified, 0o600, 1),
        };
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind: node.kind.file_type(),
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn read_block(&self, ino: u64, offset: i64, size: u32) -> std::result::Result<Vec<u8>, i32> {
        let offset = u64::try_from(offset).map_err(|_| EINVAL)?;
        let Kind::File {
            index,
            size: file_size,
            ..
        } = self.tree.node(ino).ok_or(ENOENT)?.kind
        else {
            return Err(EISDIR);
        };
        if !self.active.load(Ordering::Acquire) {
            return Err(EIO);
        }
        let length = file_size
            .saturating_sub(offset)
            .min(u64::from(size))
            .min(FILE_BLOCK as u64) as usize;
        if length == 0 {
            return Ok(Vec::new());
        }
        let bytes = (self.read)(index, offset, length).map_err(|_| EIO)?;
        // Early EOF indicates a changed or unavailable source, not a successful copy.
        if bytes.len() != length || !self.active.load(Ordering::Acquire) {
            return Err(EIO);
        }
        Ok(bytes)
    }
}

impl<F: Fn(u32, u64, usize) -> Result<Vec<u8>>> Filesystem for OfferFs<F> {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(parent) = self.tree.node(parent) else {
            return reply.error(ENOENT);
        };
        let Kind::Dir(dir) = &parent.kind else {
            return reply.error(ENOTDIR);
        };
        let Some(&ino) = name.to_str().and_then(|name| dir.children.get(name)) else {
            return reply.error(ENOENT);
        };
        reply.entry(&ATTR_TTL, &self.attr(ino, self.tree.node(ino).unwrap()), 0);
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        match self.tree.node(ino) {
            Some(node) => reply.attr(&ATTR_TTL, &self.attr(ino, node)),
            None => reply.error(ENOENT),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(EINVAL);
        };
        let Some(node) = self.tree.node(ino) else {
            return reply.error(ENOENT);
        };
        let Kind::Dir(dir) = &node.kind else {
            return reply.error(ENOTDIR);
        };
        let entries = [(".", ino), ("..", node.parent)]
            .into_iter()
            .chain(dir.children.iter().map(|(name, &ino)| (name.as_str(), ino)));
        for (i, (name, ino)) in entries.enumerate().skip(offset) {
            let kind = self.tree.node(ino).unwrap().kind.file_type();
            if reply.add(ino, (i + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        match self.tree.node(ino).map(|node| &node.kind) {
            None => reply.error(ENOENT),
            Some(Kind::Dir(_)) => reply.error(EISDIR),
            Some(Kind::File { .. }) if flags & libc::O_ACCMODE != libc::O_RDONLY => {
                reply.error(EROFS)
            }
            Some(Kind::File { .. }) if !self.active.load(Ordering::Acquire) => reply.error(EIO),
            // Serving metadata and opening a file need no bytes. Direct I/O also
            // prevents readahead and cached reads after the offer has been revoked.
            Some(Kind::File { .. }) => reply.opened(0, FOPEN_DIRECT_IO),
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        match self.read_block(ino, offset, size) {
            Ok(bytes) => reply.data(&bytes),
            Err(errno) => reply.error(errno),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn item(path: &str, attributes: u32, size: u64) -> FileItem {
        FileItem {
            path: path.into(),
            attributes,
            mtime: 116_444_736_015_000_000,
            size,
        }
    }

    #[test]
    fn manifest_keeps_wire_indices_and_empty_nodes_without_reading() {
        let tree = Tree::new(vec![
            item("z-dir\\report.txt", 0, 30),
            item("z-dir/empty.txt", 0, 0),
            item("a-empty", DIRECTORY, 0),
            item("z-dir", DIRECTORY, 0),
        ])
        .unwrap();
        let reads = RefCell::new(Vec::new());
        let fs = OfferFs {
            tree,
            read: |index, offset, length| {
                reads.borrow_mut().push((index, offset, length));
                Ok(vec![b'r'; length])
            },
            active: Arc::new(AtomicBool::new(true)),
            uid: 1000,
            gid: 1000,
        };
        let roots = &fs.tree.root().children;
        assert_eq!(
            roots.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a-empty", "z-dir"]
        );
        let Kind::Dir(empty) = &fs.tree.node(roots["a-empty"]).unwrap().kind else {
            panic!("not a directory")
        };
        assert!(empty.children.is_empty());
        let nested = fs.tree.node(roots["z-dir"]).unwrap();
        assert_eq!(nested.parent, 1);
        let Kind::Dir(nested) = &nested.kind else {
            panic!("not a directory")
        };
        let report = nested.children["report.txt"];
        let attr = fs.attr(report, fs.tree.node(report).unwrap());
        assert_eq!(attr.size, 30);
        assert_eq!(attr.mtime, UNIX_EPOCH + Duration::from_millis(1500));
        assert_eq!(
            fs.read_block(nested.children["empty.txt"], 0, 1).unwrap(),
            b""
        );
        assert_eq!(fs.read_block(report, 30, 10).unwrap(), b"");
        assert!(reads.borrow().is_empty());
        assert_eq!(fs.read_block(report, 26, 10).unwrap(), b"rrrr");
        assert_eq!(*reads.borrow(), [(0, 26, 4)]);
        fs.active.store(false, Ordering::Release);
        assert_eq!(fs.read_block(report, 0, 1), Err(EIO));
        assert_eq!(*reads.borrow(), [(0, 26, 4)]);
    }

    #[test]
    fn bad_manifests_cannot_escape_or_shadow_paths() {
        for items in [
            vec![item("z-dir/../escape", 0, 0)],
            vec![item("/absolute", 0, 0)],
            vec![item("z-dir\\CON.txt", 0, 0)],
            vec![item("d/x", 0, 0), item("d\\x", 0, 0)],
            vec![item("d", DIRECTORY, 0), item("d", DIRECTORY, 0)],
            vec![item("d", 0, 0), item("d/x", 0, 0)],
            vec![item("d/x", 0, 0), item("d", 0, 0)],
        ] {
            assert!(Tree::new(items).is_err());
        }
    }

    #[test]
    fn rejected_manifest_releases_offer_without_requesting_bytes() {
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let result = MountedFiles::mount(
            vec![item("../invalid", 0, 0)],
            |_, _, _| panic!("the rejected offer must not be read"),
            move || assert!(!release.swap(true, Ordering::Relaxed)),
            Path::new("."),
        );
        assert!(result.is_err());
        assert!(released.load(Ordering::Relaxed));
    }

    #[test]
    fn short_remote_read_is_io_error_and_requests_stay_bounded() {
        let fs = OfferFs {
            tree: Tree::new(vec![item("large", 0, 4 * 1024 * 1024)]).unwrap(),
            read: |index, offset, length| {
                assert_eq!((index, offset, length), (0, 7, 1024 * 1024));
                Ok(Vec::new())
            },
            active: Arc::new(AtomicBool::new(true)),
            uid: 1000,
            gid: 1000,
        };
        let ino = fs.tree.root().children["large"];
        assert_eq!(fs.read_block(ino, 7, 2 * 1024 * 1024), Err(EIO));
    }
}
