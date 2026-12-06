//! The account copy the Linux login-screen service hosts with.
//!
//! Windows moves these records into one machine vault both the service and the
//! user's GUI read. On Linux the GUI keeps its own records in the user's
//! keyring, which stays locked until that user signs in, so the service keeps a
//! copy of its own: the owner's GUI sends it [`collect`] before it goes online
//! and when it stops, and the service [`store`]s it in its state directory. The
//! token is not rotated, so the two copies never invalidate each other.
use super::{
    IDENTITY_ACCOUNT, KeyringIdentityStore, KeyringSessionStore, SERVICE, SESSION_ACCOUNT,
    SecretEntry, SessionStore, generation,
};
use crate::platform::host_service::vault;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// Each record is `(vault key, bytes)`; the key is `vault::key(service, account)`.
#[derive(Serialize, Deserialize, Default, Clone)]
pub(crate) struct Records {
    pub identity: Option<(String, Vec<u8>)>,
    pub session: Option<(String, Vec<u8>)>,
    pub generation: Option<(String, Vec<u8>)>,
    /// This device's controlled-device settings; [`store`] narrows them to what
    /// the login screen offers.
    pub settings: Option<(String, Vec<u8>)>,
}

fn entry(service: &str, account: &str) -> Result<Option<(String, Vec<u8>)>> {
    Ok(SecretEntry::new(service, account)?
        .portable()?
        .map(|bytes| (vault::key(service, account), bytes)))
}

/// This user's records, read from the keyring; `None` while nobody is signed in.
pub(crate) fn collect() -> Result<Option<Records>> {
    let Some(session) = KeyringSessionStore::new()?.load()? else {
        return Ok(None);
    };
    let identity = KeyringIdentityStore::new()?
        .load_existing()?
        .context("尚未建立本机身份")?;
    let device = identity.client_identity()?.device_id;
    let (service, account) = crate::features::host::settings_entry(session.user_id(), &device)?;
    Ok(Some(Records {
        identity: entry(SERVICE, IDENTITY_ACCOUNT)?,
        session: entry(SERVICE, SESSION_ACCOUNT)?,
        generation: entry(SERVICE, generation::ACCOUNT)?,
        settings: entry(&service, &account)?,
    }))
}

/// The keys the service last stored, so a replacement or [`store`]`(None)`
/// also removes a settings record left by a previous account.
const MANIFEST: &str = "records.json";

fn valid_key(key: &str) -> bool {
    key.strip_suffix(".secret").is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// In the service: replace the stored copy, or clear it with `None`.
pub(crate) fn store(records: Option<Records>) -> Result<()> {
    ensure!(vault::applies()?, "只有登录界面被控服务能保存账号副本");
    let manifest = vault::root()?.join(MANIFEST);
    let previous: Vec<String> = match std::fs::read(&manifest) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).context("无法读取账号副本清单"),
    };
    let mut written = Vec::new();
    if let Some(records) = records {
        // Without a session and identity the service has nothing to host with.
        ensure!(
            records.identity.is_some() && records.session.is_some(),
            "账号记录不完整"
        );
        let settings = records
            .settings
            .map(|(key, bytes)| -> Result<_> {
                Ok((key, crate::features::host::login_screen_settings(&bytes)?))
            })
            .transpose()?;
        for (key, bytes) in [
            records.identity,
            records.session,
            records.generation,
            settings,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(valid_key(&key), "账号记录的键无效");
            vault::write(&key, Some(&bytes))?;
            written.push(key);
        }
    }
    for key in previous {
        if valid_key(&key) && !written.contains(&key) {
            vault::write(&key, None)?;
        }
    }
    if written.is_empty() {
        match std::fs::remove_file(&manifest) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).context("无法删除账号副本清单");
            }
            _ => (),
        }
    } else {
        std::fs::write(&manifest, serde_json::to_vec(&written)?).context("无法写入账号副本清单")?;
    }
    Ok(())
}

/// In the service: whether a stored account can be hosted. Never creates an
/// identity: a service that made one up would register a second device.
pub(crate) fn present() -> Result<bool> {
    ensure!(vault::applies()?, "只有登录界面被控服务能读取账号副本");
    Ok(KeyringSessionStore::new()?.load()?.is_some()
        && KeyringIdentityStore::new()?.load_existing()?.is_some())
}

#[cfg(test)]
mod tests {
    use super::valid_key;

    #[test]
    fn only_vault_keys_name_files() {
        assert!(valid_key(&crate::platform::host_service::vault::key(
            "com.openuuyc.session",
            "default-nrd-login"
        )));
        assert!(!valid_key("../../etc/passwd"));
        assert!(!valid_key(&format!("{}.secret", "A".repeat(64))));
        assert!(!valid_key(&format!("{}.secret/x", "a".repeat(64))));
        assert!(!valid_key("abc.secret"));
    }
}
