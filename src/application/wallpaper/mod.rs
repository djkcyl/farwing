//! Bounded wallpaper memory/disk cache; downloads never use account credentials.
//! A device's wallpaper comes in two WebP sizes (`farwing_protocol::wallpaper`):
//! lists and cards take the small one, large views the full one. Its URL names
//! its version, so what is cached for a URL never goes stale.
mod disk;
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    path::Path,
    sync::mpsc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Source {
    pub device_id: String,
    pub url: String,
}
impl Source {
    pub fn new(device_id: &str, url: &str) -> Self {
        Self {
            device_id: device_id.into(),
            url: url.into(),
        }
    }
}
impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WallpaperSource").finish_non_exhaustive()
    }
}

/// Which of a wallpaper's two images.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Size {
    /// 360p: device lists and cards.
    Small,
    /// 1080p: device details, the connection's backdrop.
    Full,
}
impl Size {
    fn url(self, url: &str) -> String {
        match self {
            Self::Small => farwing_protocol::wallpaper::small_url(url),
            Self::Full => url.to_owned(),
        }
    }
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Small => farwing_protocol::wallpaper::SMALL,
            Self::Full => farwing_protocol::wallpaper::FULL,
        }
    }
}

struct Entry {
    url: String,
    ticket: u64,
    touched: u64,
    texture: Option<egui::TextureHandle>,
    failed: bool,
}

struct Loaded {
    id: (String, Size),
    ticket: u64,
    pixels: Option<egui::ColorImage>,
    complete: bool,
}

pub(crate) struct Wallpapers {
    entries: HashMap<(String, Size), Entry>,
    tasks: HashMap<u64, CancellationToken>,
    sender: mpsc::Sender<Loaded>,
    receiver: mpsc::Receiver<Loaded>,
    refresh: HashSet<(String, Size)>,
    next: u64,
    clock: u64,
}

impl Default for Wallpapers {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            entries: HashMap::new(),
            tasks: HashMap::new(),
            sender,
            receiver,
            refresh: HashSet::new(),
            next: 0,
            clock: 0,
        }
    }
}

impl Wallpapers {
    pub fn clear(&mut self) {
        for cancel in self.tasks.values() {
            cancel.cancel();
        }
        self.entries.clear();
        self.refresh.clear();
    }

    pub fn invalidate(&mut self, id: &str) {
        for size in [Size::Small, Size::Full] {
            self.drop_entry(&(id.to_owned(), size));
        }
    }

    fn drop_entry(&mut self, key: &(String, Size)) {
        if let Some(entry) = self.entries.remove(key)
            && let Some(cancel) = self.tasks.get(&entry.ticket)
        {
            cancel.cancel();
        }
    }

