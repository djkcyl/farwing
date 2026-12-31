// AES-GCM (Galois Counter Mode) backed by `ring` (AES-NI / PCLMULQDQ).
// RFC 5288 https://tools.ietf.org/html/rfc5288

use std::io::Cursor;
use std::sync::Arc;

use rand::Rng;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};

use super::*;
use crate::content::*;
use crate::error::*;
use crate::record_layer::record_layer_header::*;

const CRYPTO_GCM_TAG_LENGTH: usize = 16;
const CRYPTO_GCM_NONCE_LENGTH: usize = 12;

#[derive(Clone)]
pub struct CryptoGcm {
    local_gcm: Arc<LessSafeKey>,
    remote_gcm: Arc<LessSafeKey>,
    local_write_iv: [u8; 4],
    remote_write_iv: [u8; 4],
}

impl CryptoGcm {
    pub fn new(
        local_key: &[u8],
        local_write_iv: &[u8],
        remote_key: &[u8],
        remote_write_iv: &[u8],
    ) -> Self {
        let local_gcm = Arc::new(LessSafeKey::new(
            UnboundKey::new(&AES_128_GCM, local_key).expect("valid AES-128-GCM local key"),
        ));
        let remote_gcm = Arc::new(LessSafeKey::new(
            UnboundKey::new(&AES_128_GCM, remote_key).expect("valid AES-128-GCM remote key"),
        ));
        let mut l_iv = [0u8; 4];
        l_iv.copy_from_slice(&local_write_iv[..4]);
        let mut r_iv = [0u8; 4];
        r_iv.copy_from_slice(&remote_write_iv[..4]);

        CryptoGcm {
            local_gcm,
            remote_gcm,
            local_write_iv: l_iv,
            remote_write_iv: r_iv,
        }
    }

    pub fn encrypt(&self, pkt_rlh: &RecordLayerHeader, raw: &[u8]) -> Result<Vec<u8>> {
        let payload = &raw[RECORD_LAYER_HEADER_SIZE..];
        let header = &raw[..RECORD_LAYER_HEADER_SIZE];

        let mut nonce_bytes = [0u8; CRYPTO_GCM_NONCE_LENGTH];
        nonce_bytes[..4].copy_from_slice(&self.local_write_iv);
        rand::rng().fill(&mut nonce_bytes[4..]);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let additional_data = generate_aead_additional_data(pkt_rlh, payload.len());

        let mut r = Vec::with_capacity(
            RECORD_LAYER_HEADER_SIZE + 8 + payload.len() + CRYPTO_GCM_TAG_LENGTH,
        );
        r.extend_from_slice(header);
        r.extend_from_slice(&nonce_bytes[4..]);
        r.extend_from_slice(payload);

        let tag = self
            .local_gcm
            .seal_in_place_separate_tag(
                nonce,
                Aad::from(&additional_data),
                &mut r[RECORD_LAYER_HEADER_SIZE + 8..],
            )
            .map_err(|_| Error::Other("AES-GCM encrypt failed".into()))?;
        r.extend_from_slice(tag.as_ref());

        // Update recordLayer size to include explicit nonce + tag
        let r_len = (r.len() - RECORD_LAYER_HEADER_SIZE) as u16;
        r[RECORD_LAYER_HEADER_SIZE - 2..RECORD_LAYER_HEADER_SIZE]
            .copy_from_slice(&r_len.to_be_bytes());

        Ok(r)
    }

    pub fn decrypt(&self, r: &[u8]) -> Result<Vec<u8>> {
        let mut reader = Cursor::new(r);
        let h = RecordLayerHeader::unmarshal(&mut reader)?;
        if h.content_type == ContentType::ChangeCipherSpec {
            return Ok(r.to_vec());
        }

        if r.len() <= (RECORD_LAYER_HEADER_SIZE + 8) {
            return Err(Error::ErrNotEnoughRoomForNonce);
        }
        let out = &r[RECORD_LAYER_HEADER_SIZE + 8..];
        if out.len() < CRYPTO_GCM_TAG_LENGTH {
            return Err(Error::Other("AES-GCM ciphertext shorter than tag".into()));
        }

        let mut nonce_bytes = [0u8; CRYPTO_GCM_NONCE_LENGTH];
        nonce_bytes[..4].copy_from_slice(&self.remote_write_iv);
        nonce_bytes[4..].copy_from_slice(&r[RECORD_LAYER_HEADER_SIZE..RECORD_LAYER_HEADER_SIZE + 8]);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let additional_data = generate_aead_additional_data(&h, out.len() - CRYPTO_GCM_TAG_LENGTH);

        let mut d = Vec::with_capacity(RECORD_LAYER_HEADER_SIZE + out.len());
        d.extend_from_slice(&r[..RECORD_LAYER_HEADER_SIZE]);
        d.extend_from_slice(out);

        let plain_len = self
            .remote_gcm
            .open_in_place(
                nonce,
                Aad::from(&additional_data),
                &mut d[RECORD_LAYER_HEADER_SIZE..],
            )
            .map_err(|_| Error::Other("AES-GCM decrypt failed".into()))?
            .len();
        d.truncate(RECORD_LAYER_HEADER_SIZE + plain_len);

        Ok(d)
    }
}
