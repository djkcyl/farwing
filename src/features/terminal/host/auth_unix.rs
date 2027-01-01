//! Unix/Linux terminal environment checks.

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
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
#[allow(dead_code)]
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

pub(crate) fn check_environment() -> EnvStatus {
    if let Some(reason) = crate::platform::posix::terminal::unavailable() {
        return EnvStatus::Failed(reason.to_owned());
    }
    if crate::platform::host_service::resident::is_owner() {
        return EnvStatus::DeviceNotLoggedIn;
    }
    EnvStatus::Ok
}

fn zeroize_string(password: &mut String) {
    // Zeroize the incoming password buffer before dropping.
    unsafe {
        let bytes = password.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    password.clear();
}

pub(crate) fn verify_console_password(password: &mut String) -> UnlockOutcome {
    zeroize_string(password);
    UnlockOutcome::Unavailable("Linux 暂不支持远程密码解锁".to_owned())
}

pub(crate) fn verify_current_user_password(password: &mut String) -> UnlockOutcome {
    zeroize_string(password);
    UnlockOutcome::Unavailable("Linux 暂不支持系统密码校验".to_owned())
}
