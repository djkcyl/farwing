//! Reserve one online connection per profile and device across local processes.
use anyhow::Result;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "host")]
pub(crate) use super::host_service::presence::*;

// This mutex is never acquired: its HANDLE only reserves the object name.
pub(crate) struct Reservation {
    _handle: super::Handle,
}
unsafe impl Send for Reservation {}

pub(crate) async fn reserve(key: &str, cancel: &CancellationToken) -> Result<Option<Reservation>> {
    loop {
        use windows::{
            Win32::{
                Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
                System::Threading::CreateMutexW,
            },
            core::PCWSTR,
        };
        let name: Vec<u16> = crate::product::global_object(&format!("Presence.{key}"))
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let handle = Reservation {
            _handle: super::Handle(unsafe {
                CreateMutexW(None, false, PCWSTR(name.as_ptr()))?
            }),
        };
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return Ok(Some(handle));
        }
        drop(handle);
        tokio::select! { _ = cancel.cancelled() => return Ok(None), _ = tokio::time::sleep(Duration::from_millis(100)) => () }
    }
}
