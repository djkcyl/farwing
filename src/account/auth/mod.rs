//! Protected storage for one profile. Open entries and take the cross-process
//! locks only when accessing a record.

use crate::platform::credentials::{CredentialError, SecretEntry, credential_store_lock};
use anyhow::{Context, Result};

pub use farwing_client_core::account::auth::{LoginSession, NativeIdentity, SessionStore};

#[cfg(feature = "controller")]
mod assist;
#[cfg(feature = "controller")]
pub(crate) use assist::AssistCodeStore;

/// Both records use the same profile-specific service name. Each entry is
/// opened when its owner needs it, independently of changes to the host role.
#[derive(Clone)]
pub(crate) struct CredentialStores {
    service: String,
}

impl CredentialStores {
    pub(crate) fn for_profile() -> Self {
        Self {
            service: crate::product::keyring_service("session"),
        }
    }

    pub(crate) fn identities(&self) -> Result<KeyringIdentityStore> {
        Ok(KeyringIdentityStore {
            entry: self.identity_entry()?,
        })
    }

    pub(crate) fn sessions(&self) -> Result<KeyringSessionStore> {
        Ok(KeyringSessionStore {
            entry: self.session_entry()?,
        })
    }

    pub(crate) fn identity_entry(&self) -> Result<SecretEntry> {
        SecretEntry::new(&self.service, "device-identity")
            .context("native secure credential store is unavailable")
    }

    pub(crate) fn session_entry(&self) -> Result<SecretEntry> {
        SecretEntry::new(&self.service, "account-session")
            .context("native secure credential store is unavailable")
    }
}

pub struct KeyringSessionStore {
    entry: SecretEntry,
}

pub struct KeyringIdentityStore {
    entry: SecretEntry,
}

impl KeyringIdentityStore {
    pub fn load_or_create(&self) -> Result<NativeIdentity> {
        let _lock = credential_store_lock("identity.lock")?;
        self.load_or_create_unlocked()
    }

    /// Verification must never create a replacement identity as a side effect.
    pub(crate) fn load_existing(&self) -> Result<Option<NativeIdentity>> {
        let _lock = credential_store_lock("identity.lock")?;
        match self.entry.get_secret() {
            Ok(bytes) => {
                let identity: NativeIdentity =
                    serde_json::from_slice(&bytes).context("saved native identity is invalid")?;
                identity.validate_schema()?;
                Ok(Some(identity))
            }
            Err(CredentialError::NoEntry) => Ok(None),
            Err(error) => Err(error).context("failed to read native identity"),
        }
    }

    fn load_or_create_unlocked(&self) -> Result<NativeIdentity> {
        match self.entry.get_secret() {
            Ok(bytes) => {
                let identity: NativeIdentity = serde_json::from_slice(&bytes)
                    .context("saved native identity has an invalid shape")?;
                identity.validate_schema()?;
                Ok(identity)
            }
            Err(CredentialError::NoEntry) => {
                let identity = NativeIdentity::generate()?;
                self.save_unlocked(&identity)?;
                Ok(identity)
            }
            Err(error) => Err(error).context("failed to read native identity"),
        }
    }

    fn save_unlocked(&self, identity: &NativeIdentity) -> Result<()> {
        identity.validate_schema()?;
        let bytes = serde_json::to_vec(identity).context("failed to serialize native identity")?;
        self.entry
            .set_secret(&bytes)
            .context("failed to save native identity")
    }
}

impl farwing_client_core::account::registration::IdentityStore for KeyringIdentityStore {
    fn load_or_create(&self) -> Result<NativeIdentity> {
        KeyringIdentityStore::load_or_create(self)
    }

    fn replace_if_matches(
        &self,
        expected: &NativeIdentity,
        updated: &NativeIdentity,
    ) -> Result<bool> {
        let _lock = credential_store_lock("identity.lock")?;
        if self.load_or_create_unlocked()? != *expected {
            return Ok(false);
        }
        self.save_unlocked(updated)?;
        Ok(true)
    }
}

impl KeyringSessionStore {
    fn save_session_unlocked(&self, session: &LoginSession) -> Result<()> {
        session.validate_schema()?;
        let bytes = serde_json::to_vec(session).context("failed to serialize login session")?;
        self.entry
            .set_secret(&bytes)
            .context("failed to save login session in native secure credential store")
    }

    fn load_unlocked(&self) -> Result<Option<LoginSession>> {
        let bytes = match self.entry.get_secret() {
            Ok(bytes) => bytes,
            Err(CredentialError::NoEntry) => return Ok(None),
            Err(error) => {
                return Err(error).context("failed to read native secure credential store");
            }
        };
        let session: LoginSession =
            serde_json::from_slice(&bytes).context("saved login session is not valid JSON")?;
        session.validate_schema()?;
        Ok(Some(session))
    }

    fn clear_unlocked(&self) -> Result<()> {
        match self.entry.delete_credential() {
            Ok(()) | Err(CredentialError::NoEntry) => Ok(()),
            Err(error) => {
                Err(error).context("failed to clear login session from secure credential store")
            }
        }
    }
}

fn session_store_lock() -> Result<std::fs::File> {
    credential_store_lock("session.lock")
}

impl SessionStore for KeyringSessionStore {
    fn load(&self) -> Result<Option<LoginSession>> {
        let _lock = session_store_lock()?;
        self.load_unlocked()
    }

    fn save(&self, session: &LoginSession) -> Result<()> {
        let _lock = session_store_lock()?;
        self.save_session_unlocked(session)
    }

    fn clear(&self) -> Result<()> {
        let _lock = session_store_lock()?;
        self.clear_unlocked()
    }

    /// An old room/API completion must not erase a newer QR login. The lock
    /// serializes compare/delete with save across GUI and CLI processes; it
    /// contains no credentials and is never held across a network await.
    fn clear_if_matches(&self, expected: &LoginSession) -> Result<bool> {
        let _lock = session_store_lock()?;
        if self.load_unlocked()?.is_some_and(|current| current.same_login(expected)) {
            self.clear_unlocked()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn save_if_matches(
        &self,
        expected: Option<&LoginSession>,
        next: &LoginSession,
    ) -> Result<bool> {
        let _lock = session_store_lock()?;
        let current = self.load_unlocked()?;
        let matches = match (current.as_ref(), expected) {
            (None, None) => true,
            (Some(current), Some(expected)) => current.same_login(expected),
            _ => false,
        };
        if !matches {
            return Ok(false);
        }
        self.save_session_unlocked(next)?;
        Ok(true)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::platform::linux::device_profile::DeviceProfile;

    #[test]
    fn linux_registration_describes_a_controller_only_device() {
        let profile = DeviceProfile {
            name: "desk.example".to_owned(),
            os: "Test distribution · Linux 6.12".to_owned(),
        };
        let mut identity = NativeIdentity::generate().unwrap();
        // A stored preference cannot publish hosting permissions on a controller-only build.
        identity.set_policy(DevicePolicy {
            control: true,
            files: true,
            assist: true,
            ..DevicePolicy::default()
        });

        let request = identity.device_init_request(&profile).unwrap();
        assert_eq!(request.name, "desk.example");
        assert_eq!(request.os, "Test distribution · Linux 6.12");
        assert_eq!(
            request.installation_id,
            identity.client_identity().unwrap().client_id
        );
        assert_eq!(request.platform, farwing_protocol::Platform::Linux);
        assert!(request.hardware.is_none());
        assert!(request.capabilities.is_empty());
        assert!(!request.policy.control && !request.policy.files && !request.policy.assist);
    }
}
