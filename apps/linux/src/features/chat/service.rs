//! Linux presentation, protected caching and download destinations for shared text chat.
use crate::account::client::AuthenticatedClient;
use farwing_client_core::features::chat::{cache::Cache, service::Frontend};
pub(crate) use farwing_client_core::features::chat::service::{
    GroupList, ImageKey, Search, SearchScope, invite_code, invite_link,
};
use std::path::PathBuf;

pub(crate) struct LinuxChatFrontend {
    pub(crate) ctx: egui::Context,
    pub(crate) wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}

pub(crate) type ChatService =
    farwing_client_core::features::chat::service::ChatService<LinuxChatFrontend>;

impl Frontend for LinuxChatFrontend {
    type Client = AuthenticatedClient;
    type Image = egui::TextureHandle;

    fn repaint(&self) {
        (self.wake)()
    }

    fn cache(&self, server: &str, user: &str) -> Option<Cache> {
        super::cache::open(server, user)
            .inspect_err(|_| tracing::warn!("protected chat cache unavailable"))
            .ok()
    }

    fn destination(&self, name: &str) -> PathBuf {
        unique(&downloads_dir(), name)
    }

    async fn image(&self, key: &ImageKey, bytes: Vec<u8>) -> Option<Self::Image> {
        let decoded = tokio::task::spawn_blocking(move || {
            image::load_from_memory(&bytes).ok().map(|i| i.to_rgba8())
        })
        .await
        .ok()??;
        let size = [decoded.width() as usize, decoded.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, decoded.as_raw());
        Some(
            self.ctx
                .load_texture(format!("chat-{key:?}"), image, egui::TextureOptions::LINEAR),
        )
    }
}

fn downloads_dir() -> PathBuf {
    if let Some(dir) = dirs::download_dir().filter(|dir| dir.is_dir()) {
        return dir;
    }
    let Some(home) = dirs::home_dir() else {
        return std::env::temp_dir();
    };
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

fn unique(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_owned(), format!(".{e}")),
        None => (name.to_owned(), String::new()),
    };
    (2..1000)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}
