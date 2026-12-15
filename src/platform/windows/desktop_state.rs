//! Interactive session state shared by clipboard, drag and capture.
use anyhow::Result;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};

pub(crate) fn session(pid: u32) -> Result<u32> {
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(pid, &mut session)?;
    }
    Ok(session)
}

/// Whether this process runs in a Remote Desktop session. Its screens are
/// the ones the remote user sees; Windows shows virtual (indirect) displays
/// only in the console session, never in a remote one.
pub(crate) fn remote_session() -> bool {
    use windows::{Win32::System::RemoteDesktop::*, core::PWSTR};
    let Ok(session) = session(std::process::id()) else {
        return false;
    };
    unsafe {
        let mut data = PWSTR::null();
        let mut bytes = 0;
        if WTSQuerySessionInformationW(None, session, WTSClientProtocolType, &mut data, &mut bytes)
            .is_err()
        {
            return false;
        }
        // USHORT: 0 console, 1 legacy, 2 Remote Desktop.
        let remote = !data.is_null() && bytes >= 2 && data.0.cast::<u16>().read_unaligned() != 0;
        if !data.is_null() {
            WTSFreeMemory(data.0.cast());
        }
        remote
    }
}

pub(crate) fn active_session() -> u32 {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(std::time::Instant, u32)>>> =
        std::sync::OnceLock::new();
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some((when, session)) = *cache
        && when.elapsed() < std::time::Duration::from_millis(100)
    {
        return session;
    }
    let session = query_active_session();
    *cache = Some((std::time::Instant::now(), session));
    session
}
fn query_active_session() -> u32 {
    // The session on this computer's own screens, also while it shows the
    // lock or sign-in screen because its user works over Remote Desktop:
    // that user's remote session gets no picture while its window is in the
    // background, and signing in here brings the session back.
    // `u32::MAX` while Windows attaches the console to another session.
    unsafe { WTSGetActiveConsoleSessionId() }
}

/// Read the state of this process's interactive session. Unknown/failure is
/// not an unlocked session; callers retain their last confirmed report.
pub(crate) fn session_locked() -> Option<bool> {
    use windows::Win32::System::RemoteDesktop::*;
    let mut buffer = windows::core::PWSTR::null();
    let mut length = 0;
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut length,
        )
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

pub(crate) fn desktop_available() -> bool {
    use windows::Win32::{Foundation::HANDLE, System::StationsAndDesktops::*};
    if session(std::process::id()).ok() != Some(active_session()) {
        return false;
    }
    if session_locked() != Some(false) {
        return false;
    }
    unsafe {
        let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return false;
        };
        let mut name = [0u16; 128];
        let result = GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            256,
            None,
        );
        let _ = CloseDesktop(desktop);
        result.is_ok()
            && String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(128)])
                .eq_ignore_ascii_case("default")
    }
}
