//! OpenUUYC <-> OpenUUYC native MCP extension (`OUMCP01`) over `BINARY_DATA_CHANNEL`.
//!
//! Coexists cleanly alongside official `TERM` frames, `OUTERM01`, and `OUDIAG01` on
//! `BINARY_DATA_CHANNEL`. Only negotiated when the controller advertises
//! `"openuuyc_mcp": 1` in `streamer_data` and the remote host is also OpenUUYC.
//! Official UU peers never receive `OUMCP01` frames, and every MCP tool falls back
//! transparently to official-compatible channels when `OUMCP01` is unavailable.

pub(crate) mod controller;
#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub(crate) mod host_agent;
#[cfg(windows)]
mod host_capture;
#[cfg(windows)]
mod host_clipboard;
#[cfg(windows)]
mod host_exec;
#[cfg(windows)]
mod host_fs;
#[cfg(windows)]
mod host_ocr;
#[cfg(windows)]
mod host_sysinfo;
#[cfg(windows)]
mod host_uia;
#[cfg(not(windows))]
mod host_unsupported;
pub(crate) mod protocol;

pub(crate) use controller::Controller;
#[cfg(windows)]
pub(crate) use host::{HostBinding, bind as bind_host};
#[cfg(not(windows))]
pub(crate) use host_unsupported::{HostBinding, bind as bind_host};
pub(crate) use protocol::{HostCapabilities, McpPeerRequest, McpPeerResponse, is_packet};
