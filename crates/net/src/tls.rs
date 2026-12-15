/// HTTP can start before signaling (for example, the release check).
/// Install the same TLS provider before reqwest constructs its configuration.
pub fn http_client() -> reqwest::ClientBuilder {
    init();
    reqwest::Client::builder()
}

pub fn init() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}
