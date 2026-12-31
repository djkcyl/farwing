use byteorder::{BigEndian, ByteOrder};
use bytes::{Bytes, BytesMut};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM, AES_256_GCM};
use util::marshal::*;

use super::{Cipher, Kdf};
use crate::error::{Error, Result};
use crate::key_derivation::*;
use crate::protection_profile::ProtectionProfile;

pub const CIPHER_AEAD_AES_GCM_AUTH_TAG_LEN: usize = 16;

const RTCP_ENCRYPTION_FLAG: u8 = 0x80;

/// AEAD AES-GCM SRTP/SRTCP cipher backed by `ring` (AES-NI / PCLMULQDQ).
pub(crate) struct CipherAeadAesGcm {
    profile: ProtectionProfile,
    srtp_cipher: LessSafeKey,
    srtcp_cipher: LessSafeKey,
    srtp_session_salt: [u8; 12],
    srtcp_session_salt: [u8; 12],
}

impl Cipher for CipherAeadAesGcm {
    fn rtp_auth_tag_len(&self) -> usize {
        self.profile.rtp_auth_tag_len()
    }

    fn rtcp_auth_tag_len(&self) -> usize {
        self.profile.rtcp_auth_tag_len()
    }

    fn aead_auth_tag_len(&self) -> usize {
        self.profile.aead_auth_tag_len()
    }

    fn encrypt_rtp(
        &mut self,
        payload: &[u8],
        header: &rtp::header::Header,
        roc: u32,
    ) -> Result<Bytes> {
        let header_len = header.marshal_size();
        let tag_len = self.aead_auth_tag_len();
        let mut writer = BytesMut::with_capacity(payload.len() + tag_len);
        writer.extend_from_slice(payload);

        let nonce = Nonce::assume_unique_for_key(self.rtp_initialization_vector(header, roc));
        let (aad, plaintext) = writer.split_at_mut(header_len);
        let tag = self
            .srtp_cipher
            .seal_in_place_separate_tag(nonce, Aad::from(&*aad), plaintext)
            .map_err(|_| Error::AesGcm)?;
        writer.extend_from_slice(tag.as_ref());
        Ok(writer.freeze())
    }

    fn decrypt_rtp(
        &mut self,
        ciphertext: &[u8],
        header: &rtp::header::Header,
        roc: u32,
    ) -> Result<Bytes> {
        let tag_len = self.aead_auth_tag_len();
        let payload_offset = header.marshal_size();
        if ciphertext.len() < payload_offset + tag_len {
            return Err(Error::ErrFailedToVerifyAuthTag);
        }

        let nonce = Nonce::assume_unique_for_key(self.rtp_initialization_vector(header, roc));
        let mut writer = BytesMut::with_capacity(ciphertext.len());
        writer.extend_from_slice(ciphertext);

        let (aad, body) = writer.split_at_mut(payload_offset);
        let plain_len = self
            .srtp_cipher
            .open_in_place(nonce, Aad::from(&*aad), body)
            .map_err(|_| Error::AesGcm)?
            .len();
        writer.truncate(payload_offset + plain_len);
        Ok(writer.freeze())
    }

    fn encrypt_rtcp(&mut self, decrypted: &[u8], srtcp_index: usize, ssrc: u32) -> Result<Bytes> {
        let nonce =
            Nonce::assume_unique_for_key(self.rtcp_initialization_vector(srtcp_index, ssrc));
        let aad = self.rtcp_additional_authenticated_data(decrypted, srtcp_index);
        let tag_len = self.aead_auth_tag_len();

        let mut writer = BytesMut::with_capacity(decrypted.len() + tag_len + 4);
        writer.extend_from_slice(decrypted);
        let tag = self
            .srtcp_cipher
            .seal_in_place_separate_tag(nonce, Aad::from(&aad), &mut writer[8..])
            .map_err(|_| Error::AesGcm)?;
        writer.extend_from_slice(tag.as_ref());
        writer.extend_from_slice(&aad[8..]);

        Ok(writer.freeze())
    }

    fn decrypt_rtcp(&mut self, encrypted: &[u8], srtcp_index: usize, ssrc: u32) -> Result<Bytes> {
        if encrypted.len() < self.aead_auth_tag_len() + SRTCP_INDEX_SIZE + 8 {
            return Err(Error::ErrFailedToVerifyAuthTag);
        }

        let nonce =
            Nonce::assume_unique_for_key(self.rtcp_initialization_vector(srtcp_index, ssrc));
        let aad = self.rtcp_additional_authenticated_data(encrypted, srtcp_index);

        let body_end = encrypted.len() - SRTCP_INDEX_SIZE;
        let mut writer = BytesMut::with_capacity(body_end);
        writer.extend_from_slice(&encrypted[..body_end]);
        let plain_len = self
            .srtcp_cipher
            .open_in_place(nonce, Aad::from(&aad), &mut writer[8..])
            .map_err(|_| Error::AesGcm)?
            .len();
        writer.truncate(8 + plain_len);

        Ok(writer.freeze())
    }

    fn get_rtcp_index(&self, input: &[u8]) -> usize {
        let pos = input.len() - 4;
        let val = BigEndian::read_u32(&input[pos..]);

        (val & !((RTCP_ENCRYPTION_FLAG as u32) << 24)) as usize
    }
}

