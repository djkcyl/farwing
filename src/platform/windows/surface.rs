use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::platform::decoder::WindowsGpuVideoFrame;
use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIFactory1, IDXGIFactory6, IDXGIKeyedMutex,
    IDXGIResource,
};
use windows::core::Interface;

#[derive(Clone)]
pub(crate) struct D3D11SurfaceWriter {
    shared: Arc<D3D11Shared>,
}

pub(crate) struct D3D11Surface {
    _frame: Option<WindowsGpuVideoFrame>,
    _pool_lease: Option<PooledTextureLease>,
    visible_origin: (u32, u32),
    texture: ID3D11Texture2D,
    subresource: u32,
    desc: D3D11_TEXTURE2D_DESC,
    // Shader interpretation can differ from storage for CPU-produced packed YUV.
    pixel_format: DXGI_FORMAT,
    shared_handle: Option<isize>,
    shared: Arc<D3D11Shared>,
}

struct CpuTexturePool {
    key: (u32, u32, DXGI_FORMAT),
    idle: VecDeque<ID3D11Texture2D>,
}

struct PooledTextureLease {
    key: (u32, u32, DXGI_FORMAT),
    texture: Option<ID3D11Texture2D>,
    shared: Arc<D3D11Shared>,
}

impl Drop for PooledTextureLease {
    fn drop(&mut self) {
        if let Some(texture) = self.texture.take() {
            let mut pool = self
                .shared
                .upload_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = pool.as_mut()
                && current.key == self.key
                && current.idle.len() < 4
            {
                current.idle.push_back(texture);
            }
        }
    }
}

struct StagingRing {
    key: (
        u32,
        u32,
        windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ),
    slots: [ID3D11Texture2D; 3],
    next: usize,
}

struct D3D11Shared {
    adapter: u64,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    reported_format: Mutex<Option<windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT>>,
    /// 3-slot round-robin CPU-writable staging ring for `upload_planes` so
    /// `Map(D3D11_MAP_WRITE)` does not stall waiting on the previous frame's GPU
    /// `CopyResource` to retire.
    upload_staging: Mutex<Option<StagingRing>>,
    /// Small reusable GPU texture pool for software-decoded frames (prevents
    /// per-frame `CreateTexture2D` churn and 32-slot SRV VRAM pinning).
    upload_pool: Mutex<Option<CpuTexturePool>>,
}

pub(crate) fn acquire_texture_sync(sync: &IDXGIKeyedMutex, timeout_ms: u32) -> Result<()> {
    // AcquireSync returns positive WAIT_TIMEOUT/WAIT_ABANDONED values too;
    // the generated Result wrapper treats those as successful HRESULTs.
    let status = unsafe { (Interface::vtable(sync).AcquireSync)(sync.as_raw(), 0, timeout_ms) };
    if status != windows::core::HRESULT(0) {
        bail!("acquire shared video texture failed: {status:?}");
    }
    Ok(())
}

pub(crate) fn acquire_owned_texture_sync(
    texture: &ID3D11Texture2D,
    timeout_ms: u32,
) -> Result<Option<IDXGIKeyedMutex>> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        texture.GetDesc(&mut desc);
    }
    if desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32 == 0 {
        return Ok(None);
    }
    // Shared keyed resources require ownership even on their creating device.
    // The presenter may adopt the creating device for non-shared resources.
    let sync: IDXGIKeyedMutex = texture
        .cast()
        .context("query owning-device texture mutex")?;
    acquire_texture_sync(&sync, timeout_ms)?;
    Ok(Some(sync))
}

// The device is created with D3D11 multithread protection enabled. All immediate-context
// calls are serialized by the driver; format-reporting metadata uses a Mutex.
// The raw COM wrappers are reference-counted and remain alive through this Arc.
unsafe impl Send for D3D11Shared {}
unsafe impl Sync for D3D11Shared {}

impl std::fmt::Debug for D3D11Surface {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("D3D11Surface")
            .field("width", &self.desc.Width)
            .field("height", &self.desc.Height)
            .field("pixel_format", &self.pixel_format)
            .field("storage_format", &self.desc.Format)
            .finish_non_exhaustive()
    }
}

