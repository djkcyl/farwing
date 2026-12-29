//! Protect this profile's message cache using the interactive user's DPAPI key.
#[cfg(any(feature = "desktop", test))]
pub(crate) use farwing_client_core::features::chat::cache::Cache;

#[cfg(windows)]
pub(super) fn protect(bytes: &[u8], encrypt: bool) -> anyhow::Result<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `bytes` for the call; `output` is allocated
    // by the system and freed below after copying.
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(result)
    }
}

#[cfg(not(windows))]
pub(super) fn protect(_: &[u8], _: bool) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("no local protection on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_client_core::features::chat::cache::PER_CHANNEL;
    use farwing_protocol::chat::{Id, Message};

    #[test]
    fn messages_survive_a_round_trip_and_are_not_plain() {
        let dir = std::env::temp_dir().join(format!("farwing-chat-cache-{}", std::process::id()));
        let cache = Cache::new(&dir, "https://example", "u", protect);
        let messages: Vec<Message> = (1..=250)
            .map(|i| Message {
                id: Id(i),
                content: format!("secret {i}"),
                ..Default::default()
            })
            .collect();
        cache.store(Id(7), &messages);
        let back = cache.load(Id(7)).unwrap();
        assert_eq!(back.len(), PER_CHANNEL);
        assert_eq!(back[0].id, Id(51));
        let raw = std::fs::read(cache.file(Id(7))).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("secret"));
        Cache::clear_all(&dir);
        assert!(cache.load(Id(7)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
