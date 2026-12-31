//! Shared account records in portable and explicitly installed modes.
use crate::platform::credentials::{Entry, Error};
use crate::platform::host_service::vault;

pub(crate) struct SecretEntry {
    /// The user's keyring record. The Linux login-screen service has no
    /// session bus to reach a keyring, and reads only its vault, so it has none.
    local: Option<Entry>,
    key: String,
}
fn failure(error: anyhow::Error) -> Error {
    Error::PlatformFailure(Box::new(std::io::Error::other(error.to_string())))
}
impl SecretEntry {
    pub fn new(service: &str, account: &str) -> Result<Self, Error> {
        let keyring = !cfg!(target_os = "linux") || !vault::applies().map_err(failure)?;
        Ok(Self {
            local: keyring.then(|| Entry::new(service, account)).transpose()?,
            key: vault::key(service, account),
        })
    }
    fn local(&self) -> Result<&Entry, Error> {
        self.local
            .as_ref()
            .ok_or_else(|| failure(anyhow::anyhow!("no local credential store")))
    }
    pub fn get_secret(&self) -> Result<Vec<u8>, Error> {
        if vault::applies().map_err(failure)? {
            vault::read(&self.key)
                .map_err(failure)?
                .ok_or(Error::NoEntry)
        } else {
            self.local()?.get_secret()
        }
    }
    pub fn set_secret(&self, bytes: &[u8]) -> Result<(), Error> {
        if vault::applies().map_err(failure)? {
            vault::write(&self.key, Some(bytes)).map_err(failure)
        } else {
            self.local()?.set_secret(bytes)
        }
    }
    pub fn delete_credential(&self) -> Result<(), Error> {
        if vault::applies().map_err(failure)? {
            vault::write(&self.key, None).map_err(failure)
        } else {
            self.local()?.delete_credential()
        }
    }
    /// This user's own keyring record, whatever mode the process is in.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn portable(&self) -> anyhow::Result<Option<Vec<u8>>> {
        match self.local()?.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    pub(crate) fn enroll(&self) -> anyhow::Result<()> {
        match self.local()?.get_secret() {
            Ok(bytes) => vault::write(&self.key, Some(&bytes)),
            Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub(crate) fn restore_portable(&self) -> anyhow::Result<()> {
        match vault::read(&self.key)? {
            Some(bytes) => self.local()?.set_secret(&bytes)?,
            None => match self.local()?.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => (),
                Err(e) => return Err(e.into()),
            },
        }
        Ok(())
    }
    pub(crate) fn clear_portable(&self) -> anyhow::Result<()> {
        match self.local()?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