impl D3D11SurfaceWriter {
    /// Diagnostic inventory retains per-device creation errors and never falls
    /// back to a different adapter. IDD devices are display paths, not extra GPUs.
    pub(crate) fn diagnostic_adapters() -> Result<Vec<(String, Result<Self>)>> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut devices = Vec::new();
        for index in 0..64 {
            let adapter = match unsafe { factory.EnumAdapters1(index) } {
                Ok(adapter) => adapter,
                Err(error)
                    if error.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND =>
                {
                    break;
                }
                Err(error) => {
                    devices.push((format!("适配器枚举 {}", index + 1), Err(error.into())));
                    break;
                }
            };
            let desc = match unsafe { adapter.GetDesc1() } {
                Ok(desc) => desc,
                Err(error) => {
                    devices.push((format!("适配器 {}", index + 1), Err(error.into())));
                    continue;
                }
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || super::adapter_type::indirect(desc.AdapterLuid) == Some(true)
            {
                continue;
            }
            let name = String::from_utf16_lossy(
                &desc.Description[..desc
                    .Description
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(desc.Description.len())],
            );
            let label = if devices.iter().any(|(label, _)| label == &name) {
                format!("{name} · 适配器 {}", index + 1)
            } else {
                name
            };
            devices.push((label, Self::from_adapter(&adapter)));
        }
        Ok(devices)
    }
    pub(crate) fn new() -> Result<Self> {
        Self::available()?
            .into_iter()
            .next()
            .context("no usable D3D11 adapter")
    }

    pub(crate) fn available() -> Result<Vec<Self>> {
        let mut writers = Vec::new();
        for adapter in Self::adapters()? {
            match Self::from_adapter(&adapter) {
                Ok(writer) => writers.push(writer),
                Err(error) => tracing::debug!(%error, "D3D11 adapter unavailable"),
            }
        }
        if writers.is_empty() {
            bail!("no usable hardware D3D11 adapter");
        }
        Ok(writers)
    }

    pub(crate) fn adapter_ids() -> Result<Vec<u64>> {
        Self::adapters()?.iter().map(adapter_id).collect()
    }

