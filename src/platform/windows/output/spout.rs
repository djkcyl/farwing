//! Pure-Rust Spout2 sender over D3D11 legacy shared textures (`DXGI_FORMAT_B8G8R8A8_UNORM`).
//!
//! Zero external DLLs or UAC required. Compatible with `obs-spout2-plugin`, TouchDesigner,
//! Resolume, vMix, and other Spout 2.007 receivers.

use anyhow::{Context, Result, ensure};
use core::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIResource;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

const SPOUT_MAX_SENDERS: usize = 256;
const SPOUT_NAME_LEN: usize = 256;
const SPOUT_NAMES_MAP_BYTES: usize = SPOUT_MAX_SENDERS * SPOUT_NAME_LEN;
const SPOUT_SENDER_NAMES_MAP: &str = "SpoutSenderNames";
const SPOUT_SENDER_NAMES_MUTEX: &str = "SpoutSenderNames_mutex";
const SPOUT_ACTIVE_SENDER_MAP: &str = "ActiveSenderName";

/// Exact Spout 2.007 `SharedTextureInfo` binary layout (280 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct SharedTextureInfo {
    share_handle: u32,
    width: u32,
    height: u32,
    format: u32,
    usage: u32,
    description: [u8; 256],
    partner_id: u32,
}

const _: () = assert!(core::mem::size_of::<SharedTextureInfo>() == 280);

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

struct MappedMemory {
    handle: HANDLE,
    view: *mut u8,
    size: usize,
}

impl MappedMemory {
    fn open_or_create(name: &str, size: usize) -> Result<Self> {
        let wide = to_wide(name);
        let size_hi = ((size as u64) >> 32) as u32;
        let size_lo = (size as u64 & 0xFFFF_FFFF) as u32;
        let handle = unsafe {
            CreateFileMappingW(
                HANDLE(-1isize as *mut c_void),
                None,
                PAGE_READWRITE,
                size_hi,
                size_lo,
                PCWSTR(wide.as_ptr()),
            )
        }
        .with_context(|| format!("create Spout shared memory `{name}`"))?;
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(handle) };
            anyhow::bail!("map Spout shared memory `{name}` failed");
        }
        Ok(Self {
            handle,
            view: view.Value.cast(),
            size,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.view, self.size) }
    }
}

impl Drop for MappedMemory {
    fn drop(&mut self) {
        if !self.view.is_null() {
            let _ = unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view.cast(),
                })
            };
        }
        if !self.handle.is_invalid() {
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

struct NamedMutex(HANDLE);

impl NamedMutex {
    fn open_or_create(name: &str) -> Result<Self> {
        let wide = to_wide(name);
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .with_context(|| format!("create Spout mutex `{name}`"))?;
        Ok(Self(handle))
    }

    fn lock(&self, timeout_ms: u32) -> Option<MutexGuard<'_>> {
        let wait = unsafe { WaitForSingleObject(self.0, timeout_ms) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(MutexGuard(self))
        } else {
            None
        }
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct MutexGuard<'a>(&'a NamedMutex);

impl Drop for MutexGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(self.0.0) };
    }
}

fn sanitize_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut name: String = trimmed
        .chars()
        .filter(|&c| c != '\0' && c != '\\' && c != '/')
        .take(200)
        .collect();
    if name.is_empty() {
        name = "OpenUUYC".to_owned();
    }
    name
}

fn encode_name_slot(name: &str) -> [u8; SPOUT_NAME_LEN] {
    let mut buf = [0u8; SPOUT_NAME_LEN];
    let bytes = name.as_bytes();
    let n = bytes.len().min(SPOUT_NAME_LEN - 1);
    buf[..n].copy_from_slice(&bytes[..n]);
    buf
}

fn register_sender_name(name: &str) -> Result<(MappedMemory, Option<MappedMemory>)> {
    let mutex = NamedMutex::open_or_create(SPOUT_SENDER_NAMES_MUTEX)?;
    let _guard = mutex
        .lock(100)
        .context("lock SpoutSenderNames mutex timed out")?;
    let mut map = MappedMemory::open_or_create(SPOUT_SENDER_NAMES_MAP, SPOUT_NAMES_MAP_BYTES)?;
    let target = encode_name_slot(name);
    let data = map.as_mut_slice();
    let mut empty_slot = None;
    let mut already_present = false;
    for i in 0..SPOUT_MAX_SENDERS {
        let slot = &data[i * SPOUT_NAME_LEN..(i + 1) * SPOUT_NAME_LEN];
        if slot == target {
            already_present = true;
            break;
        }
        if slot[0] == 0 && empty_slot.is_none() {
            empty_slot = Some(i);
        }
    }
    if !already_present {
        let idx = empty_slot.context("SpoutSenderNames table is full")?;
        data[idx * SPOUT_NAME_LEN..(idx + 1) * SPOUT_NAME_LEN].copy_from_slice(&target);
    }
    // Keep ActiveSenderName mapped for the sender lifetime so late-starting receivers
    // still observe it even if no other Spout process existed before us.
    let active = MappedMemory::open_or_create(SPOUT_ACTIVE_SENDER_MAP, SPOUT_NAME_LEN).ok();
    let mut active = active;
    if let Some(active_map) = active.as_mut() {
        let slice = active_map.as_mut_slice();
        if slice[0] == 0 {
            slice.copy_from_slice(&target);
        }
    }
    Ok((map, active))
}

