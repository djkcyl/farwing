//! Linux device actions and viewer ownership.
use crate::account::{api::DeviceInfo, client::AuthenticatedClient, power::PowerAction};
pub(crate) use crate::desktop::controller::shutdown_services;
use crate::i18n::t;
use crate::platform::network::wol;
use farwing_client_core::session::controller::connection::deliver_local_wake;

pub(crate) mod devices;
mod viewing;

pub(crate) async fn power_owned_device(
    client: &AuthenticatedClient,
    device: &DeviceInfo,
    action: PowerAction,
) -> anyhow::Result<String> {
    // Only the confirmed wake action shares the current LAN. Other helpers
    // can still wake the target when this machine has no eligible adapter.
    let mut registration_failed = false;
    if action == PowerAction::Wake {
        let registered = match wol::registration().await {
            Ok(info) => {
                client
                    .request(|api| async move { api.wol_info(info.into()).await })
                    .await
            }
            Err(error) => Err(error),
        };
        if !matches!(registered, Ok(true)) {
            tracing::warn!(?registered, "local wake network registration failed");
            registration_failed = true;
        }
    }
    let mut receipt = client.power_owned_device(device, action, || {}).await?;
    deliver_local_wake(action, &mut receipt, async |target| {
        wol::wake_locally(target, client.ended()).await
    })
    .await;
    let mut summary = receipt.summary(action);
    if registration_failed && receipt.local_packets.is_none() {
        summary.push_str(" · ");
        summary.push_str(t().features.wol_registration_incomplete);
    }
    Ok(summary)
}
