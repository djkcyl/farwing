//! Native Windows Credential Manager storage (drop-in compatible with the
//! `windows-native-keyring-store` `{account}.{service}` generic target layout).
use std::fmt;
use windows::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_MAX_GENERIC_TARGET_NAME_LENGTH,
    CRED_MAX_USERNAME_LENGTH, CRED_PERSIST_ENTERPRISE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW,
    CredEnumerateW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

#[derive(Debug)]
pub(crate) enum Error {
    NoEntry,
    Invalid(&'static str),
    TooLong(&'static str),
    PlatformFailure(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoEntry => f.write_str("no matching entry found in credential store"),
            Self::Invalid(msg) => write!(f, "invalid credential parameter: {msg}"),
            Self::TooLong(field) => write!(f, "credential {field} exceeds Windows limit"),
            Self::PlatformFailure(err) => write!(f, "Windows Credential Manager error: {err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PlatformFailure(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    target_name: String,
    user: String,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: valid writable pointer inside slice.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

unsafe fn erase_credential_blob(cred: &mut CREDENTIALW) {
    if !cred.CredentialBlob.is_null() && cred.CredentialBlobSize > 0 {
        let slice = unsafe {
            std::slice::from_raw_parts_mut(cred.CredentialBlob, cred.CredentialBlobSize as usize)
        };
        zeroize_bytes(slice);
    }
}

fn map_win_error(err: windows::core::Error) -> Error {
    if err.code() == ERROR_NOT_FOUND.to_hresult() {
        Error::NoEntry
    } else {
        Error::PlatformFailure(Box::new(err))
    }
}

impl Entry {
    pub(crate) fn new(service: &str, account: &str) -> Result<Self, Error> {
        if account.len() > CRED_MAX_USERNAME_LENGTH as usize {
            return Err(Error::TooLong("user"));
        }
        let target_name = format!("{account}.{service}");
        if target_name.is_empty() {
            return Err(Error::Invalid("target cannot be empty"));
        }
        if target_name.len() > CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize {
            return Err(Error::TooLong("target"));
        }
        Ok(Self {
            target_name,
            user: account.to_owned(),
        })
    }

    pub(crate) fn get_secret(&self) -> Result<Vec<u8>, Error> {
        let target = to_wide_null(&self.target_name);
        let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
        unsafe {
            CredReadW(
                PCWSTR(target.as_ptr()),
                CRED_TYPE_GENERIC,
                Some(0),
                &mut ptr,
            )
            .map_err(map_win_error)?;
        }
        if ptr.is_null() {
            return Err(Error::NoEntry);
        }
        let secret = unsafe {
            let cred = &mut *ptr;
            let bytes = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize)
                    .to_vec()
            };
            erase_credential_blob(cred);
            CredFree(ptr.cast());
            bytes
        };
        Ok(secret)
    }

    pub(crate) fn set_secret(&self, secret: &[u8]) -> Result<(), Error> {
        if secret.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(Error::TooLong("secret"));
        }
        let mut target = to_wide_null(&self.target_name);
        let mut user = to_wide_null(&self.user);
        let mut empty = [0u16; 1];
        let mut blob = secret.to_vec();
        let cred = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            Comment: PWSTR(empty.as_mut_ptr()),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: if blob.is_empty() {
                std::ptr::null_mut()
            } else {
                blob.as_mut_ptr()
            },
            Persist: CRED_PERSIST_ENTERPRISE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: PWSTR(empty.as_mut_ptr()),
            UserName: PWSTR(user.as_mut_ptr()),
        };
        let res = unsafe { CredWriteW(&cred, 0) }.map_err(map_win_error);
        zeroize_bytes(&mut blob);
        res
    }

    pub(crate) fn delete_credential(&self) -> Result<(), Error> {
        let target = to_wide_null(&self.target_name);
        unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0)) }
            .map_err(map_win_error)
    }
}

