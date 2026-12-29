//! Linux window for the shared forwarding service.
pub(crate) mod ui;
use crate::desktop::port_mapping::window;

pub(crate) use farwing_client_core::features::port_mapping::service;
#[cfg(test)]
pub(crate) use farwing_client_core::features::port_mapping::{transport::Inbound, wire};
