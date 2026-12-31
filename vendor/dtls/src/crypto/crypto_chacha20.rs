use std::io::Cursor;
use std::sync::Arc;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

use super::*;
use crate::content::*;
use crate::error::*;
use crate::record_layer::record_layer_header::*;

const CRYPTO_CHACHA20_TAG_LENGTH: usize = 16;
const CRYPTO_CHACHA20_NONCE_LENGTH: usize = 12;

#[derive(Clone)]
pub struct CryptoChaCha20 {
    local_cc: Arc<LessSafeKey>,
    remote_cc: Arc<LessSafeKey>,
    local_write_iv: [u8; CRYPTO_CHACHA20_NONCE_LENGTH],
    remote_write_iv: [u8; CRYPTO_CHACHA20_NONCE_LENGTH],
}

fn noncegen(nonce: &mut [u8; CRYPTO_CHACHA20_NONCE_LENGTH], epoch: u16, seqnum: u64) {
    let epoch: u64 = epoch.into();
    let seqnum = (seqnum & 0xFFFFFFFFFFFF) | (epoch << 48);
    let bytes = seqnum.to_be_bytes();
    for i in 0..8 {
        nonce[i + 4] ^= bytes[i];
    }
}

impl CryptoChaCha20 {
    pub fn new(
        local_key: &[u8],
        local_write_iv: &[u8],
        remote_key: &[u8],
        remote_write_iv: &[u8],
    ) -> Self {
        let local_cc = Arc::new(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, local_key)
                .expect("valid ChaCha20-Poly1305 local key"),
        ));
        let remote_cc = Arc::new(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, remote_key)
                .expect("valid ChaCha20-Poly1305 remote key"),
        ));
        let mut l_iv = [0u8; CRYPTO_CHACHA20_NONCE_LENGTH];
        l_iv.copy_from_slice(&local_write_iv[..CRYPTO_CHACHA20_NONCE_LENGTH]);
        let mut r_iv = [0u8; CRYPTO_CHACHA20_NONCE_LENGTH];
        r_iv.copy_from_slice(&remote_write_iv[..CRYPTO_CHACHA20_NONCE_LENGTH]);

        CryptoChaCha20 {
            local_cc,
            remote_cc,
            local_write_iv: l_iv,
            remote_write_iv: r_iv,
        }
    }

    pub fn encrypt(&self, pkt_rlh: &RecordLayerHeader, raw: &[u8]) -> Result<Vec<u8>> {
        let payload = &raw[RECORD_LAYER_HEADER_SIZE..];
        let header = &raw[..RECORD_LAYER_HEADER_SIZE];

        let mut nonce_bytes = self.local_write_iv;
        noncegen(&mut nonce_bytes, pkt_rlh.epoch, pkt_rlh.sequence_number);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let additional_data = generate_aead_additional_data(pkt_rlh, payload.len());

        let mut r =
            Vec::with_capacity(RECORD_LAYER_HEADER_SIZE + payload.len() + CRYPTO_CHACHA20_TAG_LENGTH);
        r.extend_from_slice(header);
        r.extend_from_slice(payload);

        let tag = self
            .local_cc
            .seal_in_place_separate_tag(
                nonce,
                Aad::from(&additional_data),
                &mut r[RECORD_LAYER_HEADER_SIZE..],
            )
            .map_err(|_| Error::Other("ChaCha20-Poly1305 encrypt failed".into()))?;
        r.extend_from_slice(tag.as_ref());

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

        let out = &r[RECORD_LAYER_HEADER_SIZE..];
        if out.len() < CRYPTO_CHACHA20_TAG_LENGTH {
            return Err(Error::Other(
                "ChaCha20-Poly1305 ciphertext shorter than tag".into(),
            ));
        }

        let mut nonce_bytes = self.remote_write_iv;
        noncegen(&mut nonce_bytes, h.epoch, h.sequence_number);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);

        let additional_data =
            generate_aead_additional_data(&h, out.len() - CRYPTO_CHACHA20_TAG_LENGTH);

        let mut d = Vec::with_capacity(RECORD_LAYER_HEADER_SIZE + out.len());
        d.extend_from_slice(&r[..RECORD_LAYER_HEADER_SIZE]);
        d.extend_from_slice(out);

        let plain_len = self
            .remote_cc
            .open_in_place(
                nonce,
                Aad::from(&additional_data),
                &mut d[RECORD_LAYER_HEADER_SIZE..],
            )
            .map_err(|_| Error::Other("ChaCha20-Poly1305 decrypt failed".into()))?
            .len();
        d.truncate(RECORD_LAYER_HEADER_SIZE + plain_len);

        Ok(d)
    }
}
