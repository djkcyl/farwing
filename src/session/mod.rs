//! Session ownership and module boundaries.

#[cfg(feature = "controller")]
pub mod controller;
pub(crate) mod device_session;
#[cfg(feature = "host")]
pub(crate) mod host;
#[cfg(feature = "host")]
pub(crate) mod host_client;
#[cfg(windows)]
pub(crate) mod presence;
pub(crate) use farwing_client_core::session::reconnect;
#[cfg(feature = "host")]
pub(crate) mod startup;

#[cfg(feature = "controller")]
pub(crate) mod negotiation;

impl crate::account::client::AuthenticatedClient {
    /// Notify the owner of this login before taking the API used for sign-out.
    pub async fn logout(&self) -> crate::account::client::LogoutOutcome {
        #[cfg(feature = "host")]
        crate::platform::presence::retire_account(self.account_generation()).await;
        self.on_end(crate::transport::direct::store::clear_own_devices);
        self.logout_account().await
    }
}