fn unregister_sender_name(name: &str) {
    let Ok(mutex) = NamedMutex::open_or_create(SPOUT_SENDER_NAMES_MUTEX) else {
        return;
    };
    let Some(_guard) = mutex.lock(100) else {
        return;
    };
    let Ok(mut map) = MappedMemory::open_or_create(SPOUT_SENDER_NAMES_MAP, SPOUT_NAMES_MAP_BYTES)
    else {
        return;
    };
    let target = encode_name_slot(name);
    let data = map.as_mut_slice();
    for i in 0..SPOUT_MAX_SENDERS {
        let slot = &mut data[i * SPOUT_NAME_LEN..(i + 1) * SPOUT_NAME_LEN];
        if slot == target {
            slot.fill(0);
            break;
        }
    }
    if let Ok(mut active) = MappedMemory::open_or_create(SPOUT_ACTIVE_SENDER_MAP, SPOUT_NAME_LEN) {
        let slice = active.as_mut_slice();
        if slice == target {
            // Pick another active sender if one exists, otherwise clear.
            slice.fill(0);
            for i in 0..SPOUT_MAX_SENDERS {
                let slot = &data[i * SPOUT_NAME_LEN..(i + 1) * SPOUT_NAME_LEN];
                if slot[0] != 0 {
                    slice.copy_from_slice(slot);
                    break;
                }
            }
        }
    }
}

pub(crate) struct SpoutSender {
    name: String,
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    info_map: MappedMemory,
    // Keep global Spout name tables alive while this sender is active.
    _names_map: MappedMemory,
    _active_map: Option<MappedMemory>,
    frame_mutex: NamedMutex,
    registered: bool,
}

impl SpoutSender {
    pub fn new(device: &ID3D11Device, name: &str, width: u32, height: u32) -> Result<Self> {
        ensure!(width > 0 && height > 0, "invalid Spout texture size");
        let name = sanitize_name(name);
        let (texture, rtv, share_handle) = create_shared_texture(device, width, height)?;
        let mut info_map =
            MappedMemory::open_or_create(&name, core::mem::size_of::<SharedTextureInfo>())?;
        let frame_mutex = NamedMutex::open_or_create(&format!("{name}_DirectX11_Mutex"))?;
        write_info(&mut info_map, share_handle, width, height);
        let (names_map, active_map) = register_sender_name(&name)?;
        tracing::info!(sender = %name, width, height, "Spout2 sender started");
        Ok(Self {
            name,
            width,
            height,
            texture,
            rtv,
            info_map,
            _names_map: names_map,
            _active_map: active_map,
            frame_mutex,
            registered: true,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn ensure_size(&mut self, device: &ID3D11Device, width: u32, height: u32) -> Result<()> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        ensure!(width > 0 && height > 0, "invalid Spout texture size");
        let _guard = self.frame_mutex.lock(16);
        let (texture, rtv, share_handle) = create_shared_texture(device, width, height)?;
        self.texture = texture;
        self.rtv = rtv;
        self.width = width;
        self.height = height;
        write_info(&mut self.info_map, share_handle, width, height);
        tracing::info!(sender = %self.name, width, height, "Spout2 sender resized");
        Ok(())
    }

    /// Execute `draw` targeting the shared BGRA8 texture while holding the Spout frame mutex,
    /// then flush the D3D11 context so receivers observe the completed frame.
    pub fn render_and_publish(
        &self,
        context: &ID3D11DeviceContext,
        draw: impl FnOnce(&ID3D11RenderTargetView) -> Result<()>,
    ) -> Result<()> {
        let Some(_guard) = self.frame_mutex.lock(8) else {
            return Ok(());
        };
        draw(&self.rtv)?;
        unsafe { context.Flush() };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spout_name_table_register_and_unregister() {
        let test_name = format!("OpenUUYC-UnitTest-{}", std::process::id());
        let (_names_keepalive, _active_keepalive) =
            register_sender_name(&test_name).expect("register Spout name");
        let mut map =
            MappedMemory::open_or_create(SPOUT_SENDER_NAMES_MAP, SPOUT_NAMES_MAP_BYTES).unwrap();
        let target = encode_name_slot(&test_name);
        let found = map
            .as_mut_slice()
            .chunks_exact(SPOUT_NAME_LEN)
            .any(|slot| slot == target);
        assert!(
            found,
            "registered sender name must be present in SpoutSenderNames"
        );
        unregister_sender_name(&test_name);
        let still_found = map
            .as_mut_slice()
            .chunks_exact(SPOUT_NAME_LEN)
            .any(|slot| slot == target);
        assert!(!still_found, "unregistered sender name must be removed");
    }
}

impl Drop for SpoutSender {
    fn drop(&mut self) {
        if self.registered {
            unregister_sender_name(&self.name);
            tracing::info!(sender = %self.name, "Spout2 sender stopped");
        }
    }
}

fn create_shared_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView, u32)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .context("create Spout2 shared D3D11 texture")?;
    let texture = texture.context("missing Spout2 shared texture")?;
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv)) }
        .context("create Spout2 RTV")?;
    let rtv = rtv.context("missing Spout2 RTV")?;
    let dxgi: IDXGIResource = texture
        .cast()
        .context("cast Spout2 texture to IDXGIResource")?;
    let handle = unsafe { dxgi.GetSharedHandle() }.context("query Spout2 legacy shared handle")?;
    let share_handle = handle.0 as usize as u32;
    ensure!(share_handle != 0, "Spout2 shared handle is zero");
    Ok((texture, rtv, share_handle))
}

fn write_info(map: &mut MappedMemory, share_handle: u32, width: u32, height: u32) {
    let mut info = SharedTextureInfo {
        share_handle,
        width,
        height,
        format: DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        usage: 0,
        description: [0; 256],
        partner_id: 0,
    };
    let desc = b"OpenUUYC Spout2";
    info.description[..desc.len()].copy_from_slice(desc);
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const SharedTextureInfo).cast::<u8>(),
            core::mem::size_of::<SharedTextureInfo>(),
        )
    };
    map.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
}
