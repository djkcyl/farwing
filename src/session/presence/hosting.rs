//! Incoming requests and local participants belong to the hosting process.
use super::{Online, Owner, PresenceEvent, PresenceState, serve_presence};
use crate::session::host_client::HostClient;
use crate::transport::signal::{SignalSession, router::Router};
use anyhow::Result;
use std::sync::{Arc, mpsc::Sender};
use tokio_util::sync::CancellationToken;

pub(super) async fn run(
    owner: &Owner,
    client: &HostClient,
    events: Sender<PresenceEvent>,
    task_cancel: CancellationToken,
) -> Result<()> {
    // This process hosts: its participants' records go up with its account.
    if let Some(account) = client.account() {
        let cancel = task_cancel.clone();
        tokio::spawn(async move { crate::account::records::upload(&account, &cancel).await });
    }
    let _assistance = crate::features::host::assist::Running::start(client.clone());
    let offline = client.offline();
    let _wol = (!offline).then(|| crate::features::host::wol::Running::start(client.clone()));
    let _wol_setup =
        (!offline).then(|| crate::features::host::wol::setup::Running::start(client.clone()));
    // One host session serves server and direct participants
    // (`docs/protocol/v2-design.md` §12). It outlives each server connection,
    // and runs on its own while the server is unreachable or not used.
    let router = Router::new();
    let direct = crate::transport::direct::host::Supervisor::start(client.clone(), Arc::clone(&router));
    let mut host = LocalHost {
        session: crate::session::host::Session::new(client.clone()),
        local: crate::transport::signal::Session::offline(Arc::clone(&router)).into(),
        router,
    };
    let result = if offline {
        let _ = events.send(PresenceEvent::State(PresenceState::Offline));
        host.session.run(&mut host.local, task_cancel.cancelled()).await
    } else {
        let online = Online {
            owner,
            direct: crate::transport::nat::settings::current().direct,
            host: Some(&mut host),
        };
        serve_presence(online, &events, &task_cancel).await
    };
    tracing::info!("host presence closing: host session");
    host.session.close().await;
    tracing::info!("host presence closing: local signalling");
    let _ = host.local.close().await;
    tracing::info!("host presence closing: direct endpoint");
    drop(direct);
    tracing::info!("host presence closed");
    result
}

pub(super) struct LocalHost {
    pub(super) session: crate::session::host::Session,
    pub(super) local: SignalSession,
    pub(super) router: Arc<Router>,
}

/// Keep host access decisions available to direct participants while offline.
pub(super) fn refresh_access(client: &HostClient) {
    let client = client.clone();
    tokio::spawn(async move {
        if let Err(error) = client.refresh_account_cache().await {
            tracing::debug!(error = %format!("{error:#}"), "account device cache not refreshed");
        }
    });
}
