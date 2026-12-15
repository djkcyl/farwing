//! Persistent controlled-device settings, isolated by account and registered device.
use crate::i18n::t;
use crate::platform::credentials::{CredentialError, SecretEntry as Entry, host_settings_path};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(crate) use farwing_client_core::features::host::settings::{CameraSettings, HostSettings};

/// The owner's settings in a file (`host/<account>/<device>.json` in the
/// profile, or under the machine's vault directory for the background host),
/// the access code in the credential store.
#[derive(Clone)]
pub(crate) struct Store {
    pub(crate) code: Arc<Entry>,
    /// The file's name relative to the settings directory.
    pub(crate) name: String,
    guest: bool,
}

/// The access-code record in the credential store.
#[derive(Serialize, Deserialize)]
struct Code {
    schema: u8,
    assistance: super::assist::Settings,
}

impl Store {
    pub fn guest(installation: &str) -> Result<Self> {
        uuid::Uuid::parse_str(installation).map_err(|_| anyhow::anyhow!(t().features.host_installation_invalid))?;
        Ok(Self {
            code: Arc::new(
                Entry::new(&crate::product::keyring_service("host.guest"), installation)
                    .map_err(|_| anyhow::anyhow!(t().features.host_guest_settings_unavailable))?,
            ),
            name: format!("guest/{installation}.json"),
            guest: true,
        })
    }
    pub fn new(account: &str, device: &str) -> Result<Self> {
        ensure!(!account.is_empty(), "{}", t().features.host_settings_no_account);
        crate::account::api::validate_device_id(device)?;
        let account = format!("{:x}", Sha256::digest(account.as_bytes()));
        let service = crate::product::keyring_service(&format!("host.{account}"));
        Ok(Self {
            code: Arc::new(
                Entry::new(&service, device).map_err(|_| anyhow::anyhow!(t().features.host_settings_unavailable))?,
            ),
            name: format!("{account}/{device}.json"),
            guest: false,
        })
    }
    pub fn load(&self) -> Result<(HostSettings, super::assist::Settings)> {
        let settings = match crate::storage::read::<HostSettings>(&host_settings_path(&self.name)?) {
            Ok(Some(settings)) => settings.restored()?,
            Ok(None) => HostSettings::initial(self.guest),
            Err(_) => bail!("{}", t().features.host_settings_invalid),
        };
        let assistance = match self.code.get_secret() {
            Ok(bytes) => {
                let code: Code = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow::anyhow!(t().features.host_settings_invalid))?;
                ensure!(code.schema == 1, "{}", t().features.host_settings_unsupported);
                code.assistance.validate()?;
                code.assistance
            }
            Err(CredentialError::NoEntry) => Default::default(),
            Err(_) => bail!("{}", t().features.host_settings_read_failed),
        };
        Ok((settings, assistance))
    }
    pub fn save(&self, settings: HostSettings, assistance: super::assist::Settings) -> Result<()> {
        settings.validate()?;
        assistance.validate()?;
        crate::storage::write(&host_settings_path(&self.name)?, &settings)
            .map_err(|_| anyhow::anyhow!(t().features.host_settings_save_failed))?;
        self.code
            .set_secret(&serde_json::to_vec(&Code { schema: 1, assistance })?)
            .map_err(|_| anyhow::anyhow!(t().features.host_settings_save_failed))
    }
}
