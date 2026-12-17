//! Process GPU scheduling shared by active host capture/encoding owners.
//! Sunshine defaults to REALTIME; a High compatibility lease takes precedence.
//! Device-relative 7 alone cannot outrank a focused game.
use std::sync::{Mutex, OnceLock};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D11::ID3D11Device,
            Dxgi::{IDXGIDevice, IDXGIDevice1},
        },
        Security::*,
        System::{
            Registry::{
                HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW,
                RegQueryValueExW,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{Interface, w},
};

const NVIDIA_VENDOR_ID: u32 = 0x10de;

const HIGH: i32 = 4;
const REALTIME: i32 = 5;

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTGetProcessSchedulingPriorityClass(process: HANDLE, priority: *mut i32) -> i32;
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, priority: i32) -> i32;
}

#[derive(Default)]
struct State {
    users: usize,
    compatible_users: usize,
    auto_hags_compatible: bool,
    original: Option<i32>,
    requested: Option<i32>,
    applied: Option<i32>,
}
static PROCESS: Mutex<State> = Mutex::new(State {
    users: 0,
    compatible_users: 0,
    auto_hags_compatible: false,
    original: None,
    requested: None,
    applied: None,
});

/// Read Windows HAGS state (`HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers\HwSchMode == 2`),
/// matching official 4.51 `sub_180ABBC70`.
pub(super) fn hags_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| unsafe {
        let mut key = windows::Win32::System::Registry::HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut value = 0u32;
        let mut kind = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
        let mut len = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            key,
            w!("HwSchMode"),
            None,
            Some(&mut kind),
            Some((&mut value as *mut u32).cast()),
            Some(&mut len),
        )
        .is_ok()
            && kind == REG_DWORD;
        let _ = RegCloseKey(key);
        let enabled = ok && value == 2;
        tracing::info!(
            hw_sch_mode = if ok { Some(value) } else { None },
            hags_enabled = enabled,
            "queried Windows HAGS scheduling mode"
        );
        enabled
    })
}

/// True when Windows HAGS (`HwSchMode == 2`) is active AND the machine has an NVIDIA GPU.
/// Pre-evaluated before creating a scheduling lease to avoid a REALTIME -> HIGH bounce.
pub(crate) fn nvidia_hags_active() -> bool {
    static ACTIVE: OnceLock<Mutex<Option<bool>>> = OnceLock::new();
    let cell = ACTIVE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = *guard {
        return cached;
    }
    if !hags_enabled() {
        *guard = Some(false);
        return false;
    }
    match super::capture::encoding_adapters() {
        Ok(list) => {
            let has_nvidia = list.iter().any(|a| a.vendor == NVIDIA_VENDOR_ID);
            *guard = Some(has_nvidia);
            has_nvidia
        }
        Err(_) => false,
    }
}

// Enable only a privilege already held by our current token, with no elevation.
// PROCESS serializes users so restoring this privilege cannot race another
// scheduling call. Other token privileges are left unchanged.
struct PriorityPrivilege {
    token: super::host_service::pipe::Handle,
    previous: TOKEN_PRIVILEGES,
}
impl PriorityPrivilege {
    fn enable() -> anyhow::Result<Self> {
        unsafe {
            let mut raw = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
                &mut raw,
            )?;
            let token = super::host_service::pipe::Handle(raw);
            let mut luid = LUID::default();
            LookupPrivilegeValueW(None, SE_INC_BASE_PRIORITY_NAME, &mut luid)?;
            let wanted = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut previous = TOKEN_PRIVILEGES::default();
            let mut length = 0;
            SetLastError(ERROR_SUCCESS);
            AdjustTokenPrivileges(
                token.0,
                false,
                Some(&wanted),
                std::mem::size_of_val(&previous) as u32,
                Some(&mut previous),
                Some(&mut length),
            )?;
            anyhow::ensure!(
                GetLastError() != ERROR_NOT_ALL_ASSIGNED,
                "当前身份没有GPU实时调度权限"
            );
            Ok(Self { token, previous })
        }
    }
}
impl Drop for PriorityPrivilege {
    fn drop(&mut self) {
        if self.previous.PrivilegeCount != 0 {
            unsafe {
                SetLastError(ERROR_SUCCESS);
                if let Err(error) =
                    AdjustTokenPrivileges(self.token.0, false, Some(&self.previous), 0, None, None)
                {
                    tracing::warn!(%error, "host GPU scheduling privilege restoration failed");
                } else if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
                    tracing::warn!("host GPU scheduling privilege restoration not assigned");
                }
            }
        }
    }
}

fn query() -> Result<i32, i32> {
    let mut priority = 0;
    let status =
        unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut priority) };
    if status >= 0 {
        Ok(priority)
    } else {
        Err(status)
    }
}

