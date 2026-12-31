//! UU 1A88DE/1A8BE6/1A8EA6: integrity is checked against original wire
//! offsets, not the normalized attribute lengths of the typed parser.
use ring::hmac;
use stun::{
    attributes::{AttrType, ATTR_MESSAGE_INTEGRITY},
    message::Message,
};

pub const GOOG_INTEGRITY_32: AttrType = AttrType(0xC060);

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

pub fn verify(message: &Message, key: &[u8]) -> bool {
    let (typ, size) = if message.contains(ATTR_MESSAGE_INTEGRITY) {
        (ATTR_MESSAGE_INTEGRITY, 20)
    } else if message.contains(GOOG_INTEGRITY_32) {
        (GOOG_INTEGRITY_32, 4)
    } else {
        return false;
    };
    let raw = &message.raw;
    if raw.len() < 24
        || raw.len() % 4 != 0
        || usize::from(u16::from_be_bytes([raw[2], raw[3]])) + 20 != raw.len()
    {
        return false;
    }
    let mut cursor = 20;
    while let Some(header) = raw.get(cursor..cursor + 4) {
        let attribute = u16::from_be_bytes([header[0], header[1]]);
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let end = cursor + 4 + length;
        if attribute == typ.0 {
            if length != size || end > raw.len() {
                return false;
            }
            let mut prefix = raw[..cursor].to_vec();
            prefix[2..4].copy_from_slice(&((end - 20) as u16).to_be_bytes());
            let mac_key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
            let tag = hmac::sign(&mac_key, &prefix);
            return ct_eq(&tag.as_ref()[..size], &raw[cursor + 4..end]);
        }
        cursor = end + (4 - length % 4) % 4;
    }
    false
}

pub fn append_goog_integrity(raw: &mut Vec<u8>, key: &[u8]) {
    // Callers construct a complete 20-byte header plus aligned attributes.
    let length = raw.len() + 8 - 20;
    raw[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    let mac_key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
    let tag = hmac::sign(&mac_key, raw);
    raw.extend_from_slice(&[0xc0, 0x60, 0, 4]);
    raw.extend_from_slice(&tag.as_ref()[..4]);
}
