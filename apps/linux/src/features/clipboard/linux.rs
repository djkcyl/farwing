//! Native Linux clipboard selection ↔ Farwing clipboard v2.
use super::*;
use farwing_client_core::features::clipboard::exchange::safe_name;
use std::{
    path::PathBuf,
    sync::{LazyLock, atomic::AtomicUsize},
};
use tokio::sync::watch;

#[path = "linux_files.rs"]
mod files;
pub(crate) use files::file_paths;
#[path = "linux_formats.rs"]
mod formats;
#[path = "linux_mount.rs"]
mod mount;
#[path = "linux_wayland.rs"]
mod wayland;
#[path = "linux_x11.rs"]
mod x11;

const REMOTE_MIME: &str = "application/x-farwing-clipboard";
const SECRET_MIME: &str = "x-kde-passwordManagerHint";
const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const KDE_FILES: &str = "application/x-kde4-urilist";

const IMAGE_TYPES: [&str; 2] = ["image/png", "image/jpeg"];

fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// Explicit local paste reads the current offer, independent of clipboard sync.
pub(crate) fn paste_image() -> Result<Option<(String, Vec<u8>)>> {
    let data = if wayland_session() {
        wayland::paste_image()?
    } else {
        x11::paste_image()?
    };
    let Some(bytes) = data else { return Ok(None) };
    let name = match image::guess_format(&bytes)? {
        image::ImageFormat::Png => "image.png",
        image::ImageFormat::Jpeg => "image.jpg",
        _ => bail!("unsupported clipboard image"),
    };
    Ok(Some((name.into(), bytes)))
}

