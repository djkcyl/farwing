use crate::platform::windows::host_service::{pipe, resident, user_backend, vault};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    Win32::{Foundation::*, System::Services::*},
    core::{PWSTR, w},
};
static STOP: AtomicBool = AtomicBool::new(false);

pub(crate) fn run() -> Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(w!("FarwingHostService").as_ptr().cast_mut()),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())?;
    }
    Ok(())
}
unsafe extern "system" fn control(
    code: u32,
    _event: u32,
    _data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Release);
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}
unsafe extern "system" fn main(_argc: u32, _argv: *mut PWSTR) {
    let result = (|| -> Result<()> {
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(w!("FarwingHostService"), Some(control), None)?
        };
        let mut state = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: SERVICE_RUNNING,
            dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            ..Default::default()
        };
        unsafe {
            SetServiceStatus(handle, &state)?;
        }
        let result = serve();
        state.dwCurrentState = SERVICE_STOPPED;
        state.dwControlsAccepted = 0;
        state.dwWin32ExitCode = if result.is_ok() {
            0
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        };
        state.dwServiceSpecificExitCode = if result.is_ok() { 0 } else { 1 };
        unsafe {
            SetServiceStatus(handle, &state)?;
        }
        result
    })();
    if let Err(error) = result {
        tracing::error!(%error,"input service stopped");
    }
}
fn serve() -> Result<()> {
    // The background host runs as LocalService with the service's own SID.
    if let Err(error) = vault::admit_host() {
        tracing::warn!(error = %format!("{error:#}"), "vault access for the background host not set");
    }
    std::thread::scope(|scope| {
        let users = scope.spawn(|| user_backend::supervise(|| !STOP.load(Ordering::Acquire)));
        let residents = scope.spawn(|| {
            let result = resident::supervise(|| !STOP.load(Ordering::Acquire));
            if result.is_err() {
                STOP.store(true, Ordering::Release);
            }
            result
        });
        let captures = scope.spawn(|| {
            let result =
                crate::platform::windows::capture_service::serve(|| !STOP.load(Ordering::Acquire));
            if result.is_err() {
                STOP.store(true, Ordering::Release);
            }
            result
        });
        let result = serve_input();
        STOP.store(true, Ordering::Release);
        let capture_result = captures
            .join()
            .map_err(|_| anyhow::anyhow!("采集服务线程异常"))?;
        let resident_result = residents
            .join()
            .map_err(|_| anyhow::anyhow!("后台服务线程异常"))?;
        result
            .and(
                users
                    .join()
                    .map_err(|_| anyhow::anyhow!("用户后台守护线程异常"))?,
            )
            .and(capture_result)
            .and(resident_result)
    })
}
fn serve_input() -> Result<()> {
    while !STOP.load(Ordering::Acquire) {
        let pipe = pipe::Pipe::server(&pipe::NAME, true)?;
        if pipe.accept(|| !STOP.load(Ordering::Acquire)).is_err() {
            continue;
        }
        if let Err(error) =
            crate::features::host::input::broker::serve(pipe, || !STOP.load(Ordering::Acquire))
        {
            tracing::warn!(%error,"input service connection ended");
        }
    }
    Ok(())
}
