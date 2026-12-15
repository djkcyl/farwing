//! Typed requests to the installed resident.
use super::resident::{self, Reply, Request};
use crate::account::device_change::relay::Cursor;
use crate::features::host::RemoteAction;
use crate::session::presence::resident::Snapshot;
use anyhow::Result;

pub(crate) use super::super::components::maintaining;
pub(crate) use super::resident::managed;

pub(crate) async fn initialize(force: bool) -> Result<crate::account::auth::NativeIdentity> {
    match resident::request(Request::Initialize { force }).await? {
        Reply::Identity(value) => Ok(*value),
        _ => anyhow::bail!(
            "{}",
            crate::i18n::t().session.error_background_reply_invalid
        ),
    }
}

pub(crate) async fn set_policy(policy: crate::account::api::DevicePolicy) -> Result<()> {
    resident::request(Request::Policy(policy)).await.map(|_| ())
}

pub(crate) async fn set_device_name(device: String, value: String) -> Result<()> {
    resident::request(Request::Name { device, value })
        .await
        .map(|_| ())
}

pub(crate) async fn retire_account(account: String) {
    if managed() {
        let _ = resident::request(Request::Retire { account }).await;
    }
}

pub(crate) async fn snapshot(
    ui: bool,
    device_cursor: Option<Cursor>,
    language: String,
    seen: Option<u64>,
) -> Result<Option<Box<Snapshot>>> {
    let reply = resident::request(Request::Snapshot {
        ui,
        device_cursor,
        language: Some(language),
        seen,
    })
    .await?;
    Ok(match reply {
        Reply::Snapshot(snapshot) => Some(snapshot),
        _ => None,
    })
}

pub(crate) async fn send_action(account: String, action: RemoteAction) -> Result<()> {
    let request = match action {
        RemoteAction::Retry => Request::Retry { account },
        RemoteAction::Disconnect(session) => Request::Disconnect { account, session },
        RemoteAction::BlockControl(session, blocked) => Request::BlockControl {
            account,
            session,
            blocked,
        },
    };
    resident::request(request).await.map(|_| ())
}
