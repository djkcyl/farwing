//! Adapter discovery is shared by capture and viewing.
mod adapters;
pub(crate) use adapters::encoding_adapters;
#[cfg(feature = "host")]
pub(crate) use adapters::EncodingAdapter;

#[cfg(feature = "controller")]
mod content;
#[cfg(feature = "controller")]
mod presenter;
#[cfg(feature = "controller")]
mod readiness;
#[cfg(feature = "controller")]
mod visibility;
#[cfg(feature = "controller")]
pub(crate) use presenter::*;
