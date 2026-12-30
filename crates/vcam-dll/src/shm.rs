//! Shared memory consumer (DirectShow) and Global\ creator (Win11 FrameServer MF).

use core::ffi::c_void;
use openuuyc_vcam_protocol as proto;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(target_arch = "x86_64")]
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HLOCAL, LocalFree};
#[cfg(target_arch = "x86_64")]
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
#[cfg(target_arch = "x86_64")]
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
#[cfg(target_arch = "x86_64")]
use windows::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_ALL_ACCESS, PAGE_READWRITE};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::core::PCWSTR;

pub fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

pub struct ShmReader {
    mapping: HANDLE,
    view: *const u8,
}

unsafe impl Send for ShmReader {}

impl ShmReader {
    /// Open an existing shared memory mapping read-only (DirectShow path).
    pub fn open_readonly(name: &str) -> Option<Self> {
        let wide = to_wide(name);
        let mapping =
            unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide.as_ptr())) }.ok()?;
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, proto::TOTAL_SHM_SIZE) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            return None;
        }
        Some(Self {
            mapping,
            view: view.Value.cast(),
        })
    }

    /// Create or open a `Global\...` shared memory mapping with an explicit DACL
    /// granting access only to `SYSTEM`, `LOCAL SERVICE`, and `user_sid`.
    /// Intended for the Win11 Media Foundation source running inside FrameServer (`LOCAL SERVICE`).
    #[cfg(target_arch = "x86_64")]
    pub fn create_for_frameserver(name: &str, user_sid: Option<&str>) -> Option<Self> {
        // Validate SID format loosely before embedding into SDDL to prevent injection.
        let valid_sid = user_sid.filter(|sid| {
            sid.starts_with("S-1-")
                && sid.len() <= 128
                && sid
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
        });
        let sddl = match valid_sid {
            Some(sid) => format!("D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GA;;;{sid})"),
            // Shared across interactive user sessions and FrameServer (SYSTEM / LOCAL SERVICE / Admins / Interactive).
            None => "D:(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GA;;;IU)".to_owned(),
        };
        let sddl_wide = to_wide(&sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        };
        if ok.is_err() {
            return None;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: core::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let wide = to_wide(name);
        let size_hi = ((proto::TOTAL_SHM_SIZE as u64) >> 32) as u32;
        let size_lo = (proto::TOTAL_SHM_SIZE as u64 & 0xFFFF_FFFF) as u32;
        let mapping = unsafe {
            CreateFileMappingW(
                HANDLE(-1isize as *mut c_void),
                Some(&sa),
                PAGE_READWRITE,
                size_hi,
                size_lo,
                PCWSTR(wide.as_ptr()),
            )
        };
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        let mapping = mapping.ok()?;
        let view =
            unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, proto::TOTAL_SHM_SIZE) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            return None;
        }
        if !already_exists {
            unsafe {
                proto::init_header(view.Value.cast());
            }
        }
        Some(Self {
            mapping,
            view: view.Value.cast(),
        })
    }

    pub fn read_frame(&self, out: &mut Vec<u8>) -> Option<proto::ReadMeta> {
        // Treat frames older than 3 seconds as stale (producer stopped or crashed).
        unsafe { proto::read_nv12_frame(self.view, now_ms(), 3000, out) }
    }
}

impl Drop for ShmReader {
    fn drop(&mut self) {
        if !self.view.is_null() {
            let _ = unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view as *mut c_void,
                })
            };
        }
        if !self.mapping.is_invalid() {
            let _ = unsafe { CloseHandle(self.mapping) };
        }
    }
}
