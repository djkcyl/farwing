//! OpenUUYC Virtual Camera COM DLL.
//!
//! Exports both:
//! - DirectShow Video Capture Source Filter (`DSHOW_FILTER_CLSID`, x64 & x86)
//! - Windows 11 Media Foundation Virtual Camera Source (`MF_SOURCE_CLSID`, x64)
//!
//! The installer registers ONLY ONE backend on a given OS (MF on Win11+, DirectShow on Win10
//! or explicit compatibility mode) so applications never see duplicate cameras.

#![cfg(windows)]

mod dshow;
#[cfg(target_arch = "x86_64")]
mod mf;
mod shm;

use core::ffi::c_void;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use openuuyc_vcam_protocol as proto;
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_NOINTERFACE, HINSTANCE, S_FALSE, S_OK};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, implement};

static DLL_LOCKS: AtomicI32 = AtomicI32::new(0);
static DLL_INSTANCE: AtomicUsize = AtomicUsize::new(0);

pub fn guid_from_raw(raw: (u32, u16, u16, [u8; 8])) -> GUID {
    GUID::from_values(raw.0, raw.1, raw.2, raw.3)
}

pub fn dshow_clsid() -> GUID {
    guid_from_raw(proto::DSHOW_FILTER_CLSID_RAW)
}

pub fn mf_clsid() -> GUID {
    guid_from_raw(proto::MF_SOURCE_CLSID_RAW)
}

pub fn lock_module() {
    DLL_LOCKS.fetch_add(1, Ordering::AcqRel);
}

pub fn unlock_module() {
    DLL_LOCKS.fetch_sub(1, Ordering::AcqRel);
}

/// Sub-millisecond waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) so
/// 90 / 120 / 144 fps pacing is accurate without Windows' 15.6 ms default sleep quantum.
pub struct HighResTimer {
    handle: windows::Win32::Foundation::HANDLE,
}

unsafe impl Send for HighResTimer {}
unsafe impl Sync for HighResTimer {}

impl HighResTimer {
    pub fn new() -> Option<Self> {
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                windows_core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        Some(Self { handle })
    }

    pub fn sleep(&self, dur: std::time::Duration) {
        use windows::Win32::System::Threading::{INFINITE, SetWaitableTimer, WaitForSingleObject};
        let ticks_100ns = (dur.as_nanos() / 100).max(1) as i64;
        let due = -ticks_100ns;
        if unsafe { SetWaitableTimer(self.handle, &due, 0, None, None, false) }.is_ok() {
            unsafe {
                let _ = WaitForSingleObject(self.handle, INFINITE);
            }
        } else {
            std::thread::sleep(dur);
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[derive(Clone, Copy)]
enum FactoryTarget {
    DShow,
    #[cfg(target_arch = "x86_64")]
    Mf,
}

#[implement(IClassFactory)]
struct ClassFactory {
    target: FactoryTarget,
}

impl ClassFactory {
    fn new(target: FactoryTarget) -> Self {
        lock_module();
        Self { target }
    }
}

impl Drop for ClassFactory {
    fn drop(&mut self) {
        unlock_module();
    }
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        riid: *const GUID,
        object: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        if object.is_null() || riid.is_null() {
            return Err(windows::Win32::Foundation::E_POINTER.into());
        }
        unsafe { *object = core::ptr::null_mut() };
        if outer.is_some() {
            return Err(windows::Win32::Foundation::CLASS_E_NOAGGREGATION.into());
        }
        let iid = unsafe { *riid };
        match self.target {
            FactoryTarget::DShow => dshow::create_filter(&iid, object),
            #[cfg(target_arch = "x86_64")]
            FactoryTarget::Mf => mf::create_activate(&iid, object),
        }
    }

    fn LockServer(&self, lock: BOOL) -> windows_core::Result<()> {
        if lock.as_bool() {
            lock_module();
        } else {
            unlock_module();
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(
    instance: HINSTANCE,
    reason: u32,
    _reserved: *mut c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        DLL_INSTANCE.store(instance.0 as usize, Ordering::Release);
    }
    BOOL(1)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if DLL_LOCKS.load(Ordering::Acquire) <= 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return windows::Win32::Foundation::E_POINTER;
    }
    unsafe { *ppv = core::ptr::null_mut() };
    let clsid = unsafe { *rclsid };
    let target = if clsid == dshow_clsid() {
        FactoryTarget::DShow
    } else {
        #[cfg(target_arch = "x86_64")]
        if clsid == mf_clsid() {
            FactoryTarget::Mf
        } else {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
    };
    let factory: IClassFactory = ClassFactory::new(target).into();
    let iid = unsafe { *riid };
    let hr = unsafe { factory.query(&iid, ppv) };
    if hr.is_err() {
        return E_NOINTERFACE;
    }
    S_OK
}
