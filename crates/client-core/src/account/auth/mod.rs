//! Persistent account authorization and stable installation identity.
//!
//! The platform keeps the records in protected storage. Record formats and
//! compare-and-update semantics stay with their owners.

use std::fmt;

use crate::account::api::{ClientIdentity, DeviceInitRequest, DevicePolicy};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SESSION_SCHEMA: u8 = 1;
/// v2: Ed25519 device key instead of a server-issued device token.
const IDENTITY_SCHEMA: u8 = 2;

/// A logged-in account on one Farwing Server.
#[derive(Clone, Serialize, Deserialize)]
pub struct LoginSession {
    schema: u8,
    /// Server key (`ServerConfig::key`) that issued the token.
    server: String,
    token: String,
    user_id: String,
    #[serde(default)]
    username: String,
    nickname: String,
}

impl LoginSession {
    pub fn new(
        server: impl Into<String>,
        token: impl Into<String>,
        user_id: impl Into<String>,
        username: impl Into<String>,
        nickname: impl Into<String>,
    ) -> Result<Self> {
        let session = Self {
            schema: SESSION_SCHEMA,
            server: server.into(),
            token: token.into(),
            user_id: user_id.into(),
            username: username.into(),
            nickname: nickname.into(),
        };
        session.validate_schema()?;
        Ok(session)
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn same_login(&self, other: &Self) -> bool {
        self.user_id == other.user_id && self.token == other.token
    }

    pub fn generation(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(format!("{}\0{}", self.user_id, self.token))
        )
    }
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn nickname(&self) -> &str {
        &self.nickname
    }

    pub fn validate_schema(&self) -> Result<()> {
        if self.schema != SESSION_SCHEMA {
            bail!("unsupported saved login-session schema: {}", self.schema);
        }
        if self.token.is_empty() || self.user_id.is_empty() || self.server.is_empty() {
            bail!("saved login session is incomplete");
        }
        Ok(())
    }
}

impl fmt::Debug for LoginSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginSession")
            .field("schema", &self.schema)
            .field("token", &"***REDACTED***")
            .field("user_id", &"***REDACTED***")
            .field("nickname", &"***REDACTED***")
            .finish()
    }
}

pub trait SessionStore {
    fn load(&self) -> Result<Option<LoginSession>>;
    fn save(&self, session: &LoginSession) -> Result<()>;
    fn clear(&self) -> Result<()>;
    /// Compare and update in one transaction with respect to other logins.
    fn clear_if_matches(&self, expected: &LoginSession) -> Result<bool>;
    fn save_if_matches(&self, expected: Option<&LoginSession>, next: &LoginSession)
    -> Result<bool>;
}

/// This installation's identity and its registration on a Farwing Server.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeIdentity {
    schema: u8,
    /// Installation ID (UUID). Random per profile; never derived from hardware.
    client_id: String,
    /// base64url seed of the installation's Ed25519 device key.
    key: String,
    /// Server key of the registration, empty when unregistered.
    #[serde(default)]
    server: String,
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    name: Option<String>,
    /// What the owner allows, as last published to the server.
    #[serde(default = "default_policy")]
    policy: DevicePolicy,
}

/// Own devices accept control by default (`docs/improvement-proposals.md` §7 #12).
fn default_policy() -> DevicePolicy {
    DevicePolicy {
        control: true,
        ..DevicePolicy::default()
    }
}

impl NativeIdentity {
    pub fn generate() -> Result<Self> {
        let key = farwing_protocol::crypto::DeviceKey::generate();
        Ok(Self {
            schema: IDENTITY_SCHEMA,
            client_id: Uuid::new_v4().to_string(),
            key: farwing_protocol::crypto::b64(&key.seed()),
            server: String::new(),
            device_id: String::new(),
            name: None,
            policy: default_policy(),
        })
    }