    /// Lightweight GPU hardware fingerprint for persistent decoder probe cache
    /// invalidation (official 4.51 `0x180A84C50` pattern: vendor/device/desc/UMD version).
    pub(crate) fn hardware_adapter_fingerprints() -> Result<Vec<(u32, u32, String, u64)>> {
        let mut out = Vec::new();
        for adapter in Self::adapters()? {
            let desc = unsafe { adapter.GetDesc1()? };
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..end]);
            let driver_umd_version = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
                .map(|v| v as u64)
                .unwrap_or(0);
            out.push((desc.VendorId, desc.DeviceId, name, driver_umd_version));
        }
        Ok(out)
    }

    pub(crate) fn for_adapter(id: u64) -> Result<Self> {
        for adapter in Self::adapters()? {
            if adapter_id(&adapter)? == id {
                return Self::from_adapter(&adapter);
            }
        }
        bail!("requested D3D11 adapter {id:016x} is unavailable")
    }

    pub(crate) fn adapter_id(&self) -> u64 {
        self.shared.adapter
    }

    fn adapters() -> Result<Vec<IDXGIAdapter1>> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.context("enumerate D3D11 adapters")?;
        let preferred = factory.cast::<IDXGIFactory6>().ok();
        let mut adapters = Vec::new();
        for index in 0.. {
            let adapter: windows::core::Result<IDXGIAdapter1> = unsafe {
                match &preferred {
                    Some(factory) => factory
                        .EnumAdapterByGpuPreference(index, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE),
                    None => factory.EnumAdapters1(index),
                }
            };
            let Ok(adapter) = adapter else {
                break;
            };
            let desc = unsafe { adapter.GetDesc1()? };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || super::adapter_type::indirect(desc.AdapterLuid) == Some(true)
            {
                continue;
            }
            adapters.push(adapter);
        }
        Ok(adapters)
    }

    fn from_adapter(adapter: &IDXGIAdapter1) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let mut result = Ok(());
        for flags in [
            flags,
            windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(0),
        ] {
            device = None;
            context = None;
            result = unsafe {
                D3D11CreateDevice(
                    adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&raw mut device),
                    None,
                    Some(&raw mut context),
                )
            };
            if result.is_ok() {
                break;
            }
        }
        result.context("create D3D11 video device")?;
        let device = device.context("D3D11 did not return a device")?;
        let context = context.context("D3D11 did not return an immediate context")?;
        configure_device(&device, true);
        Ok(Self {
            shared: Arc::new(D3D11Shared {
                adapter: adapter_id(adapter)?,
                device,
                context,
                reported_format: Mutex::new(None),
                upload_staging: Mutex::new(None),
                upload_pool: Mutex::new(None),
            }),
        })
    }

    pub(crate) fn device_handle(&self) -> ID3D11Device {
        self.shared.device.clone()
    }

    pub(crate) fn create_renderer_device(&self) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        create_renderer_device(&self.shared.device)
    }

    pub(crate) fn supports_software_av1(&self, depth: u8, chroma: u8) -> bool {
        use crate::platform::decoder::{WindowsCpuFormat as F, WindowsCpuVideoFrame};
        let (format, len) = match (chroma, depth) {
            (1, 8) => (F::Nv12, 6),
            (1, 10) => (F::P010, 12),
            (3, 8) => (F::Ayuv, 16),
            (3, 10) => (F::Y410, 16),
            _ => return false,
        };
        self.upload_cpu(&WindowsCpuVideoFrame {
            pts: 0,
            width: 2,
            height: 2,
            coded_width: 2,
            coded_height: 2,
            format,
            data: bytes::Bytes::from(vec![0; len]),
        })
        .is_ok()
    }

    pub(crate) fn upload_cpu(
        &self,
        frame: &crate::platform::decoder::WindowsCpuVideoFrame,
    ) -> Result<D3D11Surface> {
        use crate::platform::decoder::WindowsCpuFormat;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT,
        };
        let (format, bytes, planar) = match frame.format {
            WindowsCpuFormat::Nv12 => (DXGI_FORMAT_NV12, 1, true),
            WindowsCpuFormat::P010 => (DXGI_FORMAT_P010, 2, true),
            WindowsCpuFormat::Ayuv => (DXGI_FORMAT_AYUV, 4, false),
            WindowsCpuFormat::Y410 => (DXGI_FORMAT_Y410, 4, false),
            WindowsCpuFormat::I444 => bail!("planar I444 is not a packed upload format"),
        };
        let (w, h) = (frame.coded_width, frame.coded_height);
        anyhow::ensure!(
            w > 0 && h > 0 && w >= frame.width && h >= frame.height,
            "invalid software video dimensions"
        );
        anyhow::ensure!(
            !planar || w % 2 == 0 && h % 2 == 0,
            "invalid planar upload alignment"
        );
        let pitch = w
            .checked_mul(bytes)
            .context("software video row overflow")?;
        let rows = if planar {
            h.checked_add(h / 2)
                .context("software video height overflow")?
        } else {
            h
        };
        let length = (pitch as usize)
            .checked_mul(rows as usize)
            .context("software video allocation overflow")?;
        anyhow::ensure!(
            frame.data.len() == length,
            "software video data length mismatch"
        );
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            // Packed CPU pixels only need a shader-readable bit layout; native
            // AYUV/Y410 video resources are optional even on modern adapters.
            Format: match format {
                DXGI_FORMAT_AYUV => DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_Y410 => DXGI_FORMAT_R10G10B10A2_UNORM,
                _ => format,
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let key = (desc.Width, desc.Height, desc.Format);
        let pooled = {
            let mut pool = self
                .shared
                .upload_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match pool.as_mut() {
                Some(current) if current.key == key => current.idle.pop_front(),
                _ => {
                    *pool = Some(CpuTexturePool {
                        key,
                        idle: VecDeque::with_capacity(4),
                    });
                    None
                }
            }
        };
        let texture = if planar {
            // Initial data for planar formats is driver dependent: AMD
            // integrated graphics create the texture and leave it zeroed, which
            // presents as a green picture. Mapped rows have one layout everywhere.
            self.upload_planes(&desc, pooled, &frame.data, pitch as usize)?
        } else if let Some(texture) = pooled {
            unsafe {
                self.shared.context.UpdateSubresource(
                    &texture,
                    0,
                    None,
                    frame.data.as_ptr().cast(),
                    pitch,
                    0,
                );
            }
            texture
        } else {
            let input = D3D11_SUBRESOURCE_DATA {
                pSysMem: frame.data.as_ptr().cast(),
                SysMemPitch: pitch,
                SysMemSlicePitch: 0,
            };
            let mut texture = None;
            unsafe {
                self.shared
                    .device
                    .CreateTexture2D(&desc, Some(&input), Some(&mut texture))
            }
            .context("upload software decoded video")?;
            texture.context("missing uploaded video texture")?
        };
        let lease = PooledTextureLease {
            key,
            texture: Some(texture.clone()),
            shared: Arc::clone(&self.shared),
        };
        Ok(D3D11Surface {
            texture,
            subresource: 0,
            desc,
            pixel_format: format,
            shared_handle: None,
            _frame: None,
            _pool_lease: Some(lease),
            visible_origin: (0, 0),
            shared: Arc::clone(&self.shared),
        })
    }

    /// Fills a planar texture through a mapped staging copy. `data` holds the
    /// luma rows followed by the chroma rows, all `pitch` bytes long.
    fn upload_planes(
        &self,
        desc: &D3D11_TEXTURE2D_DESC,
        pooled: Option<ID3D11Texture2D>,
        data: &[u8],
        pitch: usize,
    ) -> Result<ID3D11Texture2D> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
        };
        let (device, context) = (&self.shared.device, &self.shared.context);
        let texture = match pooled {
            Some(texture) => texture,
            None => {
                let mut texture = None;
                unsafe { device.CreateTexture2D(desc, None, Some(&mut texture)) }
                    .context("create software decoded video texture")?;
                texture.context("missing uploaded video texture")?
            }
        };
        // Round-robin 3-slot staging ring per device; avoids GPU-read stalls on Map(WRITE).
        let mut cached = self
            .shared
            .upload_staging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (desc.Width, desc.Height, desc.Format);
        let reusable = cached.as_ref().is_some_and(|ring| ring.key == key);
        if !reusable {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..*desc
            };
            let mut created = Vec::with_capacity(3);
            for _ in 0..3 {
                let mut staging = None;
                unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
                    .context("create software video staging texture")?;
                created.push(staging.context("missing software video staging texture")?);
            }
            let slots: [ID3D11Texture2D; 3] = created
                .try_into()
                .expect("created exactly 3 staging ring textures");
            *cached = Some(StagingRing {
                key,
                slots,
                next: 0,
            });
        }
        let ring = cached
            .as_mut()
            .context("missing software video staging ring")?;
        let slot = ring.next;
        ring.next = (ring.next + 1) % ring.slots.len();
        let staging = &ring.slots[slot];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped)) }
            .context("map software video staging texture")?;
        let row_pitch = mapped.RowPitch as usize;
        let valid = !mapped.pData.is_null() && row_pitch >= pitch;
        if valid {
            let target = mapped.pData.cast::<u8>();
            for (row, source) in data.chunks_exact(pitch).enumerate() {
                // The chroma plane follows the luma plane at the mapped stride.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        source.as_ptr(),
                        target.add(row * row_pitch),
                        pitch,
                    )
                };
            }
        }
        unsafe { context.Unmap(staging, 0) };
        anyhow::ensure!(valid, "invalid software video staging stride");
        unsafe { context.CopyResource(&texture, staging) };
        Ok(texture)
    }

    pub(crate) fn wrap_decoded_surface(&self, frame: WindowsGpuVideoFrame) -> Result<D3D11Surface> {
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.texture().GetDesc(&raw mut source_desc) };
        if !matches!(
            source_desc.Format,
            DXGI_FORMAT_NV12 | DXGI_FORMAT_P010 | DXGI_FORMAT_AYUV | DXGI_FORMAT_Y410
        ) {
            bail!(
                "Windows decoder returned unsupported D3D11 format {:?}",
                source_desc.Format
            );
        }
        let mut reported = self
            .shared
            .reported_format
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reported.replace(source_desc.Format) != Some(source_desc.Format) {
            tracing::info!(
                format = ?source_desc.Format,
                coded_width = source_desc.Width,
                coded_height = source_desc.Height,
                array_size = source_desc.ArraySize,
                bind_flags = source_desc.BindFlags,
                misc_flags = source_desc.MiscFlags,
                visible_x = frame.visible_x(),
                visible_y = frame.visible_y(),
                visible_width = frame.width(),
                visible_height = frame.height(),
                "Windows decoder output surface format changed"
            );
        }
        drop(reported);
        let source_is_shared =
            source_desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32 != 0;
        let shared_handle = if source_is_shared {
            let resource: IDXGIResource = frame
                .texture()
                .cast()
                .context("query decoder shared DXGI resource")?;
            Some(
                unsafe { resource.GetSharedHandle() }
                    .context("get decoder shared texture handle")?
                    .0 as isize,
            )
        } else {
            None
        };
        // Keep the decoder sample/subresource intact. The presenter adopts this
        // device for non-shared input (UU SelectRendererAllocator, 0x180C9AE80).
        Ok(D3D11Surface {
            texture: frame.texture().clone(),
            subresource: frame.subresource(),
            desc: source_desc,
            pixel_format: source_desc.Format,
            shared_handle,
            visible_origin: (frame.visible_x(), frame.visible_y()),
            _frame: Some(frame),
            _pool_lease: None,
            shared: Arc::clone(&self.shared),
        })
    }
}

