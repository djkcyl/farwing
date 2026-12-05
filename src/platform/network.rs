//! Host network facts shared by discovery and direct-connect code.
//!
//! The Windows backend enumerates up interfaces with a default gateway; other
//! platforms add their implementation here rather than teaching callers about
//! Windows adapter APIs.

#[cfg(windows)]
pub(crate) use crate::platform::windows::device_profile::lan_ipv4_addresses;
