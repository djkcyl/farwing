//! The version used on the wire belongs to the executable, not this crate.
use std::sync::OnceLock;

static VERSION: OnceLock<&'static str> = OnceLock::new();

pub const ARCH: &str = std::env::consts::ARCH;

pub fn set_version(version: &'static str) {
    let _ = VERSION.set(version);
}

pub fn version() -> &'static str {
    VERSION.get().copied().unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub fn platform() -> farwing_protocol::Platform {
    farwing_protocol::Platform::parse(std::env::consts::OS)
        .unwrap_or(farwing_protocol::Platform::Unknown)
}