pub(super) fn configure_device(device: &ID3D11Device) {
    let mut state = super::lock(&PROCESS);
    let _privilege = PriorityPrivilege::enable().ok();
    let dxgi = device.cast::<IDXGIDevice>();
    if let Ok(dxgi_device) = &dxgi {
        if let Ok(vendor) =
            unsafe { dxgi_device.GetAdapter().and_then(|a| a.GetDesc()) }.map(|desc| desc.VendorId)
        {
            if vendor == NVIDIA_VENDOR_ID && hags_enabled() && !state.auto_hags_compatible {
                tracing::info!(
                    "NVIDIA GPU with Windows HAGS enabled detected; using High GPU scheduling priority"
                );
                state.auto_hags_compatible = true;
                if state.users > 0 {
                    state.update();
                }
            }
        }
    }
    let result = dxgi.and_then(|device| unsafe {
        device.SetGPUThreadPriority(7)?;
        device.GetGPUThreadPriority()
    });
    match result {
        Ok(7) => tracing::debug!(priority = 7, "host D3D11 GPU scheduling configured"),
        Ok(actual) => tracing::warn!(
            requested = 7,
            actual,
            "host D3D11 GPU scheduling readback differs"
        ),
        Err(error) => tracing::warn!(%error, "host D3D11 GPU scheduling unavailable"),
    }
    if let Ok(dxgi1) = device.cast::<IDXGIDevice1>() {
        if let Err(error) = unsafe { dxgi1.SetMaximumFrameLatency(1) } {
            tracing::debug!(%error, "host D3D11 SetMaximumFrameLatency(1) unavailable");
        }
    }
}

impl State {
    fn update(&mut self) {
        let requested = if self.compatible_users > 0 || self.auto_hags_compatible {
            HIGH
        } else {
            REALTIME
        };
        if self.requested == Some(requested) {
            return;
        }
        self.requested = Some(requested);
        let Some(original) = self.original else {
            return;
        };
        let privilege = PriorityPrivilege::enable();
        let mut applied = requested;
        let mut status =
            unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), applied) };
        if status < 0 && requested == REALTIME {
            tracing::warn!(status, privilege_error = ?privilege.as_ref().err(),
                "host realtime GPU scheduling unavailable; trying High");
            applied = HIGH;
            status =
                unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), applied) };
        }
        if status < 0 {
            tracing::warn!(
                status,
                requested,
                "host GPU process scheduling denied; retaining current priority"
            );
            return;
        }
        self.applied = Some(applied);
        match query() {
            Ok(actual) if actual == applied => tracing::info!(
                original,
                requested,
                priority = actual,
                compatible_users = self.compatible_users,
                "host GPU process scheduling acquired"
            ),
            Ok(actual) => {
                // Preserve the value the OS actually accepted for teardown,
                // even if a driver clamps the requested priority.
                self.applied = Some(actual);
                tracing::warn!(
                    requested,
                    applied,
                    actual,
                    "host GPU process scheduling readback differs"
                );
            }
            Err(status) => tracing::warn!(
                requested,
                applied,
                status,
                "host GPU process scheduling readback failed"
            ),
        }
    }

    fn restore(&mut self) {
        self.requested = None;
        self.auto_hags_compatible = false;
        if let (Some(original), Some(applied)) = (self.original, self.applied) {
            if original != applied {
                if let Ok(actual) = query() {
                    if actual != applied {
                        tracing::info!(
                            actual,
                            applied,
                            "host GPU scheduling changed externally; preserving it"
                        );
                        self.original = None;
                        self.applied = None;
                        return;
                    }
                }
                let _privilege = PriorityPrivilege::enable().ok();
                let status = unsafe {
                    D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), original)
                };
                if status < 0 {
                    // Keep the baseline after a failed restore, instead of
                    // adopting our own boost as a later lease's original value.
                    tracing::warn!(
                        status,
                        original,
                        "host GPU process scheduling restoration failed"
                    );
                    return;
                }
                match query() {
                    Ok(actual) if actual == original => {
                        tracing::info!(priority = actual, "host GPU process scheduling restored")
                    }
                    Ok(actual) if actual == applied => {
                        tracing::warn!(
                            original,
                            actual,
                            "host GPU scheduling restoration was not applied"
                        );
                        return;
                    }
                    Ok(actual) => tracing::warn!(
                        original,
                        actual,
                        "host GPU scheduling changed during restoration"
                    ),
                    Err(status) => tracing::warn!(
                        original,
                        status,
                        "host GPU scheduling restoration readback unavailable"
                    ),
                }
            }
        }
        self.original = None;
        self.applied = None;
        self.auto_hags_compatible = false;
    }
}

pub(super) struct Lease {
    compatible: bool,
}
impl Lease {
    pub fn new() -> Self {
        Self::with_compatibility(false)
    }
    pub fn with_compatibility(compatible: bool) -> Self {
        let mut state = super::lock(&PROCESS);
        if state.users == 0 && state.original.is_none() {
            match query() {
                Ok(priority) => state.original = Some(priority),
                Err(status) => tracing::warn!(status, "host GPU process priority query failed"),
            }
        }
        state.users += 1;
        state.compatible_users += usize::from(compatible);
        if !state.auto_hags_compatible && nvidia_hags_active() {
            tracing::info!(
                "NVIDIA GPU with Windows HAGS enabled detected; defaulting to High GPU scheduling priority"
            );
            state.auto_hags_compatible = true;
        }
        state.update();
        Self { compatible }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = super::lock(&PROCESS);
        state.users -= 1;
        state.compatible_users -= usize::from(self.compatible);
        if state.users == 0 {
            state.restore();
        } else {
            state.update();
        }
    }
}
