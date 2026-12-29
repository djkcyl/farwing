//! Farwing Client: self-hosted remote desktop and streaming.
#![allow(dead_code, reason = "shared client code includes features exposed by the Windows application")]

#[cfg(not(target_os = "linux"))]
compile_error!("The Linux controller requires Linux");

pub mod product;

pub const APP_NAME: &str = product::PRODUCT_NAME;
pub(crate) const VIEWER_TITLE_PREFIX: &str = "Farwing — ";
// `concat!` cannot read constants; keep the viewer title prefix in sync here.
const _: () = assert!(starts_with(VIEWER_TITLE_PREFIX, APP_NAME));
const fn starts_with(text: &str, prefix: &str) -> bool {
    let (text, prefix) = (text.as_bytes(), prefix.as_bytes());
    if text.len() < prefix.len() {
        return false;
    }
    let mut i = 0;
    while i < prefix.len() {
        if text[i] != prefix[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub mod account;
#[path = "application/linux.rs"]
pub mod application;
pub mod diagnostics;
pub mod features;
#[path = "../../desktop/mod.rs"]
mod desktop;
pub use desktop::i18n;
pub mod media;
pub use farwing_client_core::protocol;
pub mod session;
pub(crate) mod storage;
pub use desktop::transport;

mod ui;

mod platform;
