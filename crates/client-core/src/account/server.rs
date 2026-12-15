//! The Farwing Server this profile talks to, and how its certificate is trusted.
//!
//! The setting belongs to the current profile and is stored as a small JSON file
//! in the profile's data directory. It contains no secrets: the account and
//! device credentials live in the operating-system credential store.
//!
//! Self-hosted servers often use a private CA or a self-signed certificate. A
//! server is trusted when its chain validates against the system roots (plus an
//! optional extra CA), or when its leaf certificate matches a SHA-256 pin that
//! the user confirmed.

use crate::i18n::t;
use anyhow::{Context, Result, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, Mutex};
use url::Url;

const FILE_NAME: &str = "server.json";
const SCHEMA: u8 = 1;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Stored {
    schema: u8,
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ca_pem: Option<String>,
    /// The key credentials are bound to, when the server moved away from
    /// the address it was set up with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

/// A validated server setting.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerConfig {
    origin: Url,
    pinned_sha256: Option<[u8; 32]>,
    ca_pem: Option<String>,
    key: Option<String>,
}

/// Settings this process followed the server to (`server.changed`): HTTPS
/// clients built for the previous one use them.
static FOLLOWED: Mutex<Vec<ServerConfig>> = Mutex::new(Vec::new());

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("origin", &self.origin.as_str())
            .field("pinned", &self.pinned_sha256.is_some())
            .field("custom_ca", &self.ca_pem.is_some())
            .finish()
    }
}

pub fn copy_setting(from: &Path, to: &Path) -> Result<bool> {
    let Some(bytes) = crate::storage::read_bytes(&from.join(FILE_NAME))
        .context(t().session.server_settings_read_failed)?
    else {
        return Ok(false);
    };
    let stored: Stored =
        serde_json::from_slice(&bytes).context(t().session.server_settings_invalid)?;
    anyhow::ensure!(
        stored.schema == SCHEMA,
        "{}",
        t().session.server_settings_unsupported
    );
    crate::storage::write_bytes(&to.join(FILE_NAME), &bytes)
        .context(t().session.server_settings_save_failed)?;
    Ok(true)
}

impl ServerConfig {
    /// Parse a user-entered address. `host[:port]` implies `https://`.
    pub fn new(address: &str, pinned_sha256: Option<&str>, ca_pem: Option<String>) -> Result<Self> {
        let address = address.trim();
        if address.is_empty() {
            bail!("{}", t().session.server_address_required);
        }
        let text = if address.contains("://") {
            address.to_owned()
        } else {
            format!("https://{address}")
        };
        let mut url = Url::parse(&text).context(t().session.server_address_invalid)?;
        if url.scheme() != "https" {
            bail!("{}", t().session.server_address_https);
        }
        if url.host_str().is_none_or(str::is_empty) {
            bail!("{}", t().session.server_address_no_host);
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("{}", t().session.server_address_credentials);
        }
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
        let pinned_sha256 = pinned_sha256
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(parse_fingerprint)
            .transpose()?;
        if let Some(pem) = &ca_pem {
            parse_ca(pem)?;
        }
        Ok(Self {
            origin: url,
            pinned_sha256,
            ca_pem,
            key: None,
        })
    }

    /// Read the saved server in a profile directory.
    pub fn load_from(directory: &Path) -> Result<Option<Self>> {
        let Some(bytes) = crate::storage::read_bytes(&directory.join(FILE_NAME))
            .context(t().session.server_settings_read_failed)?
        else {
            return Ok(None);
        };
        let stored: Stored =
            serde_json::from_slice(&bytes).context(t().session.server_settings_invalid)?;
        anyhow::ensure!(
            stored.schema == SCHEMA,
            "{}",
            t().session.server_settings_unsupported
        );
        let mut config = Self::new(&stored.url, stored.pinned_sha256.as_deref(), stored.ca_pem)?;
        config.key = stored.key;
        Ok(Some(config))
    }

    pub fn save_to(&self, directory: &Path) -> Result<()> {
        let stored = Stored {
            schema: SCHEMA,
            url: self.origin().to_owned(),
            pinned_sha256: self.pinned_sha256.map(hex),
            ca_pem: self.ca_pem.clone(),
            key: self.key.clone(),
        };
        crate::storage::write(&directory.join(FILE_NAME), &stored)
            .context(t().session.server_settings_save_failed)
    }

