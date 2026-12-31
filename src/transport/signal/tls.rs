//! Certificate-authenticated signaling aliases. A room's HTTPS-authenticated
//! endpoint roster can include a bare address of its DNS-named service.
//! Keep IP routing / no DNS SNI, but authenticate that service's configured
//! DNS identity instead of accepting an arbitrary certificate at the address.

use anyhow::{Context, Result, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};
use std::sync::{Arc, OnceLock};

/// Load trusted Windows ROOT CA certificates directly via CryptoAPI (replacing
/// `rustls-native-certs` + `schannel`) and cache the built verifier process-wide.
fn base_verifier() -> Result<Arc<WebPkiServerVerifier>> {
    static VERIFIER: OnceLock<Arc<WebPkiServerVerifier>> = OnceLock::new();
    if let Some(existing) = VERIFIER.get() {
        return Ok(existing.clone());
    }
    let certs = load_native_root_certs()?;
    if certs.is_empty() {
        bail!("no native TLS root certificates in system store");
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(certs);
    let verifier = WebPkiServerVerifier::builder(Arc::new(roots))
        .build()
        .context("create signaling certificate verifier")?;
    let _ = VERIFIER.set(verifier.clone());
    Ok(VERIFIER.get().cloned().unwrap_or(verifier))
}

#[cfg(not(windows))]
fn load_native_root_certs() -> Result<Vec<CertificateDer<'static>>> {
    let loaded = rustls_native_certs::load_native_certs();
    if loaded.certs.is_empty() {
        if let Some(err) = loaded.errors.into_iter().next() {
            return Err(err).context("load native TLS root certificates");
        }
    }
    Ok(loaded.certs)
}

#[cfg(windows)]
fn load_native_root_certs() -> Result<Vec<CertificateDer<'static>>> {
    use windows::Win32::Security::Cryptography::{
        CTL_USAGE, CertCloseStore, CertEnumCertificatesInStore, CertGetEnhancedKeyUsage,
        CertOpenSystemStoreW,
    };
    use windows::core::w;

    const SERVER_AUTH_OID: &[u8] = b"1.3.6.1.5.5.7.3.1";
    // CRYPT_E_NOT_FOUND (0x80092004): certificate has no EKU restriction, valid for all uses.
    const CRYPT_E_NOT_FOUND: i32 = 0x80092004u32 as i32;

    let store = unsafe { CertOpenSystemStoreW(None, w!("ROOT")) }
        .context("open Windows ROOT certificate store")?;
    let mut certs = Vec::with_capacity(128);
    let mut prev = std::ptr::null();
    loop {
        let ctx = unsafe { CertEnumCertificatesInStore(store, Some(prev)) };
        if ctx.is_null() {
            break;
        }
        prev = ctx;
        let cert = unsafe { &*ctx };
        // Filter EKU to serverAuth (or unrestricted), matching schannel::valid_certs().
        let mut needed = 0u32;
        let eku_ok = unsafe {
            match CertGetEnhancedKeyUsage(ctx, 0, None, &mut needed) {
                Ok(()) if needed == 0 => true,
                Ok(()) => {
                    let mut buf = vec![0u8; needed as usize];
                    if CertGetEnhancedKeyUsage(ctx, 0, Some(buf.as_mut_ptr().cast()), &mut needed)
                        .is_ok()
                    {
                        let usage = &*(buf.as_ptr() as *const CTL_USAGE);
                        if usage.cUsageIdentifier == 0 {
                            true
                        } else {
                            let oids = std::slice::from_raw_parts(
                                usage.rgpszUsageIdentifier,
                                usage.cUsageIdentifier as usize,
                            );
                            oids.iter().any(|p| {
                                !p.is_null()
                                    && std::ffi::CStr::from_ptr(p.0 as *const i8).to_bytes()
                                        == SERVER_AUTH_OID
                            })
                        }
                    } else {
                        false
                    }
                }
                Err(e) if e.code().0 == CRYPT_E_NOT_FOUND => true,
                Err(_) => false,
            }
        };
        if eku_ok && !cert.pbCertEncoded.is_null() && cert.cbCertEncoded > 0 {
            let der = unsafe {
                std::slice::from_raw_parts(cert.pbCertEncoded, cert.cbCertEncoded as usize)
            };
            certs.push(CertificateDer::from(der.to_vec()));
        }
    }
    // CertEnumCertificatesInStore automatically frees the previous context when it returns null.
    let _ = unsafe { CertCloseStore(Some(store), 0) };
    Ok(certs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_root_certs_load_and_build_verifier() {
        let certs = load_native_root_certs().expect("load native TLS root certificates");
        assert!(!certs.is_empty(), "expected non-empty Windows ROOT certs");
        assert!(base_verifier().is_ok());
    }
}

#[derive(Debug)]
struct RoomServiceVerifier {
    verifier: Arc<WebPkiServerVerifier>,
    identities: Vec<ServerName<'static>>,
}

impl ServerCertVerifier for RoomServiceVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        let error = match self
            .verifier
            .verify_server_cert(leaf, chain, name, ocsp, now)
        {
            Ok(verified) => return Ok(verified),
            Err(error) => error,
        };
        if matches!(name, ServerName::IpAddress(_))
            && matches!(
                error,
                Error::InvalidCertificate(
                    CertificateError::NotValidForName
                        | CertificateError::NotValidForNameContext { .. }
                )
            )
        {
            for identity in &self.identities {
                if let Ok(verified) = self
                    .verifier
                    .verify_server_cert(leaf, chain, identity, ocsp, now)
                {
                    tracing::debug!(address = ?name, service_identity = ?identity, "authenticated signaling IP alias using the room's DNS service identity");
                    return Ok(verified);
                }
            }
        }
        Err(error)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        self.verifier.verify_tls12_signature(message, cert, signed)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        self.verifier.verify_tls13_signature(message, cert, signed)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}

pub(super) fn client_config(endpoints: &[String]) -> Result<Arc<rustls::ClientConfig>> {
    let verifier = base_verifier()?;
    let mut identities = Vec::new();
    for endpoint in endpoints {
        let url = if endpoint.contains("://") {
            endpoint.clone()
        } else {
            format!("wss://{endpoint}")
        };
        let url = url::Url::parse(&url).context("invalid signaling endpoint")?;
        if url.scheme() != "wss" {
            bail!("signaling endpoint must use WSS");
        }
        let host = url
            .host_str()
            .context("signaling endpoint has no host")?
            .trim_matches(['[', ']'])
            .to_owned();
        let name = ServerName::try_from(host).context("invalid signaling certificate identity")?;
        if matches!(name, ServerName::DnsName(_)) && !identities.contains(&name) {
            identities.push(name);
        }
    }
    Ok(Arc::new(
        rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(RoomServiceVerifier {
                verifier,
                identities,
            }))
            .with_no_client_auth(),
    ))
}
