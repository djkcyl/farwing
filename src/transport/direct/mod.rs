//! Direct connections without the server (`docs/protocol/v2-design.md` §12).
//!
//! A host runs a small signalling endpoint ([`host`]): TLS over TCP, the
//! realtime [`Envelope`]s length-prefixed, and a handshake that binds both
//! device keys to the TLS channel. A controller connects to it with
//! [`client`]; the session that follows is negotiated exactly as through the
//! server. [`lan`] finds hosts on the local network; [`store`] keeps paired
//! devices, the account's device list and the pairing code.

#[path = "../../../apps/desktop/transport/direct/mod.rs"]
mod profile;
pub(crate) use profile::*;
#[cfg(feature = "host")]
pub(crate) mod host;
#[cfg(feature = "host")]
pub(crate) mod managed;
pub(crate) mod store;
