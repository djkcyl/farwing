//! Session ownership and module boundaries.

#[cfg(feature = "controller")]
pub mod controller;
pub(crate) mod device_session;
#[cfg(all(windows, feature = "host"))]
pub(crate) mod host;
#[cfg(all(windows, feature = "host"))]
pub(crate) mod host_client;
#[cfg(windows)]
pub(crate) mod presence;
#[cfg(windows)]
pub(crate) use farwing_client_core::session::reconnect;
#[cfg(all(windows, feature = "host"))]
pub(crate) mod startup;

#[cfg(feature = "controller")]
pub(crate) mod negotiation;

impl crate::account::client::AuthenticatedClient {
    /// Notify the owner of this login before taking the API used for sign-out.
    pub async fn logout(&self) -> crate::account::client::LogoutOutcome {
        #[cfg(all(windows, feature = "host"))]
        crate::platform::presence::retire_account(self.account_generation()).await;
        self.on_end(crate::transport::direct::store::clear_own_devices);
        self.logout_account().await
    }
}
