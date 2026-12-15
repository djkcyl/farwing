//! Direct peer identity and the direct handshake independent of the listener and UI.
#[cfg(feature = "controller")]
pub mod client;
#[cfg(feature = "controller")]
mod target;
#[cfg(feature = "controller")]
pub use target::Target;

use crate::account::api::ClientIdentity;
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use farwing_protocol::direct::{self as wire, DirectHello};
use farwing_protocol::realtime::Envelope;
use tokio::io::{AsyncRead, AsyncWrite};

pub const ROLE_HOST: &str = "host";
pub const ROLE_CONTROLLER: &str = "controller";

// ------------------------------------------------------------ local device

/// This installation as a direct peer.
#[derive(Clone)]
pub struct LocalDevice {
    /// Device key and the ID derived from it: the same with or without a
    /// server (`docs/access-model.md` §2.1).
    pub identity: ClientIdentity,
    pub name: String,
}

impl LocalDevice {
    pub fn from_identity(identity: ClientIdentity, name: String) -> Result<Self> {
        let id = farwing_protocol::crypto::local_device_id(&identity.public_key())
            .context(t().session.local_key_invalid)?;
        Ok(Self {
            identity: identity.with_device_id(id),
            name,
        })
    }
}

/// A peer-supplied name, safe to show.
pub fn sanitize_name(text: &str) -> String {
    let name: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned();
    if name.is_empty() {
        t().session.unnamed_device.into()
    } else {
        name
    }
}

/// Keying material exported from an established TLS session.
pub fn exported_key<Data>(
    connection: &rustls::ConnectionCommon<Data>,
) -> Result<[u8; wire::EXPORTER_LEN]> {
    connection
        .export_keying_material([0u8; wire::EXPORTER_LEN], wire::EXPORTER_LABEL, None)
        .context(t().session.direct_key_export_failed)
}

// ----------------------------------------------------------------- framing

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Envelope>> {
    farwing_net::framing::read_frame(reader)
        .await
        .map_err(frame_error)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, envelope: &Envelope) -> Result<()> {
    farwing_net::framing::write_frame(writer, envelope)
        .await
        .map_err(frame_error)
}

pub fn frame_error(error: farwing_net::framing::FrameError) -> anyhow::Error {
    use farwing_net::framing::FrameError;
    let text = &t().session;
    match error {
        FrameError::Read(e) => anyhow::Error::new(e).context(text.direct_read_failed),
        FrameError::Length(n) => anyhow::anyhow!("{}", (text.direct_frame_length_invalid)(n)),
        FrameError::Utf8(e) => anyhow::Error::new(e).context(text.direct_not_utf8),
        FrameError::Envelope(e) => anyhow::Error::new(e).context(text.direct_data_invalid),
        // Which of the two devices has to be updated.
        FrameError::Version(v) => anyhow::anyhow!(
            "{}",
            if v > farwing_protocol::PROTOCOL_VERSION {
                text.peer_newer
            } else {
                text.peer_older
            }
        ),
        FrameError::TooLarge => anyhow::anyhow!("{}", text.direct_frame_too_large),
        FrameError::Write(e) => anyhow::Error::new(e).context(text.direct_send_failed),
    }
}

// ------------------------------------------------------------------- hello

pub fn hello(
    local: &LocalDevice,
    role: &str,
    ekm: &[u8],
    methods: Vec<String>,
    udp_port: u16,
) -> DirectHello {
    DirectHello {
        device_id: local.identity.device_id.clone(),
        public_key: local.identity.public_key(),
        name: local.name.clone(),
        platform: crate::product::platform(),
        version: crate::product::version().to_owned(),
        proof: local
            .identity
            .sign(&farwing_protocol::crypto::direct_proof_message(role, ekm)),
        methods,
        udp_port,
        admits: false,
    }
}

/// Check a peer's `direct.hello` of `role` on this TLS session.
pub fn verify_hello(hello: &DirectHello, role: &str, ekm: &[u8]) -> Result<()> {
    crate::account::api::validate_device_id(&hello.device_id)
        .context(t().session.peer_device_id_invalid)?;
    ensure!(
        farwing_protocol::crypto::valid_public_key(&hello.public_key),
        "{}",
        t().session.peer_public_key_invalid
    );
    // The device ID is derived from the key: a peer cannot claim another
    // device's ID (`docs/access-model.md` §2.1).
    if farwing_protocol::crypto::local_device_id(&hello.public_key).as_deref()
        != Some(hello.device_id.as_str())
    {
        return Err(crate::session::signal::identity::IdentityMismatch {
            device_id: hello.device_id.clone(),
        }
        .into());
    }
    farwing_protocol::crypto::verify(
        &hello.public_key,
        &farwing_protocol::crypto::direct_proof_message(role, ekm),
        &hello.proof,
    )
    .map_err(|_| anyhow::anyhow!("{}", t().session.peer_identity_proof_invalid))?;
    Ok(())
}

/// The error body of a refused handshake step.
#[cfg(feature = "host")]
pub fn refusal(code: farwing_protocol::ErrorCode, message: &str) -> farwing_protocol::ErrorBody {
    farwing_protocol::ErrorBody::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_proofs_bind_role_and_channel() {
        let key = farwing_protocol::crypto::DeviceKey::generate();
        let local = LocalDevice::from_identity(
            ClientIdentity::new("c", "", &key.seed()).unwrap(),
            "PC".into(),
        )
        .unwrap();
        assert!(farwing_protocol::ids::is_device_id(
            &local.identity.device_id
        ));
        let ekm = [9u8; 32];
        let message = hello(&local, ROLE_HOST, &ekm, Vec::new(), 0);
        verify_hello(&message, ROLE_HOST, &ekm).unwrap();
        assert!(verify_hello(&message, ROLE_CONTROLLER, &ekm).is_err());
        assert!(verify_hello(&message, ROLE_HOST, &[1u8; 32]).is_err());
    }
}
