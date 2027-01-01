//! Virtual camera producer (writes NV12 frames into shared memory for either
//! the persistent Win11 Media Foundation virtual camera or the DirectShow filter).
//!
//! Only one viewer screen owns the virtual camera at any time; enabling it on another
//! screen cleanly takes over ownership so multiple screens never fight over the same stream.

use super::vcam_install::{VcamBackend, installed_backend, is_runtime_ready};
use anyhow::{Context, Result};
use core::ffi::c_void;
use openuuyc_vcam_protocol as proto;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::PCWSTR;

static ACTIVE_OWNER: AtomicU64 = AtomicU64::new(0);
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn allocate_owner_id() -> u64 {
    NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn claim_owner(owner_id: u64) {
    ACTIVE_OWNER.store(owner_id, Ordering::Release);
}

pub(crate) fn is_owner(owner_id: u64) -> bool {
    ACTIVE_OWNER.load(Ordering::Acquire) == owner_id
}

pub(crate) fn release_owner(owner_id: u64) {
    let _ = ACTIVE_OWNER.compare_exchange(owner_id, 0, Ordering::AcqRel, Ordering::Acquire);
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

struct ShmWriter {
    mapping: HANDLE,
    view: *mut u8,
    pid: u32,
}

impl ShmWriter {
    fn create_local(name: &str) -> Result<Self> {
        let wide = to_wide(name);
        let size_hi = ((proto::TOTAL_SHM_SIZE as u64) >> 32) as u32;
        let size_lo = (proto::TOTAL_SHM_SIZE as u64 & 0xFFFF_FFFF) as u32;
        let mapping = unsafe {
            CreateFileMappingW(
                HANDLE(-1isize as *mut c_void),
                None,
                PAGE_READWRITE,
                size_hi,
                size_lo,
                PCWSTR(wide.as_ptr()),
            )
        }
        .with_context(|| format!("创建虚拟摄像头共享内存失败：{name}"))?;
        let view =
            unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, proto::TOTAL_SHM_SIZE) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            anyhow::bail!("映射虚拟摄像头共享内存失败：{name}");
        }
        unsafe {
            proto::init_header(view.Value.cast());
        }
        Ok(Self {
            mapping,
            view: view.Value.cast(),
            pid: unsafe { GetCurrentProcessId() },
        })
    }

    fn open_existing(name: &str) -> Option<Self> {
        let wide = to_wide(name);
        let mapping =
            unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(wide.as_ptr())) }
                .ok()?;
        let view =
            unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, proto::TOTAL_SHM_SIZE) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(mapping) };
            return None;
        }
        Some(Self {
            mapping,
            view: view.Value.cast(),
            pid: unsafe { GetCurrentProcessId() },
        })
    }

    fn write(&self, width: u32, height: u32, fps_num: u32, fps_den: u32, nv12: &[u8]) {
        let now_ms = unsafe { GetTickCount64() };
        let timestamp_100ns = (now_ms as i64).saturating_mul(10_000);
        unsafe {
            proto::write_nv12_frame(
                self.view,
                self.pid,
                width,
                height,
                fps_num,
                fps_den,
                timestamp_100ns,
                now_ms,
                nv12,
            );
        }
    }
}

impl Drop for ShmWriter {
    fn drop(&mut self) {
        if !self.view.is_null() {
            unsafe {
                proto::clear_active(self.view, self.pid);
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view.cast(),
                });
            }
        }
        if !self.mapping.is_invalid() {
            let _ = unsafe { CloseHandle(self.mapping) };
        }
    }
}

/// Feeds frames to the persistent Win11 System-lifetime Media Foundation virtual camera.
/// Windows Camera Frame Server (`LOCAL SERVICE`) creates `Global\OpenUUYC.VirtualCamera.v1.Shared`
/// with interactive-user write permissions as soon as any app opens `OpenUUYC Camera`.
struct MfSharedFeed {
    shm: Option<ShmWriter>,
    last_open_attempt: Instant,
}

impl MfSharedFeed {
    fn start() -> Self {
        let shm = ShmWriter::open_existing(proto::GLOBAL_SHARED_SHM_NAME);
        tracing::info!(
            shm = proto::GLOBAL_SHARED_SHM_NAME,
            mapped = shm.is_some(),
            "Win11 MF virtual camera feed started"
        );
        Self {
            shm,
            last_open_attempt: Instant::now() - Duration::from_secs(1),
        }
    }

    fn write(&mut self, width: u32, height: u32, fps_num: u32, fps_den: u32, nv12: &[u8]) {
        if self.shm.is_none() && self.last_open_attempt.elapsed() >= Duration::from_millis(150) {
            self.last_open_attempt = Instant::now();
            self.shm = ShmWriter::open_existing(proto::GLOBAL_SHARED_SHM_NAME);
            if self.shm.is_some() {
                tracing::info!(
                    shm = proto::GLOBAL_SHARED_SHM_NAME,
                    "attached to Win11 MF virtual camera shared memory"
                );
            }
        }
        if let Some(shm) = &self.shm {
            shm.write(width, height, fps_num, fps_den, nv12);
        }
    }
}

enum BackendSession {
    MediaFoundation(MfSharedFeed),
    DirectShow(ShmWriter),
}

pub(crate) struct VirtualCameraSender {
    owner_id: u64,
    backend: VcamBackend,
    session: BackendSession,
}

impl VirtualCameraSender {
    pub fn start(owner_id: u64) -> Result<Self> {
        let Some(backend) = installed_backend() else {
            anyhow::bail!("尚未安装虚拟摄像头组件，请先在控制中心「设置 → 服务管理」中安装");
        };
        if !is_runtime_ready(backend) {
            anyhow::bail!(
                "虚拟摄像头组件需要更新，请先在控制中心「设置 → 服务管理」中更新后再开启"
            );
        }
        claim_owner(owner_id);
        let session = match backend {
            VcamBackend::MediaFoundation => BackendSession::MediaFoundation(MfSharedFeed::start()),
            VcamBackend::DirectShow => {
                let writer = ShmWriter::create_local(proto::LOCAL_SHM_NAME)?;
                tracing::info!("DirectShow virtual camera producer started");
                BackendSession::DirectShow(writer)
            }
        };
        Ok(Self {
            owner_id,
            backend,
            session,
        })
    }

    pub fn backend(&self) -> VcamBackend {
        self.backend
    }

    pub fn still_owner(&self) -> bool {
        is_owner(self.owner_id)
    }

    pub fn submit_nv12(
        &mut self,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
        nv12: &[u8],
    ) {
        if !self.still_owner() {
            return;
        }
        match &mut self.session {
            BackendSession::MediaFoundation(mf) => mf.write(width, height, fps_num, fps_den, nv12),
            BackendSession::DirectShow(ds) => ds.write(width, height, fps_num, fps_den, nv12),
        }
    }
}

impl Drop for VirtualCameraSender {
    fn drop(&mut self) {
        release_owner(self.owner_id);
    }
}