    fn key_seed(&self) -> Result<[u8; 32]> {
        farwing_protocol::crypto::unb64(&self.key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .context("saved device key is invalid")
    }

    pub fn client_identity(&self) -> Result<ClientIdentity> {
        self.validate_schema()?;
        ClientIdentity::new(&self.client_id, &self.device_id, &self.key_seed()?)
    }

    /// Server key this installation is registered with (empty if none).
    pub(crate) fn server(&self) -> &str {
        &self.server
    }

    /// Whether the registration belongs to `server_key`.
    pub(crate) fn registered_for(&self, server_key: &str) -> bool {
        !self.device_id.is_empty() && self.server == server_key
    }

    /// Forget the server registration, keeping the installation ID, the
    /// device key and local settings (a different server, or a registration
    /// the server no longer knows).
    pub(crate) fn clear_registration(&mut self) {
        self.server.clear();
        self.device_id.clear();
    }

    pub fn policy(&self) -> DevicePolicy {
        self.policy
    }
    pub(crate) fn set_policy(&mut self, value: DevicePolicy) {
        self.policy = value;
    }
    pub(crate) fn same_registration_settings(&self, other: &Self) -> bool {
        self.name == other.name && self.policy == other.policy
    }

    pub(crate) fn set_device_name(&mut self, value: String) {
        self.name = Some(value);
    }

    /// The name the user gave this device, if any.
    pub fn device_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|name| !name.trim().is_empty())
    }

    pub fn suggested_name(&self) -> String {
        short_device_name(&self.client_id)
    }

    pub(crate) fn device_init_request(
        &self,
        profile: crate::account::DeviceProfile,
        supports_host: bool,
    ) -> Result<DeviceInitRequest> {
        self.validate_schema()?;
        let (capabilities, policy) = if supports_host {
            (
                crate::account::feature_ability::host_capabilities(),
                self.policy,
            )
        } else {
            // The default device policy allows files. Leave the saved policy intact.
            let policy = DevicePolicy {
                files: false,
                ..DevicePolicy::default()
            };
            (Vec::new(), policy)
        };
        Ok(DeviceInitRequest {
            installation_id: self.client_id.clone(),
            name: self.name.clone().unwrap_or(profile.name),
            platform: profile.platform,
            os: profile.os,
            version: crate::product::version().to_owned(),
            capabilities,
            policy,
            hardware: profile.hardware,
            // Filled and signed by `ServerApi::init_device`.
            public_key: String::new(),
            timestamp: 0,
            proof: String::new(),
        })
    }

    /// Record a successful registration.
    pub(crate) fn complete_registration(
        &mut self,
        server_key: &str,
        device_id: impl Into<String>,
    ) -> Result<()> {
        let device_id = device_id.into();
        if !farwing_protocol::ids::is_device_id(&device_id) {
            bail!("device initialization returned an invalid device_id");
        }
        self.device_id = device_id;
        self.server = server_key.to_owned();
        self.validate_schema()
    }

    pub fn validate_schema(&self) -> Result<()> {
        if self.schema != IDENTITY_SCHEMA {
            bail!("{}", crate::i18n::t().session.registration_record_outdated);
        }
        Uuid::parse_str(&self.client_id).context("saved installation id is not a UUID")?;
        self.key_seed()?;
        if !self.device_id.is_empty() {
            anyhow::ensure!(
                farwing_protocol::ids::is_device_id(&self.device_id),
                "saved device_id has an invalid format"
            );
            anyhow::ensure!(
                !self.server.is_empty(),
                "saved device registration is incomplete"
            );
        }
        Ok(())
    }
}

fn short_device_name(identity: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(identity.as_bytes());
    // Stable installation identity; unrelated to account, MAC or build hash.
    format!(
        "FW-{:02X}{:02X}{:02X}{:02X}",
        hash[0], hash[1], hash[2], hash[3]
    )
}

impl fmt::Debug for NativeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeIdentity")
            .field("schema", &self.schema)
            .field("client_id", &"***REDACTED***")
            .field("registered", &!self.device_id.is_empty())
            .field("name", &"***REDACTED***")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::DeviceProfile;
    use crate::account::feature_ability::{Feature, FeaturePolicy};

    #[test]
    fn a_replaced_login_does_not_match_an_old_session() -> Result<()> {
        let saved = LoginSession::new("test", "first", "a", "alice", "Alice")?;
        let renamed = LoginSession::new("test", "first", "a", "alice", "A")?;
        let replaced = LoginSession::new("test", "second", "a", "alice", "Alice")?;
        let other = LoginSession::new("test", "first", "b", "bob", "Bob")?;
        assert!(saved.same_login(&renamed));
        assert!(!saved.same_login(&replaced));
        assert!(!saved.same_login(&other));
        Ok(())
    }

    #[test]
    fn controller_registration_preserves_saved_host_settings_and_direct_access() {
        let mut identity = NativeIdentity::generate().unwrap();
        let saved = DevicePolicy {
            control: true,
            files: true,
            ports: true,
            power: true,
            wol: true,
            assist: true,
            camera: true,
            listen: true,
            max_participants: 2,
        };
        identity.set_policy(saved);
        let profile = DeviceProfile {
            platform: crate::product::platform(),
            name: "Desktop".into(),
            os: "Test OS".into(),
            hardware: None,
        };
        let controller = identity
            .device_init_request(profile.clone(), false)
            .unwrap();
        assert!(controller.capabilities.is_empty());
        let policy = serde_json::to_value(controller.policy).unwrap();
        for permission in [
            "control", "files", "ports", "power", "wol", "assist", "camera", "listen",
        ] {
            assert_eq!(policy[permission], false, "{permission}");
        }
        assert_eq!(controller.name, "Desktop");
        assert!(controller.hardware.is_none());
        assert!(FeaturePolicy::direct().supports(Feature::Host));
        assert!(FeaturePolicy::direct().supports(Feature::Files));

        identity.set_device_name("Office".into());
        let host = identity.device_init_request(profile, true).unwrap();
        assert_eq!(host.policy, saved);
        assert!(
            host.capabilities
                .iter()
                .any(|c| c == farwing_protocol::capability::HOST)
        );
        assert_eq!(host.name, "Office");
        assert_eq!(host.os, "Test OS");
        assert_eq!(host.platform, crate::product::platform());
        assert_eq!(host.version, crate::product::version());
    }
}
