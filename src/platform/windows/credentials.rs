//! Shared account records in portable and explicitly installed modes.
#[cfg(feature = "host")]
use super::host_service::vault;
use anyhow::Context;
#[cfg(feature = "host")]
use keyring::{Entry, Error};
#[cfg(not(feature = "host"))]
pub(crate) use keyring::Entry as SecretEntry;
#[cfg(feature = "host")]
use std::path::Path;
use std::path::PathBuf;

// Saved assistance codes belong to the interactive user even with the service installed.
#[cfg(feature = "controller")]
pub(crate) use keyring::Entry as UserEntry;
pub(crate) use keyring::Error as CredentialError;

#[cfg(feature = "host")]
pub(crate) struct SecretEntry {
    local: Entry,
    key: String,
}
#[cfg(feature = "host")]
fn failure(error: anyhow::Error) -> Error {
    Error::PlatformFailure(Box::new(std::io::Error::other(error.to_string())))
}
#[cfg(feature = "host")]
impl SecretEntry {
    pub fn new(service: &str, account: &str) -> Result<Self, Error> {
        Ok(Self {
            local: Entry::new(service, account)?,
            key: vault::key(service, account),
        })
    }
    pub fn get_secret(&self) -> Result<Vec<u8>, Error> {
        if vault::applies().map_err(failure)? {
            vault::read(&self.key)
                .map_err(failure)?
                .ok_or(Error::NoEntry)
        } else {
            self.local.get_secret()
        }
    }
    pub fn set_secret(&self, bytes: &[u8]) -> Result<(), Error> {
        if vault::applies().map_err(failure)? {
            vault::write(&self.key, Some(bytes)).map_err(failure)
        } else {
            self.local.set_secret(bytes)
        }
    }
    pub fn delete_credential(&self) -> Result<(), Error> {
        if vault::applies().map_err(failure)? {
            vault::write(&self.key, None).map_err(failure)
        } else {
            self.local.delete_credential()
        }
    }
    pub(crate) fn enroll(&self) -> anyhow::Result<()> {
        match self.local.get_secret() {
            Ok(bytes) => vault::write(&self.key, Some(&bytes)),
            Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub(crate) fn restore_portable(&self) -> anyhow::Result<()> {
        match vault::read(&self.key)? {
            Some(bytes) => self.local.set_secret(&bytes)?,
            None => match self.local.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => (),
                Err(e) => return Err(e.into()),
            },
        }
        Ok(())
    }
    pub(crate) fn clear_portable(&self) -> anyhow::Result<()> {
        match self.local.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(feature = "host")]
pub(super) fn portable_host_settings(name: &str) -> anyhow::Result<PathBuf> {
    crate::storage::path(Path::new("host").join(name))
}

#[cfg(feature = "host")]
pub(super) fn resident_host_settings(name: &str) -> anyhow::Result<PathBuf> {
    Ok(vault::root()?.join("settings").join(name))
}

#[cfg(feature = "host")]
pub(crate) fn host_settings_path(name: &str) -> anyhow::Result<PathBuf> {
    if vault::applies()? {
        let path = resident_host_settings(name)?;
        super::components::files::reject_reparse(&path)?;
        Ok(path)
    } else {
        portable_host_settings(name)
    }
}

/// While the background service hosts this profile the setting lives in the
/// service vault: the SYSTEM resident cannot read the user's profile.
pub(crate) fn server_directory() -> anyhow::Result<PathBuf> {
    #[cfg(feature = "host")]
    if vault::applies().unwrap_or(false) {
        return vault::root();
    }
    crate::product::local_data_dir()
}

fn lock_directory() -> anyhow::Result<PathBuf> {
    #[cfg(feature = "host")]
    if vault::applies()? {
        return vault::root();
    }
    Ok(crate::product::local_data_dir()
        .context("LOCALAPPDATA is required for session-store coordination")?
        .join("locks"))
}

pub(crate) fn credential_store_lock(filename: &str) -> anyhow::Result<std::fs::File> {
    let directory = lock_directory()?;
    std::fs::create_dir_all(&directory).context("create session coordination directory")?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);

    let lock = options
        .open(directory.join(filename))
        .context("open session coordination lock")?;
    lock.lock().context("lock session credential transaction")?;
    Ok(lock)
}

/// Read a line without echo on a Windows console; falls back to a plain read
/// when standard input is redirected.
pub(crate) fn read_hidden(label: &str) -> anyhow::Result<String> {
    use std::io::Write as _;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };
    print!("{label}");
    std::io::stdout().flush()?;
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.context("无法访问控制台输入")?;
    let mut mode = CONSOLE_MODE::default();
    let console = unsafe { GetConsoleMode(handle, &mut mode) }.is_ok();
    if console {
        let _ = unsafe { SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) };
    }
    let mut line = String::new();
    let result = std::io::stdin().read_line(&mut line);
    if console {
        let _ = unsafe { SetConsoleMode(handle, mode) };
        println!();
    }
    result.context("读取密码失败")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}
