//! Host-side records in service mode (`docs/protocol/v2-design.md` §12.10).
//! With the background service installed the host runs in the service's
//! resident process (SYSTEM). Its trusted devices and network switches stay
//! in that process's own profile, writable only by SYSTEM and
//! administrators. The installing user's GUI and CLI see them in the
//! resident snapshot and change them with [`Action`]s over the authorised
//! resident pipe; the resident validates every action. Without the service
//! the GUI or CLI process hosts and applies actions itself ([`perform`]).

use super::store::{self, TrustedDevice};
use crate::i18n::t;
use crate::transport::NETWORK;
use crate::transport::nat::settings::Settings;
use anyhow::{Context, Result, bail};
use farwing_client_core::transport::direct::managed::{self as shared, Applied, validate};
pub(crate) use farwing_client_core::transport::direct::managed::{Action, HostDirect};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

pub(crate) fn current() -> HostDirect {
    HostDirect::current(&NETWORK, super::host::listening_port())
}

pub(crate) fn apply(action: Action) -> Result<Applied> {
    shared::apply(&NETWORK, action)
}

/// End the current sessions of `device_id` on `host`.
pub(crate) fn end_sessions(host: &crate::features::host::Handle, device_id: &str) {
    for connection in host.status().connections {
        if connection.device_id == device_id && !connection.session_id.is_empty() {
            host.disconnect_session(&connection.session_id);
        }
    }
}

/// Apply `action` in this process, which hosts (no background service).
pub(crate) fn perform(host: Option<&crate::features::host::Handle>, action: Action) -> Result<()> {
    let applied = apply(action)?;
    if let (Some(device), Some(host)) = (applied.end_sessions_of, host) {
        end_sessions(host, &device);
    }
    Ok(())
}

/// The resident's state as last reported to this (GUI) process.
static REMOTE: Mutex<Option<HostDirect>> = Mutex::new(None);

fn remote_slot() -> std::sync::MutexGuard<'static, Option<HostDirect>> {
    REMOTE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record the resident snapshot's state (GUI side).
pub(crate) fn remember(state: HostDirect) {
    *remote_slot() = Some(state);
}

/// The resident's state, once a snapshot has arrived.
pub(crate) fn remote() -> Option<HostDirect> {
    remote_slot().clone()
}

/// In service mode the network switches shown and used are the resident's;
/// keep this process's copy (used by its controller sessions) the same.
pub(crate) fn sync_local_settings(remote: &Settings) {
    static LAST: Mutex<Option<Settings>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() == Some(remote) {
        return;
    }
    *last = Some(*remote);
    if crate::transport::nat::settings::current() != *remote
        && let Err(error) = crate::transport::nat::settings::save(*remote)
    {
        tracing::warn!(error = %format!("{error:#}"), "service network settings not copied locally");
    }
}

// Installing the service hands the user's host-side records to the
// resident through the service vault (writable by the installing user and
// SYSTEM only); uninstalling it copies the resident's back. Trusted and
// paired devices and the direct switches thus survive both.
const HANDOVER: &str = "direct-handover.json";

#[derive(Serialize, Deserialize)]
struct Handover {
    settings: Settings,
    trusted: Vec<TrustedDevice>,
}

/// Installation: the user's records, for the resident to adopt.
pub(crate) fn hand_over() -> Result<()> {
    let state = Handover {
        settings: crate::transport::nat::settings::current(),
        trusted: store::trusted(),
    };
    let path = crate::platform::windows::host_service::vault::root()?.join(HANDOVER);
    std::fs::write(path, serde_json::to_vec(&state)?).context(t().session.handover_save_failed)
}

/// The resident adopts handed-over records once, replacing its own (which
/// may be left from an earlier installation). Returns whether there were any.
pub(crate) fn take_over() -> Result<bool> {
    let path = crate::platform::windows::host_service::vault::root()?.join(HANDOVER);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let state: Handover = match serde_json::from_slice(&bytes) {
        Ok(state) => state,
        Err(error) => {
            // Never retried: kept beside for a look, out of the way.
            let _ = std::fs::rename(&path, path.with_extension("json.invalid"));
            return Err(error).context(t().session.handover_invalid);
        }
    };
    apply(Action::Network(state.settings))?;

    let count = shared::adopt_trusted(&NETWORK, state.trusted)?;
    // Removed once adopted: a failure above is retried next time.
    std::fs::remove_file(&path)?;
    tracing::info!(
        trusted = count,
        "adopted the installing user's direct records"
    );
    Ok(true)
}

/// Uninstallation, while the resident still runs: its records become the
/// user's. Without them the user's previous records stay.
pub(crate) fn take_back() {
    let result = query().and_then(|(_, state)| {
        crate::transport::nat::settings::save(state.settings)?;
        store::replace_trusted(state.trusted)
    });
    if let Err(error) = result {
        tracing::warn!(error = %format!("{error:#}"), "background service direct records not copied back");
    }
}

/// Whether host-side direct state belongs to the background service.
pub(crate) fn managed() -> bool {
    crate::platform::windows::host_service::resident::managed()
}

/// The resident's account generation and state (CLI).
pub(crate) fn query() -> Result<(String, HostDirect)> {
    use crate::platform::windows::host_service::resident::{Reply, Request, call};
    match call(Request::DirectState)? {
        Reply::DirectState { account, state } => Ok((account, *state)),
        _ => bail!("{}", t().session.error_background_reply_invalid),
    }
}

/// Perform `action` in the resident (blocking; call off the UI thread).
pub(crate) fn request(account: String, action: Action) -> Result<()> {
    use crate::platform::windows::host_service::resident::{Reply, Request, call};
    validate(&action)?;
    match call(Request::Direct {
        account,
        action: action.clone(),
    })? {
        Reply::Done => {
            if let Some(state) = remote_slot().as_mut() {
                state.assume(&action);
            }
            Ok(())
        }
        _ => bail!("{}", t().session.error_background_reply_invalid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pipe_messages_round_trip() {
        use crate::platform::windows::host_service::resident::{Reply, Request};
        let request = Request::Direct {
            account: "acct".into(),
            action: Action::SetGrants {
                device_id: "abcd".into(),
                grants: vec!["control".into()],
            },
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        match serde_json::from_slice::<Request>(&bytes).unwrap() {
            Request::Direct {
                account,
                action: Action::SetGrants { device_id, grants },
            } => {
                assert_eq!((account.as_str(), device_id.as_str()), ("acct", "abcd"));
                assert_eq!(grants, vec!["control".to_owned()]);
            }
            _ => panic!("wrong request"),
        }
        let reply = Reply::DirectState {
            account: "acct".into(),
            state: Box::new(HostDirect::default()),
        };
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert!(matches!(
            serde_json::from_slice::<Reply>(&bytes).unwrap(),
            Reply::DirectState { account, .. } if account == "acct"
        ));
    }
}
