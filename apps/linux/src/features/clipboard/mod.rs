//! Windows clipboard and private OLE file offers on the shared exchange.
mod formats;
mod native;
#[cfg(test)]
mod relay_test;
pub(crate) mod system;

use crate::i18n::t;
use crate::transport::transfer;
use anyhow::{Result, anyhow, bail, ensure};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::features::clipboard::memory::MemoryClipboard;
pub(crate) use farwing_client_core::features::clipboard::wire;
use farwing_client_core::features::clipboard::{
    Backend, Clipboard as Exchange, MAX_FILES, Session,
    exchange::{FILE_BLOCK, MAX_DATA},
};
pub(crate) use farwing_client_core::features::drag_drop::FileSummary;
pub(crate) use native::FileOffer;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use wire::{Body, FileItem};

pub(crate) fn shutdown() {
    native::shutdown();
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(feature = "controller")]
static DEV_EXCHANGE: Mutex<Option<Exchange>> = Mutex::new(None);

/// Development commands use an independent exchange even without a viewing lease.
#[cfg(feature = "controller")]
pub(crate) fn install_dev_exchange(clipboard: &MemoryClipboard) {
    *lock(&DEV_EXCHANGE) = Some((**clipboard).clone());
}

#[cfg(feature = "controller")]
pub(crate) fn dev_exchange() -> Option<Exchange> {
    lock(&DEV_EXCHANGE).clone()
}

struct Ole {
    file_offers: Option<mpsc::Sender<FileOffer>>,
}

impl Backend for Ole {
    fn activate(&self, session: &Arc<Session>) -> Result<()> {
        native::start()?;
        native::post(native::Command::Activate(Arc::downgrade(session)))
    }

    fn remove(&self, id: u64) {
        let _ = native::post(native::Command::Remove(id));
    }

    fn files_only(&self) -> bool {
        self.file_offers.is_some()
    }

    fn offer(
        &self,
        session: &Arc<Session>,
        epoch: u64,
        offer: u32,
        formats: Vec<wire::Format>,
        pulled: bool,
    ) -> Result<()> {
        native::post(native::Command::Offer(
            Arc::downgrade(session),
            epoch,
            offer,
            formats,
            pulled,
            self.file_offers.clone(),
        ))
    }

    fn request(&self, session: &Arc<Session>, epoch: u64, id: u32, body: Body) -> Result<()> {
        native::post(native::Command::Request(
            Arc::downgrade(session),
            epoch,
            id,
            body,
        ))
    }

    fn release(&self, id: u64, offer: u32) -> Result<()> {
        native::post(native::Command::Release(id, offer))
    }

    fn pump(&self) {
        native::pump();
    }
}

#[derive(Clone)]
pub(crate) struct Clipboard(Exchange);

impl std::ops::Deref for Clipboard {
    type Target = Exchange;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Clipboard {
    #[cfg(feature = "controller")]
    pub fn new() -> Self {
        Self::guarded(None)
    }

    pub(crate) fn guarded(permitted: Option<Arc<dyn Fn() -> bool + Send + Sync>>) -> Self {
        Self(Exchange::new(
            Ole { file_offers: None },
            transfer::kind::CLIPBOARD,
            permitted,
        ))
    }

    /// A drag exchanges files without ever owning or observing the system clipboard.
    pub(crate) fn isolated_files(
        permitted: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> (Self, mpsc::Receiver<FileOffer>) {
        let (sender, receiver) = mpsc::channel(1);
        let backend = Ole {
            file_offers: Some(sender),
        };
        (
            Self(Exchange::new(
                backend,
                transfer::kind::DRAG,
                Some(permitted),
            )),
            receiver,
        )
    }

    pub(crate) async fn publish_files(
        &self,
        paths: Vec<std::path::PathBuf>,
    ) -> Result<FileSummary> {
        ensure!(
            self.session().files_only(),
            "{}",
            t().features.clipboard_publish_needs_session
        );
        let epoch = self.epoch();
        ensure!(
            self.session().valid(epoch) && self.session().file_allowed(),
            "{}",
            t().features.clipboard_drag_session_unavailable
        );
        let source = Arc::clone(self.session());
        let prepared = tokio::task::spawn_blocking(move || {
            native::prepare_files(paths, || source.valid(epoch))
        })
        .await??;
        let summary = prepared.summary();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        native::post(native::Command::PublishFiles(
            Arc::downgrade(self.session()),
            epoch,
            prepared,
            sender,
        ))?;
        receiver
            .await
            .map_err(|_| anyhow!("{}", t().features.clipboard_publish_ended))?
            .map_err(anyhow::Error::msg)?;
        Ok(summary)
    }
}
