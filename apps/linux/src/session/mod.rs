//! Linux profile and controller sessions.
pub mod controller;
pub(crate) mod device_session;

impl crate::account::client::AuthenticatedClient {
    pub async fn logout(&self) -> crate::account::client::LogoutOutcome {
        self.on_end(crate::transport::direct::store::clear_own_devices);
        self.on_end(crate::features::chat::cache::clear);
        self.logout_account().await
    }
}
