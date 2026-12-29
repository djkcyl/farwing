//! Keep the GUI and CLI downloads alongside this profile's local exports.
use crate::account::{api::DeviceInfo, client::AuthenticatedClient};
use crate::media::ConnectionMediaOptions;
use farwing_client_core::diagnostics::remote::service;
pub(crate) use service::{cancel, shutdown_all, snapshot};
use std::sync::Arc;

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
) {
    service::start(
        client,
        device,
        options,
        crate::diagnostics::bundle::output_directory,
    );
}