    pub fn clear_from(directory: &Path) -> Result<()> {
        crate::storage::remove(&directory.join(FILE_NAME))
            .context(t().session.server_settings_delete_failed)
    }

    /// `https://host[:port]` without a trailing slash.
    pub fn origin(&self) -> &str {
        self.origin.as_str().trim_end_matches('/')
    }

    /// Stable key that binds credentials to this server: its address when it
    /// was set up here.
    pub fn key(&self) -> String {
        self.key
            .clone()
            .unwrap_or_else(|| self.origin().to_ascii_lowercase())
    }

    /// This setting after the server announced `changed`, if that concerns
    /// it (its address was the previous one, or is the new one) and changes
    /// it. A pinned certificate follows the announced one.
    pub fn follow(
        &self,
        changed: &farwing_protocol::realtime::ServerChanged,
    ) -> Result<Option<Self>> {
        let ours = |address: &str| {
            Self::new(address, None, None)
                .is_ok_and(|c| c.origin().eq_ignore_ascii_case(self.origin()))
        };
        if !ours(&changed.previous) && !ours(&changed.url) {
            return Ok(None);
        }
        let mut next = Self::new(&changed.url, None, self.ca_pem.clone())?;
        next.pinned_sha256 = match (&changed.sha256, self.pinned_sha256) {
            (Some(sha256), Some(_)) => Some(parse_fingerprint(sha256)?),
            (_, pinned) => pinned,
        };
        let key = self.key();
        next.key = (next.origin().to_ascii_lowercase() != key).then_some(key);
        Ok((next != *self).then_some(next))
    }

    /// HTTPS clients of this process built for a setting with the same key
    /// use this one from now on.
    pub fn followed(&self) {
        let mut followed = FOLLOWED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        followed.retain(|c| c.key() != self.key());
        followed.push(self.clone());
    }

    /// The setting this process followed the server to, if this one is out
    /// of date.
    pub(crate) fn current(&self) -> Option<Self> {
        let followed = FOLLOWED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        followed
            .iter()
            .find(|c| c.key() == self.key() && *c != self)
            .cloned()
    }

    pub fn host(&self) -> &str {
        self.origin.host_str().unwrap_or_default()
    }

    pub fn pinned_fingerprint(&self) -> Option<String> {
        self.pinned_sha256.map(hex)
    }

    pub fn has_custom_ca(&self) -> bool {
        self.ca_pem.is_some()
    }

    /// Absolute URL of a server path.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin())
    }

    /// Whether a server-supplied realtime endpoint belongs to this server.
    /// Endpoints may use another port of the same host, never another host.
    pub fn accepts_endpoint(&self, endpoint: &Url) -> bool {
        endpoint.scheme() == "wss"
            && endpoint
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(self.host()))
    }

    /// TLS configuration shared by HTTPS and WSS. `alpn` selects HTTP/1.1 for
    /// the HTTP client; the WebSocket handshake uses no ALPN.
    pub fn tls(&self, alpn_http1: bool) -> Result<Arc<rustls::ClientConfig>> {
        farwing_net::tls::init();
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
        if let Some(pem) = &self.ca_pem {
            for certificate in parse_ca(pem)? {
                roots
                    .add(certificate)
                    .context(t().session.custom_ca_invalid)?;
            }
        }
        if roots.is_empty() && self.pinned_sha256.is_none() {
            bail!("{}", t().session.no_trusted_roots);
        }
        let webpki = if roots.is_empty() {
            None
        } else {
            Some(
                WebPkiServerVerifier::builder(Arc::new(roots))
                    .build()
                    .context(t().session.verifier_failed)?,
            )
        };
        let provider = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .context(t().session.tls_provider_missing)?;
        let verifier = Arc::new(Verifier {
            webpki,
            pinned: self.pinned_sha256,
            provider,
        });
        let mut config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        if alpn_http1 {
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
        }
        Ok(Arc::new(config))
    }
}

/// No server has been configured for this profile.
#[derive(Debug)]
pub struct NoServer;

impl std::fmt::Display for NoServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(t().session.no_server_configured)
    }
}

impl std::error::Error for NoServer {}

/// The server's certificate is not the pinned one (and nothing else
/// vouches for it).
#[derive(Debug)]
pub(crate) struct PinMismatch;

impl std::fmt::Display for PinMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server's certificate is not the pinned one")
    }
}

impl std::error::Error for PinMismatch {}

