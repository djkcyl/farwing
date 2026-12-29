//! Windows permission and UI adapters for shared port forwarding.
#[cfg(feature = "host")]
pub(crate) mod host;
#[cfg(feature = "desktop")]
pub(crate) mod ui;
#[cfg(feature = "desktop")]
#[path = "../../../apps/desktop/port_mapping/window.rs"]
mod window;

#[cfg(feature = "desktop")]
pub(crate) use farwing_client_core::features::port_mapping::rules::ProbeStatus;
#[cfg(feature = "controller")]
pub(crate) use farwing_client_core::features::port_mapping::{
    rules::{Protocol, Rule},
    service,
};
#[cfg(all(test, feature = "controller"))]
pub(crate) use farwing_client_core::features::port_mapping::{transport::Inbound, wire};