    /// Both images of device `id` are downloaded again.
    pub fn refresh(&mut self, id: &str) {
        self.invalidate(id);
        for size in [Size::Small, Size::Full] {
            self.refresh.insert((id.into(), size));
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(Loaded {
            id,
            ticket,
            pixels,
            complete,
        }) = self.receiver.try_recv()
        {
            if complete {
                self.tasks.remove(&ticket);
            }
            if let Some(entry) = self.entries.get_mut(&id)
                && entry.ticket == ticket
            {
                if let Some(pixels) = pixels {
                    entry.texture = Some(ctx.load_texture(
                        format!("device-wallpaper-{ticket}"),
                        pixels,
                        egui::TextureOptions::LINEAR,
                    ));
                }
                entry.failed = complete && entry.texture.is_none();
            }
        }
    }

    pub fn failed(&self, id: &str, size: Size) -> bool {
        self.entries
            .get(&(id.to_owned(), size))
            .is_some_and(|e| e.failed)
    }

    /// `url`: the device's `wallpaper_url`; `size` picks the image.
    pub fn texture(
        &mut self,
        ctx: &egui::Context,
        id: &str,
        url: &str,
        size: Size,
    ) -> Option<egui::TextureHandle> {
        self.clock = self.clock.wrapping_add(1);
        let key = (id.to_owned(), size);
        let url = size.url(url);
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.url == url
        {
            entry.touched = self.clock;
            return entry.texture.clone();
        }
        self.drop_entry(&key);
        if url.is_empty() || self.tasks.len() >= 3 {
            return None;
        }
        if self.entries.len() >= 24
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.touched)
                .map(|(id, _)| id.clone())
        {
            self.drop_entry(&oldest);
        }
        self.next = self.next.wrapping_add(1);
        let ticket = self.next;
        let cancel = CancellationToken::new();
        self.entries.insert(
            key.clone(),
            Entry {
                url: url.clone(),
                ticket,
                touched: self.clock,
                texture: None,
                failed: false,
            },
        );
        self.tasks.insert(ticket, cancel.clone());
        let sender = self.sender.clone();
        let address = url.clone();
        let disk_path = disk::path(id, &url);
        let force_refresh = self.refresh.remove(&key);
        let id = key.clone();
        let repaint = ctx.clone();
        let result = std::thread::Builder::new()
            .name("wallpaper".into())
            .spawn(move || {
                let pixels = load(
                    &address,
                    size.bounds(),
                    disk_path.as_deref(),
                    force_refresh,
                    &cancel,
                    |pixels| {
                        let _ = sender.send(Loaded {
                            id: id.clone(),
                            ticket,
                            pixels: Some(pixels),
                            complete: false,
                        });
                        repaint.request_repaint();
                    },
                )
                .ok();
                let _ = sender.send(Loaded {
                    id,
                    ticket,
                    pixels,
                    complete: true,
                });
                repaint.request_repaint();
            });
        if result.is_err() {
            self.tasks.remove(&ticket);
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.failed = true;
            }
        }
        None
    }
}

impl Drop for Wallpapers {
    fn drop(&mut self) {
        self.clear();
    }
}

fn decode(bytes: &[u8], (width, height): (u32, u32)) -> Result<image::RgbaImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes));
    reader.set_format(image::ImageFormat::WebP);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?;
    Ok(if image.width() > width || image.height() > height {
        image.thumbnail(width, height)
    } else {
        image
    }
    .into_rgba8())
}

fn color_image(pixels: &image::RgbaImage) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    )
}

fn load(
    address: &str,
    bounds: (u32, u32),
    path: Option<&Path>,
    force_refresh: bool,
    cancel: &CancellationToken,
    preview: impl FnOnce(egui::ColorImage),
) -> Result<egui::ColorImage> {
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    if let Some(pixels) = path
        .and_then(|path| disk::read(path).ok())
        .and_then(|bytes| decode(&bytes, bounds).ok())
    {
        if !force_refresh {
            return Ok(color_image(&pixels));
        }
        // Keep the old image visible if the background refresh fails.
        preview(color_image(&pixels));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let bytes = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            result = download(address) => result,
        }
    })?;
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let pixels = decode(&bytes, bounds)?;
    // The WebP as the server sent it: small, and decoded again in a moment.
    if let Some(path) = path {
        let _ = disk::write(path, &bytes, cancel);
    }
    Ok(color_image(&pixels))
}

/// Download a device wallpaper from the Farwing Server. Wallpapers are only
/// served to the owning account, so the saved login of this profile is used.
async fn download(address: &str) -> Result<Vec<u8>> {
    use crate::account::auth::{KeyringIdentityStore, KeyringSessionStore, SessionStore};
    let server = crate::account::server::ServerConfig::require()?;
    let (identity, session) = tokio::task::spawn_blocking(|| -> Result<_> {
        let identity = KeyringIdentityStore::new()?
            .load_existing()?
            .context(crate::i18n::t().session.api_not_registered)?;
        let session = KeyringSessionStore::new()?.load()?.context(crate::i18n::t().common.signed_out)?;
        Ok((identity, session))
    })
    .await??;
    anyhow::ensure!(session.server() == server.key(), "{}", crate::i18n::t().session.session_other_server);
    let mut api = crate::account::api::ServerApi::new(&server)?;
    api.set_identity(identity.client_identity()?);
    api.set_access_token(Some(session.token()))?;
    let bytes = tokio::time::timeout(Duration::from_secs(12), api.download_wallpaper(address))
        .await
        .context("wallpaper download timed out")??;
    Ok(bytes.to_vec())
}
