//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel, file data as `TRANSFER`/`FLOW` on
//! the bulk channel.
#[cfg(all(windows, feature = "host"))]
pub(crate) mod host;
pub(crate) use farwing_client_core::features::file_transfer::{model, wire};
mod storage;
#[cfg(feature = "controller")]
pub(crate) use storage::Store;
#[cfg(feature = "controller")]
pub(crate) mod service;
#[cfg(feature = "controller")]
mod tasks;
#[cfg(feature = "desktop")]
pub(crate) mod ui;

#[cfg(feature = "controller")]
mod controller;
#[cfg(feature = "controller")]
pub(crate) use controller::{Inbound, Registration, Transport};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

pub(crate) fn lock<T>(v: &Mutex<T>) -> MutexGuard<'_, T> {
    v.lock().unwrap_or_else(|e| e.into_inner())
}
/// How long a request waits for its response.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(60);
