use crate::i18n::t;
use anyhow::Result;
use windows::{Win32::Foundation::FreeLibrary, core::w};

#[cfg(feature = "desktop")]
mod dispatcher;
#[cfg(feature = "desktop")]
pub(crate) use dispatcher::run;

/// Whether Windows lets services send Ctrl+Alt+Del (`SoftwareSASGeneration`
/// 1 or 3, set when the service is installed with that option).
pub(crate) fn sas_policy() -> bool {
    use windows::Win32::System::Registry::*;
    let mut policy = 0u32;
    let mut size = 4;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut policy as *mut u32).cast()),
            Some(&mut size),
        )
    };
    result.is_ok() && matches!(policy, 1 | 3)
}

/// Whether this host can send Ctrl+Alt+Del: through its service, which
/// Windows allows to, or on the Farwing Input virtual keyboard. Read at
/// most every 30 seconds: every session's HELLO declares it.
pub(crate) fn secure_attention_available() -> bool {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, available)) = *cache
        && at.elapsed() < std::time::Duration::from_secs(30)
    {
        return available;
    }
    let available = super::install::running().unwrap_or(false)
        && (sas_policy() || crate::platform::windows::input::hid::present());
    *cache = Some((std::time::Instant::now(), available));
    available
}

pub(crate) fn secure_attention() -> Result<()> {
    use windows::Win32::System::LibraryLoader::*;
    if !sas_policy() {
        // A keyboard's Ctrl+Alt+Del: Windows takes the virtual keyboard's
        // keys as a real keyboard's, so no policy is needed.
        return match crate::platform::windows::input::hid::Device::open() {
            Ok(Some(mut device)) => crate::platform::windows::input::hid::ctrl_alt_del(&mut device),
            _ => Err(anyhow::anyhow!("{}", t().system.service_sas_not_allowed)),
        };
    }
    unsafe {
        let library = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let entry = GetProcAddress(library, windows::core::s!("SendSAS"));
        if let Some(entry) = entry {
            let send: unsafe extern "system" fn(windows::core::BOOL) = std::mem::transmute(entry);
            send(false.into());
        }
        let _ = FreeLibrary(library);
        anyhow::ensure!(entry.is_some(), "{}", t().system.service_sas_unsupported);
    }
    Ok(())
}
