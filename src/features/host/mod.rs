//! Local controlled-device services; access policy and media sessions have separate owners.
mod access;
pub(crate) use farwing_client_core::features::host::shared_view;
pub(crate) mod bandwidth;
pub(crate) mod cameras;
pub(crate) mod listen;
pub(crate) mod annotation;
pub(crate) mod assist;
pub(crate) mod audio;
pub(crate) mod clipboard;
pub(crate) mod desktop;
pub(crate) mod displays;
pub(crate) mod files;
pub(crate) mod forwarding;
pub(crate) mod input;
pub(crate) mod microphone;
pub(crate) mod participants;
pub(crate) mod peer;
pub(crate) mod power;
mod settings;
pub(crate) use settings::HostSettings;
#[cfg(feature = "desktop")]
pub(crate) use settings::Store as SettingsStore;
pub(crate) mod wol;

use crate::media::publish::{EncodingSettings, VideoConfig, format, parameters, recovery};
use std::sync::{Mutex, MutexGuard};

pub(crate) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) use access::{
    ParticipantLimit,
    AccessRequest, ActiveEncoding, Handle, Lease, RemoteAction, SessionLease, Status,
};

use crate::platform::{capture, encoder};
