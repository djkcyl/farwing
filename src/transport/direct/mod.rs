//! Direct connections without the server (`docs/protocol/v2-design.md` §12).
//!
//! A host runs a small signalling endpoint ([`host`]): TLS over TCP, the
//! realtime [`Envelope`]s length-prefixed, and a handshake that binds both
//! device keys to the TLS channel. A controller connects to it with
//! [`client`]; the session that follows is negotiated exactly as through the
//! server. [`lan`] finds hosts on the local network; [`store`] keeps paired
//! devices, the account's device list and the pairing code.

#[cfg(feature = "controller")]
pub(crate) mod client;
#[cfg(all(windows, feature = "host"))]
pub(crate) mod host;
pub(crate) mod lan;
#[cfg(all(windows, feature = "host"))]
pub(crate) mod managed;
pub(crate) mod store;
pub(crate) use farwing_client_core::transport::direct::{LocalDevice, sanitize_name};
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::transport::direct::Target;
#[cfg(all(windows, feature = "host"))]
pub(crate) use farwing_client_core::transport::direct::{
    ROLE_CONTROLLER, ROLE_HOST, exported_key, hello, read_frame, refusal, verify_hello, write_frame,
};

use anyhow::Result;
#[cfg(all(windows, feature = "host"))]
use crate::i18n::t;
#[cfg(all(windows, feature = "host"))]
use anyhow::Context;
#[cfg(all(windows, feature = "host"))]
use std::sync::Arc;

/// This profile's device ID (derived from its key), read once per process.
/// For per-frame use in the GUI; the key of a profile does not change.
pub(crate) fn local_device_id() -> Option<String> {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(id) = ID.get() {
        return Some(id.clone());
    }
    let id = local_device().ok()?.identity.device_id;
    Some(ID.get_or_init(|| id).clone())
}

/// This profile's device: its saved key, registered or not.
pub(crate) fn local_device() -> Result<LocalDevice> {
    let native = crate::account::auth::CredentialStores::for_profile()
        .identities()?
        .load_or_create()?;
    let name = device_name(&native);
    LocalDevice::from_identity(native.client_identity()?, name)
}

/// The name this device shows to direct peers.
pub(crate) fn device_name(native: &crate::account::auth::NativeIdentity) -> String {
    native
        .device_name()
        .map(str::to_owned)
        .or_else(|| crate::platform::device_profile::computer_name().ok())
        .unwrap_or_else(|| native.suggested_name())
}

// --------------------------------------------------------------------- TLS

/// Server configuration with a self-signed certificate, created once per
/// process. The certificate is not trusted by anyone: the handshake proofs
/// authenticate the devices.
#[cfg(all(windows, feature = "host"))]
pub(crate) fn server_tls() -> Result<Arc<rustls::ServerConfig>> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ServerConfig>> = std::sync::OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(Arc::clone(config));
    }
    farwing_net::tls::init();
    let certified = rcgen::generate_simple_self_signed(vec!["farwing.direct".to_owned()])
        .context(t().session.direct_certificate_failed)?;
    let certificate = certified.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
    );
    let mut config = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .context(t().session.direct_tls_config_failed)?;
    config.alpn_protocols = vec![b"farwing-direct/2".to_vec()];
    Ok(Arc::clone(CONFIG.get_or_init(|| Arc::new(config))))
}

// ------------------------------------------------------- per-session state

#[cfg(all(windows, feature = "host"))]
tokio::task_local! {
    /// The UDP port range of the direct session being prepared on this task.
    static SESSION_PORTS: (u16, u16);
}

/// Run `future` (a host session's preparation) with the UDP ports of a
/// direct session, so its ICE agent binds there (§12.3).
#[cfg(all(windows, feature = "host"))]
pub(crate) async fn with_session_ports<F: std::future::Future>(ports: Option<(u16, u16)>, future: F) -> F::Output {
    match ports {
        Some(ports) => SESSION_PORTS.scope(ports, future).await,
        None => future.await,
    }
}

/// Apply the direct-session UDP ports of the current task, if any.
#[cfg(all(windows, feature = "host"))]
pub(crate) fn apply_session_ports(settings: &mut webrtc::api::setting_engine::SettingEngine) {
    let Ok((first, last)) = SESSION_PORTS.try_with(|ports| *ports) else {
        return;
    };
    // Every direct session shares the one UDP port (`UDP_PORTS`).
    let _ = last;
    match webrtc::ice::udp_network::EphemeralUDP::shared(first) {
        Ok(range) => {
            settings.set_udp_network(webrtc::ice::udp_network::UDPNetwork::Ephemeral(range));
            // ICE-TCP would take the same range and could shadow the endpoint
            // port on an interface address; a direct session is UDP only.
            settings.set_network_types(vec![
                webrtc::ice::network_type::NetworkType::Udp4,
                webrtc::ice::network_type::NetworkType::Udp6,
            ]);
            tracing::debug!(first, last, "direct session ICE ports");
        }
        Err(error) => tracing::warn!(%error, "direct session ICE ports rejected"),
    }
}
