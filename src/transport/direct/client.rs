//! Adapt the shared handshake to this profile and the application's signal owner.
use super::store::{self, KnownHost};
use super::{LocalDevice, Target};
use crate::transport::signal::SignalSession;
use anyhow::Result;
use farwing_client_core::transport::direct::client as handshake;
use farwing_protocol::api::Relation;
use farwing_protocol::direct::DirectHello;
use tokio_util::sync::CancellationToken;

pub(crate) use handshake::Auth;

pub(crate) struct ProfileHistory;

impl handshake::HostHistory for ProfileHistory {
    fn note_host_trust(&self, device_id: &str, trusted: bool) {
        store::note_host_trust(device_id, trusted);
    }

    fn remember_host(&self, host: handshake::HostRecord<'_>) {
        store::remember_host(KnownHost {
            device_id: host.device_id.to_owned(),
            public_key: host.public_key.to_owned(),
            name: host.name.to_owned(),
            address: host.address.map(ToString::to_string).unwrap_or_default(),
            connect_id: host.connect_id.unwrap_or_default().to_owned(),
            trusted: host.trusted,
            last_seen: 0,
        });
    }
}

/// An authorised direct connection, ready for `session.start`.
pub(crate) struct Connected {
    pub signal: SignalSession,
    pub host: DirectHello,
    pub relation: Relation,
    /// The PAKE key of an access code, bound into the session's SDP.
    pub pake_key: Option<[u8; 32]>,
}

pub(crate) async fn connect(
    target: &Target,
    local: &LocalDevice,
    auth: Auth,
    expected: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Connected> {
    let connected = handshake::connect(target, local, auth, expected, cancel, &ProfileHistory).await?;
    Ok(Connected {
        signal: connected.signal.into(),
        host: connected.host,
        relation: connected.relation,
        pake_key: connected.pake_key,
    })
}

pub(crate) async fn pair(
    target: &Target,
    device_id: &str,
    local: &LocalDevice,
    shown: impl FnOnce(String),
    agreed: tokio::sync::oneshot::Receiver<()>,
    cancel: &CancellationToken,
) -> Result<DirectHello> {
    handshake::pair(target, device_id, local, shown, agreed, cancel, &ProfileHistory).await
}
