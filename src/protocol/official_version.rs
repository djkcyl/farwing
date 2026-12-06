//! The inspected Windows build and the compatibility levels sent on the wire.
//!
//! These values identify the client to the service and official peers; they are
//! not the OpenUUYC package version. Stale values can cause a connection to be
//! rejected as "client version too low". CLIENT feeds the API's X-Param-VN/VC
//! headers and ConnectOptions field 12; SDK feeds the streamer_version header.
//! Keep them aligned with the inspected protocol implementation, including the
//! accompanying entitlement/handshake changes, rather than bumping them alone.
pub(crate) const REFERENCE_CLIENT: &str = "4.50.0.6652";
pub(crate) const REFERENCE_SDK: &str = "V4.16.1";
pub(crate) const CLIENT: &str = REFERENCE_CLIENT;
pub(crate) const SDK: &str = REFERENCE_SDK;
pub(crate) const CAPTURE_SETTING_LEVEL: u32 = 6;
pub(crate) const CAPTURE_SETTING_RPC_MIN_LEVEL: u32 = 1;
pub(crate) const CUSTOM_BITRATE_MIN_LEVEL: u32 = 4;
