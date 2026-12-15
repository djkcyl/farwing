//! Client policy shared by native frontends. The application owns the
//! devices, secure stores, presentation and platform services.
#![forbid(unsafe_code)]

pub mod account;
pub mod features;
pub mod i18n;
pub mod media;
pub mod product;
pub mod protocol;
pub mod session;
pub mod storage;
pub mod transport;