#[derive(Debug)]
struct Verifier {
    webpki: Option<Arc<WebPkiServerVerifier>>,
    pinned: Option<[u8; 32]>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // A pin is an explicit user decision about this exact certificate.
        // It replaces chain and name validation for that certificate only.
        let mismatch = match self.pinned {
            Some(pinned) => {
                let actual: [u8; 32] = Sha256::digest(leaf.as_ref()).into();
                if constant_time_eq(&actual, &pinned) {
                    return Ok(ServerCertVerified::assertion());
                }
                true
            }
            None => false,
        };
        let verified = match &self.webpki {
            Some(verifier) => verifier.verify_server_cert(leaf, chain, name, ocsp, now),
            None => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
        };
        // Another certificate where one was pinned: say so.
        verified.map_err(|error| {
            if mismatch {
                rustls::Error::InvalidCertificate(rustls::CertificateError::Other(
                    rustls::OtherError(Arc::new(PinMismatch)),
                ))
            } else {
                error
            }
        })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            signed,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signed,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Result of inspecting a server certificate before trusting it.
#[derive(Clone, Debug)]
pub struct CertificateProbe {
    /// SHA-256 of the leaf certificate, lower-case hex.
    pub sha256: String,
    /// Whether the chain already validates against the system roots.
    pub trusted_by_system: bool,
}

/// Connect once and report the server certificate, so the user can compare
/// the fingerprint with the one printed by `farwing-server` and pin it.
pub async fn probe_certificate(address: &str) -> Result<CertificateProbe> {
    use tokio_rustls::TlsConnector;

    let config = ServerConfig::new(address, None, None)?;
    farwing_net::tls::init();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .context(t().session.tls_provider_missing)?;
    let seen = Arc::new(Mutex::new(None::<Vec<u8>>));
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let webpki = (!roots.is_empty())
        .then(|| WebPkiServerVerifier::builder(Arc::new(roots)).build())
        .transpose()
        .context(t().session.verifier_failed)?;
    let recorder = Arc::new(Recorder {
        seen: Arc::clone(&seen),
        webpki,
        trusted: Mutex::new(false),
        provider,
    });
    let tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(recorder.clone())
        .with_no_client_auth();
    let host = config.host().trim_matches(['[', ']']).to_owned();
    let port = config.origin.port_or_known_default().unwrap_or(443);
    let stream = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let addresses = tokio::net::lookup_host((host.as_str(), port))
            .await?
            .collect::<Vec<_>>();
        farwing_net::dial::connect(&addresses).await
    })
    .await
    .context(t().session.server_connect_timeout)?
    .context(t().session.server_cannot_connect)?;
    let name = ServerName::try_from(host).context(t().session.server_host_invalid)?;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        TlsConnector::from(Arc::new(tls)).connect(name, stream),
    )
    .await
    .context(t().session.tls_handshake_timeout)?
    .context(t().session.tls_handshake_failed)?;
    let leaf = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .context(t().session.server_no_certificate)?;
    let trusted_by_system = *recorder
        .trusted
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(CertificateProbe {
        sha256: hex(Sha256::digest(&leaf).into()),
        trusted_by_system,
    })
}

#[derive(Debug)]
struct Recorder {
    seen: Arc<Mutex<Option<Vec<u8>>>>,
    webpki: Option<Arc<WebPkiServerVerifier>>,
    trusted: Mutex<bool>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Recorder {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        *self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(leaf.to_vec());
        let trusted = self
            .webpki
            .as_ref()
            .is_some_and(|v| v.verify_server_cert(leaf, chain, name, ocsp, now).is_ok());
        *self
            .trusted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = trusted;
        // Inspection only: the probe connection is closed without sending data.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            signed,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signed,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32]> {
    let digits: String = value
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .collect();
    anyhow::ensure!(
        digits.len() == 64 && digits.bytes().all(|b| b.is_ascii_hexdigit()),
        "{}",
        t().session.fingerprint_format
    );
    let mut output = [0u8; 32];
    for (index, byte) in output.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16)?;
    }
    Ok(output)
}

