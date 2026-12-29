//! Linux desktop clipboard on the shared controller exchange.
mod linux;

use crate::i18n::t;
use anyhow::{Result, anyhow, bail, ensure};
use farwing_client_core::features::clipboard::{
    Backend, Clipboard as Exchange, MAX_FILES, Session,
    exchange::{FILE_BLOCK, MAX_DATA},
    wire,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use wire::{Body, FileItem, Format};

pub(crate) fn shutdown() {
    linux::shutdown();
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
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
    pub fn new() -> Self {
        Self(Exchange::new(
            linux::DesktopBackend::default(),
            crate::transport::transfer::kind::CLIPBOARD,
            None,
        ))
    }
}