impl CipherAeadAesGcm {
    pub(crate) fn new(
        profile: ProtectionProfile,
        master_key: &[u8],
        master_salt: &[u8],
    ) -> Result<CipherAeadAesGcm> {
        assert_eq!(profile.aead_auth_tag_len(), CIPHER_AEAD_AES_GCM_AUTH_TAG_LEN);
        assert_eq!(profile.salt_len(), master_salt.len());

        let (kdf, alg): (Kdf, &'static ring::aead::Algorithm) = match profile {
            ProtectionProfile::AeadAes128Gcm => (aes_cm_key_derivation, &AES_128_GCM),
            // AES_256_GCM must use AES_256_CM_PRF as per https://datatracker.ietf.org/doc/html/rfc7714#section-11
            ProtectionProfile::AeadAes256Gcm => (aes_256_cm_key_derivation, &AES_256_GCM),
            _ => unreachable!(),
        };

        let srtp_session_key = kdf(
            LABEL_SRTP_ENCRYPTION,
            master_key,
            master_salt,
            0,
            master_key.len(),
        )?;
        let srtp_cipher = LessSafeKey::new(
            UnboundKey::new(alg, &srtp_session_key).map_err(|_| Error::AesGcm)?,
        );

        let srtcp_session_key = kdf(
            LABEL_SRTCP_ENCRYPTION,
            master_key,
            master_salt,
            0,
            master_key.len(),
        )?;
        let srtcp_cipher = LessSafeKey::new(
            UnboundKey::new(alg, &srtcp_session_key).map_err(|_| Error::AesGcm)?,
        );

        let srtp_salt_vec = kdf(
            LABEL_SRTP_SALT,
            master_key,
            master_salt,
            0,
            master_salt.len(),
        )?;
        let srtcp_salt_vec = kdf(
            LABEL_SRTCP_SALT,
            master_key,
            master_salt,
            0,
            master_salt.len(),
        )?;
        let mut srtp_session_salt = [0u8; 12];
        srtp_session_salt.copy_from_slice(&srtp_salt_vec[..12]);
        let mut srtcp_session_salt = [0u8; 12];
        srtcp_session_salt.copy_from_slice(&srtcp_salt_vec[..12]);

        Ok(CipherAeadAesGcm {
            profile,
            srtp_cipher,
            srtcp_cipher,
            srtp_session_salt,
            srtcp_session_salt,
        })
    }

    #[inline]
    pub(crate) fn rtp_initialization_vector(
        &self,
        header: &rtp::header::Header,
        roc: u32,
    ) -> [u8; 12] {
        let mut iv = [0u8; 12];
        BigEndian::write_u32(&mut iv[2..], header.ssrc);
        BigEndian::write_u32(&mut iv[6..], roc);
        BigEndian::write_u16(&mut iv[10..], header.sequence_number);

        for (v, s) in iv.iter_mut().zip(self.srtp_session_salt) {
            *v ^= s;
        }
        iv
    }

    #[inline]
    pub(crate) fn rtcp_initialization_vector(&self, srtcp_index: usize, ssrc: u32) -> [u8; 12] {
        let mut iv = [0u8; 12];
        BigEndian::write_u32(&mut iv[2..], ssrc);
        BigEndian::write_u32(&mut iv[8..], srtcp_index as u32);

        for (v, s) in iv.iter_mut().zip(self.srtcp_session_salt) {
            *v ^= s;
        }
        iv
    }

    #[inline]
    pub(crate) fn rtcp_additional_authenticated_data(
        &self,
        rtcp_packet: &[u8],
        srtcp_index: usize,
    ) -> [u8; 12] {
        let mut aad = [0u8; 12];
        aad[..8].copy_from_slice(&rtcp_packet[..8]);
        BigEndian::write_u32(&mut aad[8..], srtcp_index as u32);
        aad[8] |= RTCP_ENCRYPTION_FLAG;
        aad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aead_aes_gcm_128() {
        let profile = ProtectionProfile::AeadAes128Gcm;
        let master_key = vec![0u8; profile.key_len()];
        let master_salt = vec![0u8; 12];

        let mut cipher = CipherAeadAesGcm::new(profile, &master_key, &master_salt).unwrap();

        let header = rtp::header::Header {
            ssrc: 0x12345678,
            ..Default::default()
        };

        let payload = vec![0u8; 100];
        let encrypted = cipher.encrypt_rtp(&payload, &header, 0).unwrap();

        let decrypted = cipher.decrypt_rtp(&encrypted, &header, 0).unwrap();
        assert_eq!(&decrypted[..], &payload[..]);
    }

    #[test]
    fn test_aead_aes_gcm_256() {
        let profile = ProtectionProfile::AeadAes256Gcm;
        let master_key = vec![0u8; profile.key_len()];
        let master_salt = vec![0u8; 12];

        let mut cipher = CipherAeadAesGcm::new(profile, &master_key, &master_salt).unwrap();

        let header = rtp::header::Header {
            ssrc: 0x12345678,
            ..Default::default()
        };

        let payload = vec![0u8; 100];
        let encrypted = cipher.encrypt_rtp(&payload, &header, 0).unwrap();

        let decrypted = cipher.decrypt_rtp(&encrypted, &header, 0).unwrap();
        assert_eq!(&decrypted[..], &payload[..]);
    }
}