fn parse_ca(pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    use rustls::pki_types::pem::PemObject;
    let certificates = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context(t().session.ca_not_pem)?;
    anyhow::ensure!(!certificates.is_empty(), "{}", t().session.ca_file_empty);
    Ok(certificates)
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_directories_keep_server_bindings_separate() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "farwing-profiles-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let first = dir.join("first");
        let second = dir.join("second");
        let original = ServerConfig::new("one.test", Some(&"ab".repeat(32)), None)?;
        let moved = original
            .follow(&farwing_protocol::realtime::ServerChanged {
                previous: original.origin().to_owned(),
                url: "https://new.test".into(),
                sha256: None,
            })?
            .unwrap();
        moved.save_to(&first)?;
        assert!(ServerConfig::load_from(&second)?.is_none());
        let other = ServerConfig::new("other.test", None, None)?;
        other.save_to(&second)?;
        let saved = ServerConfig::load_from(&first)?.unwrap();
        assert_eq!(saved, moved);
        assert_eq!(saved.key(), original.key());
        ServerConfig::clear_from(&first)?;
        assert!(ServerConfig::load_from(&first)?.is_none());
        assert_eq!(ServerConfig::load_from(&second)?, Some(other));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn server_setting_handover_preserves_the_record_and_rejects_unknown_schemas() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("farwing-setting-{}", uuid::Uuid::new_v4().simple()));
        let from = dir.join("from");
        let to = dir.join("to");
        assert!(!copy_setting(&from, &to)?);
        let original = br#"{"schema":1,"url":"https://example.test","key":"original"}"#;
        crate::storage::write_bytes(&from.join(FILE_NAME), original)?;
        assert!(copy_setting(&from, &to)?);
        crate::storage::write_bytes(
            &from.join(FILE_NAME),
            br#"{"schema":2,"url":"https://other.test"}"#,
        )?;
        assert!(copy_setting(&from, &to).is_err());
        assert_eq!(std::fs::read(to.join(FILE_NAME))?, original);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn normalizes_addresses() {
        let config = ServerConfig::new("farwing.example.com:8443/path?x=1", None, None).unwrap();
        assert_eq!(config.origin(), "https://farwing.example.com:8443");
        assert!(ServerConfig::new("http://example.com", None, None).is_err());
        let pin = "AB:".repeat(31) + "AB";
        let config = ServerConfig::new("example.com", Some(&pin), None).unwrap();
        assert_eq!(config.pinned_fingerprint().unwrap(), "ab".repeat(32));
        let endpoint = Url::parse("wss://EXAMPLE.com:9443/api/v2/ws").unwrap();
        assert!(config.accepts_endpoint(&endpoint));
        assert!(!config.accepts_endpoint(&Url::parse("wss://other.com/api/v2/ws").unwrap()));
    }

    #[test]
    fn follows_the_server_to_its_new_address_and_certificate() {
        use farwing_protocol::realtime::ServerChanged;
        let changed = |url: &str, previous: &str, sha256: Option<String>| ServerChanged {
            url: url.into(),
            previous: previous.into(),
            sha256,
        };
        let new_pin = "CD:".repeat(31) + "CD";
        let config =
            ServerConfig::new("old.example.com:8443", Some(&"ab".repeat(32)), None).unwrap();
        let moved = config
            .follow(&changed(
                "https://new.example.com/",
                "https://OLD.example.com:8443",
                Some(new_pin.clone()),
            ))
            .unwrap()
            .unwrap();
        assert_eq!(moved.origin(), "https://new.example.com");
        assert_eq!(moved.pinned_fingerprint().unwrap(), "cd".repeat(32));
        // Credentials stay bound to the server, not to its address.
        assert_eq!(moved.key(), config.key());
        let away = changed(
            "https://new.example.com",
            "https://old.example.com:8443",
            Some(new_pin),
        );
        // Another address of the server: not this client's.
        let elsewhere = ServerConfig::new("192.168.1.5:8443", None, None).unwrap();
        assert!(elsewhere.follow(&away).unwrap().is_none());
        // Trusted through the system roots: no pin is added.
        let trusted = ServerConfig::new("old.example.com:8443", None, None).unwrap();
        assert!(
            trusted
                .follow(&away)
                .unwrap()
                .unwrap()
                .pinned_fingerprint()
                .is_none()
        );
        // Back to the first address: the key is the address again.
        let back_again = changed(
            "https://old.example.com:8443",
            "https://new.example.com",
            None,
        );
        let back = moved.follow(&back_again).unwrap().unwrap();
        assert_eq!(back.key(), config.key());
        assert!(back.key.is_none());
        assert_eq!(back.pinned_fingerprint().unwrap(), "cd".repeat(32));
        assert!(back.follow(&back_again).unwrap().is_none());
    }
}