fn adapter_id(adapter: &IDXGIAdapter1) -> Result<u64> {
    let id = unsafe { adapter.GetDesc1()? }.AdapterLuid;
    Ok((u64::from(id.HighPart as u32) << 32) | u64::from(id.LowPart))
}

fn create_renderer_device(
    decoder_device: &ID3D11Device,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let dxgi_device: IDXGIDevice = decoder_device.cast().context("query decoder DXGI device")?;
    let old_adapter = unsafe { dxgi_device.GetAdapter() }.context("get decoder DXGI adapter")?;
    let target_luid = unsafe { old_adapter.GetDesc() }.ok().map(|d| d.AdapterLuid);
    let device_removed = unsafe { decoder_device.GetDeviceRemovedReason().is_err() };
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let create_on = |adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter| {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        }
        .map(|()| (device, context))
    };
    let created = if !device_removed {
        create_on(&old_adapter)
    } else {
        Err(windows::core::Error::from(
            windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
        ))
    };
    let (device, context) = match created {
        Ok(pair) => pair,
        Err(_) => {
            // After GPU TDR, the old factory/adapter handle is stale. Re-enumerate
            // via a fresh DXGI factory matching the target LUID, falling back to
            // the first available hardware adapter if the LUID changed.
            let fresh_adapters = D3D11SurfaceWriter::adapters()?;
            let chosen = target_luid
                .and_then(|luid| {
                    fresh_adapters.iter().find(|a| {
                        unsafe { a.GetDesc1() }.ok().is_some_and(|d| {
                            d.AdapterLuid.LowPart == luid.LowPart
                                && d.AdapterLuid.HighPart == luid.HighPart
                        })
                    })
                })
                .or_else(|| fresh_adapters.first())
                .context("no hardware DXGI adapter available after device reset")?;
            let adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter = chosen.cast()?;
            create_on(&adapter)
                .context("create isolated D3D11 renderer device on refreshed DXGI adapter")?
        }
    };
    let device = device.context("D3D11 did not return an isolated renderer device")?;
    let context = context.context("D3D11 did not return an isolated renderer context")?;
    configure_device(&device, false);
    Ok((device, context))
}

