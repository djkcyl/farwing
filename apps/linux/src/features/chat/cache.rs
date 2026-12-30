//! A dedicated Secret Service key per profile, shared by its chat channels.
use crate::platform::credentials::{CredentialError, UserEntry, credential_store_lock};
use crate::product;
use anyhow::{Context, Result, anyhow};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, AeadInPlace, OsRng, Payload, rand_core::RngCore},
};
use farwing_client_core::features::chat::cache::Cache;
use std::path::Path;
use zeroize::Zeroizing;

pub(super) fn open(server: &str, user: &str) -> Result<Cache> {
    let dir = product::local_data_dir()?;
    let _lock = credential_store_lock("chat-cache.lock")?;
    let entry = UserEntry::new(&product::keyring_service("chat"), "history-key")?;
    open_with_entry(&dir, server, user, &entry)
}

pub(crate) fn clear() {
    if let Ok(dir) = product::local_data_dir() {
        Cache::clear_all(&dir);
    }
}

fn open_with_entry(dir: &Path, server: &str, user: &str, entry: &UserEntry) -> Result<Cache> {
    let key = match entry.get_secret() {
        Ok(key) => Zeroizing::new(key),
        Err(CredentialError::NoEntry) => {
            let mut key = Zeroizing::new(vec![0; 32]);
            OsRng
                .try_fill_bytes(&mut key)
                .map_err(|_| anyhow!("chat key generation failed"))?;
            entry.set_secret(&key)?;
            key
        }
        Err(error) => return Err(error.into()),
    };
    let cipher =
        XChaCha20Poly1305::new_from_slice(&key).map_err(|_| anyhow!("invalid chat key"))?;
    let scope = serde_json::to_string(&(server, user))?;
    Ok(Cache::with_channel_protection(
        dir,
        server,
        user,
        move |record, bytes, encrypt| {
            let scope = format!("{scope}:{record}");
            protect(&cipher, scope.as_bytes(), bytes, encrypt)
        },
    ))
}

// On disk: ciphertext, authentication tag and a fresh 24-byte XChaCha nonce.
fn protect(cipher: &XChaCha20Poly1305, aad: &[u8], bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    if encrypt {
        let mut nonce = XNonce::default();
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| anyhow!("chat nonce generation failed"))?;
        let mut sealed = Vec::with_capacity(bytes.len() + 16 + nonce.len());
        sealed.extend_from_slice(bytes);
        cipher.encrypt_in_place(&nonce, aad, &mut sealed)?;
        sealed.extend_from_slice(&nonce);
        Ok(sealed)
    } else {
        let (msg, nonce) = bytes
            .split_last_chunk::<24>()
            .context("missing chat nonce")?;
        Ok(cipher.decrypt(nonce.into(), Payload { msg, aad })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_protocol::chat::{Id, Message};
    use keyring_core::{api::CredentialStoreApi, mock};
    use std::fs;

    fn entry(store: &mock::Store, service: &str) -> UserEntry {
        UserEntry {
            inner: store.build(service, "history-key", None).unwrap(),
        }
    }

    #[test]
    fn history_reopens_only_in_its_original_scope_and_rejects_corruption() {
        let dir = std::env::temp_dir().join(format!("farwing-chat-{}", uuid::Uuid::new_v4()));
        let store = mock::Store::new().unwrap();
        let open = |profile: &str, server: &str, user: &str| {
            open_with_entry(&dir.join(profile), server, user, &entry(&store, profile)).unwrap()
        };
        let channel = Id(7);
        let messages = [Message {
            channel_id: channel,
            content: "private chat message".into(),
            ..Default::default()
        }];
        let cache = open("home", "https://one", "alice");
        cache.store(channel, &messages);
        let path = cache.file(channel);
        let first = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&first).contains("private chat message"));
        drop(cache);

        let reopened = open("home", "https://one", "alice");
        assert_eq!(reopened.load(channel).unwrap(), messages);
        reopened.store(channel, &messages);
        let mut sealed = fs::read(&path).unwrap();
        assert_ne!(sealed, first);
        for (other, id) in [
            (open("home", "https://one", "bob"), channel),
            (open("home", "https://two", "alice"), channel),
            (open("work", "https://one", "alice"), channel),
            (reopened.clone(), Id(8)),
        ] {
            let target = other.file(id);
            assert_ne!(path, target);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(&path, &target).unwrap();
            assert!(other.load(id).is_none());
        }
        sealed[0] ^= 1;
        fs::write(&path, &sealed).unwrap();
        assert!(reopened.load(channel).is_none());
        fs::write(&path, &sealed[..10]).unwrap();
        assert!(reopened.load(channel).is_none());

        reopened.store(channel, &messages);
        assert_eq!(reopened.load(channel).unwrap(), messages);
        entry(&store, "home").delete_credential().unwrap();
        let fresh = open("home", "https://one", "alice");
        assert!(fresh.load(channel).is_none());
        fresh.store(channel, &messages);
        assert_eq!(fresh.load(channel).unwrap(), messages);
        Cache::clear_all(&dir.join("home"));
        assert!(!path.exists());
        assert!(open("work", "https://one", "alice").file(channel).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unavailable_or_invalid_secret_never_gets_replaced() {
        let dir = std::env::temp_dir().join(format!("farwing-chat-{}", uuid::Uuid::new_v4()));
        let store = mock::Store::new().unwrap();
        let entry = entry(&store, "test");
        let open = || open_with_entry(&dir, "https://one", "alice", &entry);
        entry.set_secret(&[7; 32]).unwrap();
        let credential: &mock::Cred = entry.inner.as_any().downcast_ref().unwrap();
        credential.set_error(CredentialError::NoDefaultStore);
        assert!(open().is_err());
        assert_eq!(entry.get_secret().unwrap(), [7; 32]);

        entry.set_secret(b"invalid key").unwrap();
        assert!(open().is_err());
        assert_eq!(entry.get_secret().unwrap(), b"invalid key");
        assert!(!dir.exists());
    }
}
