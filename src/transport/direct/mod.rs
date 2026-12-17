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
pub(crate) use farwing_client_core::transport::direct::LocalDevice;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::transport::direct::Target;

use anyhow::Result;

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