fn configure_device(device: &ID3D11Device, limit_device_latency: bool) {
    if let Ok(multithread) = unsafe { device.GetImmediateContext() }
        .and_then(|context| context.cast::<ID3D11Multithread>())
    {
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
    }
    if let Ok(dxgi_device) = device.cast::<IDXGIDevice>()
        && let Err(error) = unsafe { dxgi_device.SetGPUThreadPriority(7) }
    {
        tracing::warn!(%error, "failed to apply the official DXGI GPU priority");
    }
    if limit_device_latency
        && let Ok(dxgi_device) = device.cast::<IDXGIDevice1>()
        && let Err(error) = unsafe { dxgi_device.SetMaximumFrameLatency(1) }
    {
        tracing::warn!(%error, "failed to apply the official decoder frame-latency limit");
    }
}

impl D3D11Surface {
    pub(crate) fn adapter_id(&self) -> u64 {
        self.shared.adapter
    }

    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub(crate) const fn subresource(&self) -> u32 {
        self.subresource
    }

    pub(crate) fn device(&self) -> &ID3D11Device {
        &self.shared.device
    }

    pub(crate) fn belongs_to_device(&self, device: &ID3D11Device) -> bool {
        Interface::as_raw(&self.shared.device) == Interface::as_raw(device)
    }

    pub(crate) const fn shared_handle(&self) -> Option<isize> {
        self.shared_handle
    }

    pub(crate) fn create_renderer_device(&self) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        create_renderer_device(&self.shared.device)
    }

    pub(crate) fn context(&self) -> &ID3D11DeviceContext {
        &self.shared.context
    }

    /// Allocation dimensions reported by the decoder texture. Hardware
    /// decoders may align these beyond the visible picture dimensions (for
    /// example a 1920x1200 picture in a 1920x1216 NV12 allocation).
    pub(crate) fn coded_size(&self) -> (u32, u32) {
        (self.desc.Width, self.desc.Height)
    }

    pub(crate) const fn visible_origin(&self) -> (u32, u32) {
        self.visible_origin
    }

    pub(crate) fn format(&self) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
        self.pixel_format
    }
}
