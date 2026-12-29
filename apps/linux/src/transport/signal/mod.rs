//! Signalling and account presence share this profile's server and NAT monitor.
use farwing_client_core::session::presence::Profile;

mod controller;

pub(crate) const PROFILE: Profile = Profile {
    server: crate::account::server::UPDATES,
    start_network: crate::transport::nat::start,
};
