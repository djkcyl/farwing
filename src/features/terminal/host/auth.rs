//! Console session login/lock-state probe and Windows password verification.
//!
//! Security contract:
//! - Never stores or logs passwords.
//! - Zeroizes all temporary password buffers immediately after `LogonUserW`.
//! - Verification uses `LOGON32_LOGON_NETWORK`, so unlocking terminal access
//!   NEVER unlocks the physical desktop screen.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCOUNT_RESTRICTION, ERROR_INVALID_PASSWORD, ERROR_LOGON_FAILURE,
    GetLastError, HANDLE,
};
use windows::Win32::Security::{LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW};
use windows::Win32::System::RemoteDesktop::{
    WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSDomainName, WTSFreeMemory,
    WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    WTSUserName,
};
use windows::core::{PCWSTR, PWSTR};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EnvStatus {
    Ok,
    DeviceLocked,
    DeviceNotLoggedIn,
    Failed(String),
}

impl EnvStatus {
    pub(crate) fn to_check_env_code(&self) -> (i32, String) {
        match self {
            Self::Ok => (0, "ok".to_owned()),
            Self::DeviceLocked => (2, "device_locked".to_owned()),
            Self::DeviceNotLoggedIn => (3, "device_not_logged_in".to_owned()),
            Self::Failed(msg) => (6, msg.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnlockOutcome {
    AlreadyUnlocked,
    Verified,
    PasswordError,
    Unavailable(String),
}

impl UnlockOutcome {
    pub(crate) fn to_wire(&self) -> (i32, String) {
        match self {
            Self::AlreadyUnlocked => (0, "already_unlocked".to_owned()),
            Self::Verified => (0, "verified".to_owned()),
            Self::PasswordError => (1, "password_error".to_owned()),
            Self::Unavailable(msg) => (2, msg.clone()),
        }
    }
}

fn query_wts_string(
    session: u32,
    info_class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
) -> Option<String> {
    let mut buffer = PWSTR::null();
    let mut bytes: u32 = 0;
    unsafe {
        WTSQuerySessionInformationW(None, session, info_class, &mut buffer, &mut bytes).ok()?;
        let result = if buffer.is_null() {
            String::new()
        } else {
            let max_units = (bytes as usize) / 2;
            let slice = std::slice::from_raw_parts(buffer.0, max_units);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            String::from_utf16_lossy(&slice[..len])
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.0.cast());
        }
        Some(result)
    }
}

fn query_session_locked(session: u32) -> Option<bool> {
    let mut buffer = PWSTR::null();
    let mut length: u32 = 0;
    unsafe {
        WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut buffer, &mut length)
            .ok()?;
        let locked = if !buffer.is_null() && length as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            if info.Level == 1 {
                match info.Data.WTSInfoExLevel1.SessionFlags as u32 {
                    WTS_SESSIONSTATE_LOCK => Some(true),
                    WTS_SESSIONSTATE_UNLOCK => Some(false),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.0.cast());
        }
        locked
    }
}

pub(crate) fn check_environment() -> EnvStatus {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        return EnvStatus::DeviceNotLoggedIn;
    }
    let Some(user) = query_wts_string(session, WTSUserName) else {
        return EnvStatus::Failed("environment_check_failed".to_owned());
    };
    if user.trim().is_empty() {
        return EnvStatus::DeviceNotLoggedIn;
    }
    match query_session_locked(session) {
        Some(false) => EnvStatus::Ok,
        // Fail closed when lock state is locked or cannot be verified.
        Some(true) | None => EnvStatus::DeviceLocked,
    }
}

fn zeroize_u16(buf: &mut [u16]) {
    for slot in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(slot, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn zeroize_string(s: &mut String) {
    unsafe {
        for byte in s.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

pub(crate) fn verify_console_password(password: &mut String) -> UnlockOutcome {
    let env = check_environment();
    match env {
        EnvStatus::Ok => {
            zeroize_string(password);
            return UnlockOutcome::AlreadyUnlocked;
        }
        EnvStatus::DeviceNotLoggedIn => {
            zeroize_string(password);
            return UnlockOutcome::Unavailable("device_not_logged_in".to_owned());
        }
        EnvStatus::Failed(msg) => {
            zeroize_string(password);
            return UnlockOutcome::Unavailable(msg);
        }
        EnvStatus::DeviceLocked => {}
    }
    verify_current_user_password(password)
}

/// Verifies `password` against the active console Windows user via `LogonUserW(LOGON32_LOGON_NETWORK)`
/// regardless of whether the desktop is locked, and immediately zeroizes the buffer.
pub(crate) fn verify_current_user_password(password: &mut String) -> UnlockOutcome {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0xFFFF_FFFF {
        zeroize_string(password);
        return UnlockOutcome::Unavailable("device_not_logged_in".to_owned());
    }
    let Some(user) = query_wts_string(session, WTSUserName).filter(|u| !u.trim().is_empty()) else {
        zeroize_string(password);
        return UnlockOutcome::Unavailable("unlock_not_available".to_owned());
    };
    let domain = query_wts_string(session, WTSDomainName).unwrap_or_default();

    let user_w: Vec<u16> = user.encode_utf16().chain(Some(0)).collect();
    let domain_w: Vec<u16> = if domain.trim().is_empty() {
        ".".encode_utf16().chain(Some(0)).collect()
    } else {
        domain.encode_utf16().chain(Some(0)).collect()
    };
    let mut pass_w: Vec<u16> = password.encode_utf16().chain(Some(0)).collect();
    zeroize_string(password);

    let mut token = HANDLE::default();
    let result = unsafe {
        LogonUserW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(domain_w.as_ptr()),
            PCWSTR(pass_w.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    zeroize_u16(&mut pass_w);

    match result {
        Ok(()) => {
            if !token.is_invalid() && !token.0.is_null() {
                unsafe {
                    let _ = CloseHandle(token);
                }
            }
            UnlockOutcome::Verified
        }
        Err(_) => {
            let err = unsafe { GetLastError() };
            if err == ERROR_LOGON_FAILURE
                || err == ERROR_INVALID_PASSWORD
                || err == ERROR_ACCOUNT_RESTRICTION
            {
                UnlockOutcome::PasswordError
            } else {
                UnlockOutcome::Unavailable("unlock_not_available".to_owned())
            }
        }
    }
}
