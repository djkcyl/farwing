//! Bind the controller service to this application's filesystem backend.
use super::local::NativeFiles;
use crate::account::client::AuthenticatedClient;
use farwing_client_core::features::file_transfer::service;
pub(crate) use service::*;
use std::sync::Arc;

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Handle {
    service::start::<_, NativeFiles>(client, device, options)
}
