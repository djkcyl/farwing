//! Process-bound recovery guard primitives. No display policy lives here.
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        System::Threading::*,
    },
    core::{PCWSTR, w},
};

pub(crate) struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
pub(crate) struct Serial(Handle);
impl Serial {
    pub fn acquire() -> Result<Self> {
        let handle = unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            // Grant SYSTEM and Administrators full access and Authenticated Users
            // SYNCHRONIZE | MUTEX_MODIFY_STATE (0x00100001) so portable user processes
            // and the SYSTEM host resident serialize cleanly without ERROR_ACCESS_DENIED.
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100001;;;AU)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let security = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            // Request only SYNCHRONIZE | MUTEX_MODIFY_STATE (0x00100001) so opening an
            // existing mutex created by SYSTEM succeeds for Authenticated Users under
            // the DACL above (CreateMutexW implicitly asks for MUTEX_ALL_ACCESS).
            const MUTEX_LOCK_ACCESS: u32 = 0x0010_0001;
            let created = CreateMutexExW(
                Some(&security),
                w!("Global\\OpenUUYC.DisplayMutation"),
                0,
                MUTEX_LOCK_ACCESS,
            )
            .or_else(|error| {
                if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    CreateMutexExW(
                        Some(&security),
                        w!("Local\\OpenUUYC.DisplayMutation"),
                        0,
                        MUTEX_LOCK_ACCESS,
                    )
                } else {
                    Err(error)
                }
            });
            LocalFree(Some(HLOCAL(descriptor.0)));
            Handle(created?)
        };
        let result = unsafe { WaitForSingleObject(handle.0, INFINITE) };
        ensure!(
            result == WAIT_OBJECT_0 || result == WAIT_ABANDONED,
            "无法取得显示操作锁"
        );
        Ok(Self(handle))
    }
}
impl Drop for Serial {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(self.0.0) };
    }
}
pub(crate) fn birth(handle: HANDLE) -> Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}
pub(crate) fn current_birth() -> Result<u64> {
    birth(unsafe { GetCurrentProcess() })
}
pub(crate) fn owner_alive(pid: u32, created: u64) -> Result<bool> {
    let handle = match unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    } {
        Ok(handle) => Handle(handle),
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(birth(handle.0)? == created && !exited(&handle, 0)?)
}
pub(crate) fn parent(pid: u32, created: u64) -> Result<Handle> {
    let handle = Handle(
        unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .context("无法打开显示拥有者进程")?,
    );
    ensure!(birth(handle.0)? == created, "显示拥有者进程已更换");
    Ok(handle)
}
pub(crate) fn exited(handle: &Handle, timeout: u32) -> Result<bool> {
    let result = unsafe { WaitForSingleObject(handle.0, timeout) };
    ensure!(
        result == WAIT_OBJECT_0 || result == WAIT_TIMEOUT,
        "无法等待显示拥有者进程"
    );
    Ok(result == WAIT_OBJECT_0)
}
fn event_name(token: &str) -> Vec<u16> {
    format!("Local\\OpenUUYC.DisplayRecovery.{token}")
        .encode_utf16()
        .chain(Some(0))
        .collect()
}
pub(crate) fn start_guard(token: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let name = event_name(token);
    let ready = Handle(unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) }?);
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(["display-recovery", token])
        .creation_flags(0x08000000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let result = unsafe { WaitForSingleObject(ready.0, 10000) };
    if result != WAIT_OBJECT_0 {
        let status = child.try_wait()?;
        anyhow::bail!("显示恢复守护未就绪：{status:?}");
    }
    Ok(())
}
pub(crate) fn ready(token: &str) -> Result<()> {
    let name = event_name(token);
    let event = Handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) }?);
    unsafe { SetEvent(event.0) }?;
    Ok(())
}

/// Milliseconds since boot, the clock persisted recovery backoff is kept in.
pub(crate) fn ticks() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}
