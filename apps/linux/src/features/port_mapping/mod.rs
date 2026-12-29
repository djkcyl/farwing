//! Linux window for the shared forwarding service.
pub(crate) mod ui;
#[path = "../../../../desktop/port_mapping/window.rs"]
mod window;

pub(crate) use farwing_client_core::features::port_mapping::{
    rules::{ProbeStatus, Protocol, Rule},
    service,
};
#[cfg(test)]
pub(crate) use farwing_client_core::features::port_mapping::{transport::Inbound, wire};