/// Exact non-regex equivalent of:
/// `\.com\.openuuyc\.(session|wallpaper|host\.(guest|update-resume)|(assist|viewing|audio|microphone|host|device-preferences)\.[0-9a-f]{64})$`
pub(crate) fn is_openuuyc_owned_target(target: &str) -> bool {
    let Some((_, tail)) = target.rsplit_once(".com.openuuyc.") else {
        return false;
    };
    if matches!(
        tail,
        "session" | "wallpaper" | "host.guest" | "host.update-resume"
    ) {
        return true;
    }
    let Some((prefix, hash)) = tail.split_once('.') else {
        return false;
    };
    matches!(
        prefix,
        "assist" | "viewing" | "audio" | "microphone" | "host" | "device-preferences"
    ) && hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn read_target(target_name: &str) -> Result<Vec<u8>, Error> {
    let target = to_wide_null(target_name);
    let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe {
        CredReadW(
            PCWSTR(target.as_ptr()),
            CRED_TYPE_GENERIC,
            Some(0),
            &mut ptr,
        )
        .map_err(map_win_error)?;
    }
    if ptr.is_null() {
        return Err(Error::NoEntry);
    }
    let secret = unsafe {
        let cred = &mut *ptr;
        let bytes = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize)
                .to_vec()
        };
        erase_credential_blob(cred);
        CredFree(ptr.cast());
        bytes
    };
    Ok(secret)
}

pub(crate) fn delete_target(target_name: &str) -> Result<(), Error> {
    let target = to_wide_null(target_name);
    unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0)) }
        .map_err(map_win_error)
}

pub(crate) fn enumerate_matching_targets(
    mut predicate: impl FnMut(&str) -> bool,
) -> anyhow::Result<Vec<String>> {
    let mut count = 0u32;
    let mut creds: *mut *mut CREDENTIALW = std::ptr::null_mut();
    let enum_res = unsafe { CredEnumerateW(None, None, &mut count, &mut creds) };
    if let Err(err) = enum_res {
        if err.code() == ERROR_NOT_FOUND.to_hresult() {
            return Ok(Vec::new());
        }
        return Err(anyhow::anyhow!("枚举系统凭据库失败：{err}"));
    }
    let mut matches = Vec::new();
    unsafe {
        if !creds.is_null() {
            let slice = std::slice::from_raw_parts(creds, count as usize);
            for &cred_ptr in slice {
                if cred_ptr.is_null() {
                    continue;
                }
                let cred = &mut *cred_ptr;
                erase_credential_blob(cred);
                if cred.Type == CRED_TYPE_GENERIC
                    && !cred.TargetName.is_null()
                    && let Ok(name) = cred.TargetName.to_string()
                    && predicate(&name)
                {
                    matches.push(name);
                }
            }
            CredFree(creds.cast());
        }
    }
    Ok(matches)
}

/// Enumerate metadata only (scrubbing secret blobs before free) and remove every
/// credential owned by OpenUUYC for the current Windows user.
pub(crate) fn delete_all_openuuyc_credentials() -> anyhow::Result<()> {
    for target in enumerate_matching_targets(is_openuuyc_owned_target)? {
        if let Err(err) = delete_target(&target)
            && !matches!(err, Error::NoEntry)
        {
            return Err(anyhow::anyhow!("删除系统凭据失败：{err}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_openuuyc_owned_target;

    #[test]
    fn owned_target_namespace_matches_exact_contract() {
        let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(is_openuuyc_owned_target("current.com.openuuyc.session"));
        assert!(is_openuuyc_owned_target("dev1.com.openuuyc.wallpaper"));
        assert!(is_openuuyc_owned_target("uuid.com.openuuyc.host.guest"));
        assert!(is_openuuyc_owned_target(
            "scope.com.openuuyc.host.update-resume"
        ));
        for ns in [
            "assist",
            "viewing",
            "audio",
            "microphone",
            "host",
            "device-preferences",
        ] {
            assert!(is_openuuyc_owned_target(&format!(
                "acct.com.openuuyc.{ns}.{hex64}"
            )));
        }
        assert!(!is_openuuyc_owned_target("acct.com.openuuyc.session.extra"));
        assert!(!is_openuuyc_owned_target("acct.com.openuuyc.other"));
        assert!(!is_openuuyc_owned_target(&format!(
            "acct.com.openuuyc.host.{}",
            &hex64[..63]
        )));
        assert!(!is_openuuyc_owned_target("com.openuuyc.session"));
    }
}
