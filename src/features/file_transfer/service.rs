//! Profile entry point for the shared controller file service.
use super::local::NativeFiles;
use crate::account::client::AuthenticatedClient;
use farwing_client_core::features::file_transfer::service;
pub(crate) use service::{Command, Direction, Handle, Record, Snapshot, TaskState, shutdown_all};
#[cfg(feature = "desktop")]
pub(crate) use service::{Listing, is_transferring};
use std::sync::Arc;

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    service::start::<_, NativeFiles>(client, device, options)
}
