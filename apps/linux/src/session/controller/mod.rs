//! Windows profile and connection ownership for the shared controller.
use crate::account::client::AuthenticatedClient;
use crate::account::power::{PowerAction, PowerReceipt};
use crate::transport::rtc::NativePeer;
use anyhow::Result;
pub(crate) use farwing_client_core::session::controller::assist::target_label as assist_target_label;
pub use farwing_client_core::session::controller::connection::{ConnectionSummary, VideoInput};
use farwing_client_core::session::controller::connection::{Connections, deliver_local_wake};
pub use farwing_client_core::session::controller::progress::ConnectionProgressReporter;
pub(crate) use farwing_client_core::session::controller::{
    cancellable, room_released, room_replaced,
};
pub type ControllerConnection =
    farwing_client_core::session::controller::connection::ControllerConnection<NativePeer>;
pub use connection::{connect_saved_alias, connect_saved_alias_with_progress};
pub use direct::DirectRequest;

mod connection;
pub(crate) mod viewing;

pub(crate) fn has_gui_connection(controller: &str, target: &str) -> bool {
    SESSIONS.get(&shared::key(controller, target)).is_some()
}
pub(crate) struct LocalConnectionActivity {
    pub viewing: bool,
    pub controlling: bool,
}
pub(crate) fn gui_connection_activity(
    controller: &str,
    target: &str,
) -> Option<LocalConnectionActivity> {
    SESSIONS
        .get(&shared::key(controller, target))
        .map(|session| LocalConnectionActivity {
            viewing: session.is_viewing(),
            controlling: session.peer.stream_control_handle().mouse().mode()
                != crate::features::remote_input::MouseMode::View,
        })
}
mod channels;
pub(crate) mod direct;
use farwing_client_core::session::controller::shared;
static SESSIONS: std::sync::LazyLock<Connections<NativePeer>> =
    std::sync::LazyLock::new(shared::Pool::default);

pub(crate) fn request_audio_only(controller: &str, target: &str, enabled: bool) {
    if let Some(session) = SESSIONS.get(&shared::key(controller, target)) {
        session
            .peer
            .stream_control_handle()
            .request_audio_only(enabled);
    }
}

pub(crate) async fn power_owned_device(
    client: &AuthenticatedClient,
    device: &crate::account::api::DeviceInfo,
    action: PowerAction,
    on_send: impl FnOnce(),
) -> Result<PowerReceipt> {
    let mut receipt = client.power_owned_device(device, action, on_send).await?;
    deliver_local_wake(action, &mut receipt, crate::features::wol::wake_locally).await;
    Ok(receipt)
}

#[cfg(test)]
#[tokio::test]
async fn local_wake_requires_server_confirmation_and_preserves_the_receipt_on_failure() {
    let mut receipt = PowerReceipt {
        assist_count: Some(2),
        target: Some(Default::default()),
        ..Default::default()
    };
    deliver_local_wake(
        PowerAction::Wake,
        &mut receipt,
        crate::features::wol::wake_locally,
    )
    .await;
    assert_eq!(receipt.local_packets, None);
    receipt.current_device_in_same_network = Some(true);
    deliver_local_wake(
        PowerAction::Reboot,
        &mut receipt,
        crate::features::wol::wake_locally,
    )
    .await;
    assert_eq!(receipt.local_packets, None);
    // An invalid target fails before enumerating interfaces or sending packets.
    deliver_local_wake(
        PowerAction::Wake,
        &mut receipt,
        crate::features::wol::wake_locally,
    )
    .await;
    assert_eq!(receipt.local_packets, Some(0));
    assert_eq!(receipt.assist_count, Some(2));
}

pub(crate) async fn shutdown_services() {
    crate::features::port_mapping::service::shutdown_all().await;
    crate::features::file_transfer::service::shutdown_all().await;
    crate::diagnostics::remote::service::shutdown_all().await;
    SESSIONS.shutdown_all().await;
}