/// Only active automatic sessions read application data. The watcher still
/// observes ownership changes while a manual fetch is being installed.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
struct WatchCopies;
impl WatchCopies {
    fn start() -> Self {
        ACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for WatchCopies {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

fn wants(mime: &str) -> bool {
    ACTIVE.load(Ordering::Acquire) != 0
        && (matches!(mime, URI_LIST | GNOME_FILES | KDE_FILES)
            || !formats::outgoing(mime).is_empty())
}

enum DesktopChange {
    Starting,
    Local(Vec<(String, Vec<u8>)>),
    Suppressed,
    Unavailable(String),
}

struct Desktop {
    selection: watch::Receiver<Arc<DesktopChange>>,
    wayland: bool,
}

static DESKTOP: LazyLock<Desktop> = LazyLock::new(|| {
    let wayland = wayland_session();
    let (changes, selection) = watch::channel(Arc::new(DesktopChange::Starting));
    std::thread::spawn(move || {
        let result = if wayland {
            wayland::watch(changes.clone())
        } else {
            x11::watch(changes.clone())
        };
        if let Err(error) = result {
            changes.send_replace(Arc::new(DesktopChange::Unavailable(error.to_string())));
        }
    });
    Desktop { selection, wayland }
});

static PUBLICATION: Mutex<Option<mount::MountedFiles>> = Mutex::new(None);

pub(super) fn shutdown() {
    drop(lock(&PUBLICATION).take());
}

#[derive(Default)]
pub(super) struct DesktopBackend(Arc<Store>);

#[derive(Default)]
struct Store {
    local: Mutex<Option<Arc<Local>>>,
    remote: Mutex<Option<Remote>>,
    next_remote: AtomicU64,
    wake: tokio::sync::Notify,
    watcher: Mutex<Option<tokio::task::AbortHandle>>,
}

struct Local {
    number: u32,
    desktop: Arc<DesktopChange>,
    formats: Vec<(Format, usize)>,
    paths: Option<Vec<PathBuf>>,
    files: Mutex<Option<Arc<files::LocalFiles>>>,
}

struct Remote {
    epoch: u64,
    number: u32,
    generation: u64,
    formats: Vec<Format>,
    desktop: Arc<DesktopChange>,
}

impl Backend for DesktopBackend {
    fn activate(&self, session: &Arc<Session>) -> Result<()> {
        if session.auto() {
            let mut changes = DESKTOP.selection.clone();
            changes.mark_unchanged();
            let active = WatchCopies::start();
            let epoch = session.epoch();
            let session = Arc::downgrade(session);
            let store = self.0.clone();
            let task = tokio::spawn(async move {
                let _active = active;
                loop {
                    let Some(inner) = session.upgrade().filter(|s| s.valid(epoch)) else {
                        return;
                    };
                    let remote = lock(&store.remote).take();
                    if let Some(remote) = remote {
                        let target = store.clone();
                        let owner = inner.clone();
                        let result =
                            tokio::task::spawn_blocking(move || target.install(&owner, remote))
                                .await;
                        if let Ok(Err(error)) = result
                            && inner.valid(epoch)
                        {
                            inner.fail(error.to_string());
                        }
                        continue;
                    }
                    if let DesktopChange::Unavailable(error) = changes.borrow().as_ref() {
                        inner.fail(error.clone());
                    }
                    drop(inner);
                    tokio::select! {
                        _ = store.wake.notified() => {},
                        changed = changes.changed() => {
                            if changed.is_err() { return; }
                            let Some(inner) = session.upgrade() else { return };
                            let selection = changes.borrow_and_update().clone();
                            if let Err(error) = store.publish(&inner, epoch, selection) {
                                inner.fail(error.to_string());
                            }
                        }
                    }
                }
            });
            *lock(&self.0.watcher) = Some(task.abort_handle());
        }
        Ok(())
    }

    fn remove(&self, _: u64) {
        if let Some(task) = lock(&self.0.watcher).take() {
            task.abort();
        }
        *lock(&self.0.local) = None;
        *lock(&self.0.remote) = None;
    }

    fn request(&self, session: &Arc<Session>, epoch: u64, id: u32, body: Body) -> Result<()> {
        self.0.serve(session.clone(), epoch, id, body);
        Ok(())
    }

    fn offer(
        &self,
        session: &Arc<Session>,
        epoch: u64,
        number: u32,
        formats: Vec<Format>,
        pulled: bool,
    ) -> Result<()> {
        self.0
            .receive_offer(session, epoch, number, formats, pulled)
    }
}

impl Store {
    fn publish(&self, inner: &Session, epoch: u64, desktop: Arc<DesktopChange>) -> Result<()> {
        let mut local = lock(&self.local);
        if !inner.valid(epoch) || !inner.auto() {
            return Ok(());
        }
        *local = None;
        let formats = match desktop.as_ref() {
            DesktopChange::Local(formats) => formats,
            DesktopChange::Unavailable(error) => bail!("{error}"),
            DesktopChange::Starting | DesktopChange::Suppressed => return Ok(()),
        };
        let file_selection = [URI_LIST, GNOME_FILES, KDE_FILES]
            .iter()
            .find_map(|kind| formats.iter().find(|(mime, _)| mime == kind));
        let mut advertised = Vec::<(Format, usize)>::new();
        let paths = if let Some((mime, data)) = file_selection {
            if !inner.file_allowed() {
                return Ok(());
            }
            let paths = files::file_paths(mime, data)?;
            if paths.is_empty() {
                return Ok(());
            }
            Some(paths)
        } else {
            for (index, (mime, _)) in formats.iter().enumerate() {
                for &(id, name) in formats::outgoing(mime) {
                    let format = Format {
                        id,
                        name: name.into(),
                    };
                    if !advertised.iter().any(|(seen, _)| *seen == format) {
                        advertised.push((format, index));
                    }
                }
            }
            if advertised.is_empty() && !formats.is_empty() {
                return Ok(());
            }
            None
        };
        let mut wire_formats: Vec<_> = advertised
            .iter()
            .map(|(format, _)| format.clone())
            .collect();
        if paths.is_some() {
            wire_formats.extend(["FileGroupDescriptorW", "FileContents"].map(|name| Format {
                id: 0,
                name: name.into(),
            }));
        }
        let number = inner.offer(epoch, wire_formats)?;
        *local = Some(Arc::new(Local {
            number,
            desktop,
            formats: advertised,
            paths,
            files: Mutex::new(None),
        }));
        inner.clear_error();
        Ok(())
    }

    fn receive_offer(
        &self,
        inner: &Arc<Session>,
        epoch: u64,
        number: u32,
        formats: Vec<Format>,
        pulled: bool,
    ) -> Result<()> {
        let desktop = &*DESKTOP;
        let remote = Remote {
            epoch,
            number,
            formats,
            generation: self
                .next_remote
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1),
            desktop: desktop.selection.borrow().clone(),
        };
        if pulled {
            ensure!(
                self.install(inner, remote)?,
                "{}",
                t().features.clipboard_cancelled
            );
        } else {
            *lock(&self.remote) = Some(remote);
            self.wake.notify_one();
        }
        Ok(())
    }

    fn install(&self, inner: &Arc<Session>, remote: Remote) -> Result<bool> {
        let desktop = &*DESKTOP;
        let current = || {
            inner.valid(remote.epoch)
                && self.next_remote.load(Ordering::Acquire) == remote.generation
                && {
                    let active = desktop.selection.borrow();
                    // The first event reports pre-existing state, not a new copy.
                    matches!(remote.desktop.as_ref(), DesktopChange::Starting)
                        || Arc::ptr_eq(&remote.desktop, &active)
                }
        };
        if !current() {
            return Ok(false);
        }
        if let DesktopChange::Unavailable(error) = desktop.selection.borrow().as_ref() {
            bail!("{error}");
        }
        let mut contents = Vec::new();
        let mut mounted_files = None;
        if inner.file_allowed()
            && remote
                .formats
                .iter()
                .any(|format| format.name == "FileGroupDescriptorW")
        {
            let root = crate::storage::path("clipboard-files")?;
            std::fs::create_dir_all(&root)?;
            let items = inner.descriptors(remote.epoch, remote.number)?;
            let connection = Arc::downgrade(inner);
            let release = connection.clone();
            let epoch = remote.epoch;
            let offer = remote.number;
            let mounted = mount::MountedFiles::mount(
                items,
                move |index, offset, length| {
                    let connection = connection
                        .upgrade()
                        .filter(|i| i.valid(epoch))
                        .ok_or_else(|| anyhow!("{}", t().features.clipboard_cancelled))?;
                    connection.read_file(epoch, offer, index, offset, length)
                },
                move || {
                    if let Some(connection) = release.upgrade() {
                        connection.release(offer);
                    }
                },
                &root,
            )?;
            // Linux clipboard readers such as arboard split these URI lists
            // on LF and treat a CR in the path as part of the filename.
            let uris = String::from_utf8(files::uri_list(mounted.paths())?)?.replace("\r\n", "\n");
            mounted_files = Some(mounted);
            let gnome = uris.trim_end_matches('\n');
            contents.push((GNOME_FILES.into(), format!("copy\n{gnome}").into_bytes()));
            contents.push((URI_LIST.into(), uris.into_bytes()));
        } else {
            let mut formats = remote.formats.iter().collect::<Vec<_>>();
            // Prefer the registered PNG with alpha preserved; otherwise use
            // the best bitmap representation supplied by the Windows source.
            formats.sort_by_key(|f| match (f.name.as_str(), f.id) {
                (name, _) if name.eq_ignore_ascii_case("PNG") => 0,
                ("", 17) => 1,
                ("", 8) => 2,
                _ => 3,
            });
            let mut size = 0usize;
            for format in formats {
                let Some(mime) = formats::incoming(format) else {
                    continue;
                };
                if contents.iter().any(|(name, _)| name == mime) {
                    continue;
                }
                if !current() {
                    return Ok(false);
                }
                let data = inner.data(remote.epoch, remote.number, format)?;
                let bytes = formats::decode(format, &data)?;
                size += bytes.len();
                ensure!(
                    size <= MAX_DATA,
                    "{}",
                    t().features.clipboard_send_over_budget
                );
                contents.push((mime.to_owned(), bytes));
            }
        }
        if contents.is_empty() && !remote.formats.is_empty() {
            return Ok(false);
        }
        let mut publication = lock(&PUBLICATION);
        if !current() {
            return Ok(false);
        }
        contents.push((REMOTE_MIME.into(), Vec::new()));
        if desktop.wayland {
            wayland::publish(contents)?;
        } else {
            x11::publish(contents)?;
        }
        *publication = mounted_files;
        inner.clear_error();
        Ok(true)
    }

    pub(super) fn serve(&self, inner: Arc<Session>, epoch: u64, id: u32, body: Body) {
        let local = lock(&self.local).clone();
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                let request = match &body {
                    Body::Fetch(fetch) => fetch.offer,
                    Body::ListFiles(list) => list.offer,
                    Body::ReadFile(read) => read.offer,
                    _ => bail!("{}", t().features.clipboard_invalid_request),
                };
                let local = local
                    .filter(|local| {
                        local.number == request
                            && inner.valid(epoch)
                            && inner.auto()
                            && Arc::ptr_eq(&local.desktop, &DESKTOP.selection.borrow())
                    })
                    .ok_or_else(|| anyhow!("{}", t().features.clipboard_offer_expired))?;
                match body {
                    Body::Fetch(fetch) => {
                        let (format, index) = local
                            .formats
                            .iter()
                            .find(|(format, _)| Some(format) == fetch.format.as_ref())
                            .ok_or_else(|| {
                                anyhow!("{}", t().features.clipboard_format_not_offered)
                            })?;
                        let DesktopChange::Local(formats) = local.desktop.as_ref() else {
                            unreachable!()
                        };
                        let (mime, data) = &formats[*index];
                        let bytes = formats::encode(mime, format, data)?;
                        inner.respond_data(epoch, id, fetch.stream, bytes)
                    }
                    Body::ListFiles(_) => {
                        let paths = local.paths.as_ref().ok_or_else(|| {
                            anyhow!("{}", t().features.clipboard_file_offer_expired)
                        })?;
                        let mut files = lock(&local.files);
                        if files.is_none() {
                            *files = Some(Arc::new(files::LocalFiles::prepare(paths.clone())?));
                        }
                        let items = files.as_ref().unwrap().items();
                        inner.respond(epoch, id, Body::Files(wire::Files { items }))
                    }
                    Body::ReadFile(read) => {
                        let files = lock(&local.files).clone().ok_or_else(|| {
                            anyhow!("{}", t().features.clipboard_file_offer_expired)
                        })?;
                        let data = files.read(read.index, read.offset, read.length as usize)?;
                        inner.respond_data(epoch, id, read.stream, data)
                    }
                    _ => unreachable!(),
                }
            })();
            if let Err(error) = result {
                tracing::debug!(%error, "clipboard request refused");
                inner.refuse(
                    id,
                    farwing_protocol::peer::error_code::NOT_FOUND,
                    wire::reason::FILES_UNAVAILABLE,
                );
            }
        });
    }
}
