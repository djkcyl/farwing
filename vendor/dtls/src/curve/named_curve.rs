use std::sync::Mutex;

use ring::agreement;
use ring::rand::SystemRandom;

use crate::error::*;

// https://www.iana.org/assignments/tls-parameters/tls-parameters.xml#tls-parameters-8
#[repr(u16)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum NamedCurve {
    Unsupported = 0x0000,
    P256 = 0x0017,
    P384 = 0x0018,
    X25519 = 0x001d,
}

impl From<u16> for NamedCurve {
    fn from(val: u16) -> Self {
        match val {
            0x0017 => NamedCurve::P256,
            0x0018 => NamedCurve::P384,
            0x001d => NamedCurve::X25519,
            _ => NamedCurve::Unsupported,
        }
    }
}

enum PrivateKeyState {
    Pending(agreement::EphemeralPrivateKey),
    Agreed {
        peer_public_key: Vec<u8>,
        secret: Vec<u8>,
    },
    Consumed,
}

pub(crate) struct NamedCurvePrivateKey {
    curve: NamedCurve,
    inner: Mutex<PrivateKeyState>,
}

impl NamedCurvePrivateKey {
    pub(crate) fn agree(&self, curve: NamedCurve, peer_public_key: &[u8]) -> Result<Vec<u8>> {
        if self.curve != curve {
            return Err(Error::ErrNamedCurveAndPrivateKeyMismatch);
        }
        let alg = match curve {
            NamedCurve::P256 => &agreement::ECDH_P256,
            NamedCurve::P384 => &agreement::ECDH_P384,
            NamedCurve::X25519 => &agreement::X25519,
            _ => return Err(Error::ErrInvalidNamedCurve),
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, PrivateKeyState::Consumed) {
            PrivateKeyState::Pending(private_key) => {
                let peer = agreement::UnparsedPublicKey::new(alg, peer_public_key);
                let secret = agreement::agree_ephemeral(private_key, &peer, |key_material| {
                    key_material.to_vec()
                })
                .map_err(|_| Error::Other("ECDH key agreement failed".into()))?;
                *guard = PrivateKeyState::Agreed {
                    peer_public_key: peer_public_key.to_vec(),
                    secret: secret.clone(),
                };
                Ok(secret)
            }
            PrivateKeyState::Agreed {
                peer_public_key: cached_peer,
                secret,
            } => {
                let matches = cached_peer.as_slice() == peer_public_key;
                let out = secret.clone();
                *guard = PrivateKeyState::Agreed {
                    peer_public_key: cached_peer,
                    secret,
                };
                if matches {
                    Ok(out)
                } else {
                    Err(Error::ErrNamedCurveAndPrivateKeyMismatch)
                }
            }
            PrivateKeyState::Consumed => Err(Error::ErrNamedCurveAndPrivateKeyMismatch),
        }
    }
}

pub struct NamedCurveKeypair {
    pub(crate) curve: NamedCurve,
    pub(crate) public_key: Vec<u8>,
    pub(crate) private_key: NamedCurvePrivateKey,
}

fn elliptic_curve_keypair(curve: NamedCurve) -> Result<NamedCurveKeypair> {
    let alg = match curve {
        NamedCurve::P256 => &agreement::ECDH_P256,
        NamedCurve::P384 => &agreement::ECDH_P384,
        NamedCurve::X25519 => &agreement::X25519,
        _ => return Err(Error::ErrInvalidNamedCurve),
    };
    let rng = SystemRandom::new();
    let private_key = agreement::EphemeralPrivateKey::generate(alg, &rng)
        .map_err(|_| Error::Other("ECDH keypair generation failed".into()))?;
    let public_key = private_key
        .compute_public_key()
        .map_err(|_| Error::Other("ECDH public key computation failed".into()))?
        .as_ref()
        .to_vec();

    Ok(NamedCurveKeypair {
        curve,
        public_key,
        private_key: NamedCurvePrivateKey {
            curve,
            inner: Mutex::new(PrivateKeyState::Pending(private_key)),
        },
    })
}

impl NamedCurve {
    pub fn generate_keypair(&self) -> Result<NamedCurveKeypair> {
        match *self {
            NamedCurve::X25519 => elliptic_curve_keypair(NamedCurve::X25519),
            NamedCurve::P256 => elliptic_curve_keypair(NamedCurve::P256),
            NamedCurve::P384 => elliptic_curve_keypair(NamedCurve::P384),
            _ => Err(Error::ErrInvalidNamedCurve),
        }
    }
}
