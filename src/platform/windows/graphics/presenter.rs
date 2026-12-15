//! D3D11 egui composition shared by the device center and playback windows.
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;
use winit::dpi::PhysicalSize;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::{content, readiness, visibility};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiFrame {
    Presented,
    Unchanged,
    Pending,
    Deferred,
}
impl UiFrame {
    pub fn ready(self) -> bool {
        matches!(self, Self::Presented | Self::Unchanged)
    }
    pub fn presented(self) -> bool {
        self == Self::Presented
    }
}

pub(crate) struct UiPresenter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    target: Option<ID3D11RenderTargetView>,
    backbuffer: Option<ID3D11Texture2D>,
    renderer: egui_directx11::Renderer,
    size: PhysicalSize<u32>,
    requested_size: PhysicalSize<u32>,
    window: HWND,
    deferred: bool,
    // Keep the entire composition tree alive until its swap chain is released.
    composition: IDCompositionDevice,
    composition_target: Option<IDCompositionTarget>,
    visual: IDCompositionVisual,
    pending_output: Option<egui_directx11::RendererOutput>,
    pending_present: bool,
    attached: bool,
    content: Option<content::Content>,
    readiness: readiness::Readiness,
}

impl UiPresenter {
    pub(crate) fn new(
        window: &Window,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self> {
        let size = nonzero_size(window.inner_size());
        let hwnd = window_hwnd(window)?;
        let surface = Surface::new(&device, hwnd, size)?;
        let renderer = egui_directx11::Renderer::new(&device)?;
        Ok(Self {
            device,
            context,
            swap_chain: surface.swap_chain,
            target: Some(surface.target),
            backbuffer: Some(surface.backbuffer),
            renderer,
            size,
            requested_size: size,
            window: hwnd,
            deferred: false,
            composition: surface.composition,
            composition_target: Some(surface.composition_target),
            visual: surface.visual,
            pending_output: None,
            pending_present: false,
            attached: false,
            content: None,
            readiness: surface.readiness,
        })
    }

    /// After the GPU device was lost (a driver reset): a new device on the
    /// same adapter, a new swap chain and composition tree, and egui's
    /// textures made again. The window keeps drawing instead of failing on
    /// every frame.
    fn rebuild(&mut self) -> Result<()> {
        let luid = self
            .device
            .cast::<IDXGIDevice>()
            .ok()
            .and_then(|device| unsafe { device.GetAdapter() }.ok())
            .and_then(|adapter| unsafe { adapter.GetDesc() }.ok())
            .map(|desc| desc.AdapterLuid);
        let (device, context) = replacement_device(luid)?;
        let renderer = self.renderer.rebuilt(&device)?;
        // A window takes one composition target at a time: the old tree goes first.
        unsafe {
            let _ = self.visual.SetContent(None::<&windows::core::IUnknown>);
            if let Some(target) = self.composition_target.take() {
                let _ = target.SetRoot(None::<&IDCompositionVisual>);
            }
            let _ = self.composition.Commit();
        }
        self.target.take();
        self.backbuffer.take();
        let surface = Surface::new(&device, self.window, self.requested_size)?;
        self.device = device;
        self.context = context;
        self.renderer = renderer;
        self.swap_chain = surface.swap_chain;
        self.target = Some(surface.target);
        self.backbuffer = Some(surface.backbuffer);
        self.composition = surface.composition;
        self.composition_target = Some(surface.composition_target);
        self.visual = surface.visual;
        self.readiness = surface.readiness;
        self.size = self.requested_size;
        self.pending_present = false;
        self.attached = false;
        self.content = None;
        tracing::info!("UI layer rebuilt after the GPU device was lost");
        Ok(())
    }
}

/// A composition swap chain for `hwnd` and its visual tree.
struct Surface {
    swap_chain: IDXGISwapChain1,
    readiness: readiness::Readiness,
    composition: IDCompositionDevice,
    composition_target: IDCompositionTarget,
    visual: IDCompositionVisual,
    backbuffer: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
}

impl Surface {
    fn new(device: &ID3D11Device, hwnd: HWND, size: PhysicalSize<u32>) -> Result<Self> {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi.GetAdapter() }?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.width,
            Height: size.height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            ..Default::default()
        };
        let swap_chain =
            unsafe { factory.CreateSwapChainForComposition(device, &desc, None::<&IDXGIOutput>) }
                .context("create independent UI composition swap chain")?;
        let readiness = readiness::Readiness::new(&swap_chain)?;
        let composition: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi) }?;
        let composition_target = unsafe { composition.CreateTargetForHwnd(hwnd, true) }?;
        let visual = unsafe { composition.CreateVisual() }?;
        unsafe {
            visual.SetContent(&swap_chain)?;
        }
        let (backbuffer, target) = create_backbuffer(device, &swap_chain)?;
        Ok(Self {
            swap_chain,
            readiness,
            composition,
            composition_target,
            visual,
            backbuffer,
            target,
        })
    }
}

/// A device for the UI after a driver reset: on the adapter `luid` when it
/// is still there, else the default one.
fn replacement_device(
    luid: Option<windows::Win32::Foundation::LUID>,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    use windows::Win32::Graphics::Direct3D::*;
    let adapter = luid.and_then(|luid| unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        (0..64)
            .map_while(|index| factory.EnumAdapters1(index).ok())
            .find(|adapter| {
                adapter.GetDesc1().is_ok_and(|desc| {
                    desc.AdapterLuid.LowPart == luid.LowPart
                        && desc.AdapterLuid.HighPart == luid.HighPart
                })
            })
    });
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter
                .as_ref()
                .map(|a| a.cast::<IDXGIAdapter>())
                .transpose()?
                .as_ref(),
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((
        device.context("D3D11 did not return a UI device")?,
        context.context("D3D11 did not return a UI context")?,
    ))
}

#[cfg(feature = "publish")]
impl UiPresenter {
    /// The device the window draws with.
    pub(crate) fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// `view` (a texture on this device) as an egui texture.
    pub(crate) fn register_texture(&mut self, view: ID3D11ShaderResourceView) -> egui::TextureId {
        self.renderer.register_user_texture(view)
    }

    pub(crate) fn unregister_texture(&mut self, id: egui::TextureId) {
        self.renderer.unregister_user_texture(id);
    }
}

impl UiPresenter {
    pub(crate) fn resize(&mut self, size: PhysicalSize<u32>) -> Result<()> {
        if size.width > 0 && size.height > 0 {
            self.requested_size = size;
        }
        Ok(())
    }

    fn resize_ready(&mut self) -> Result<()> {
        let size = self.requested_size;
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
        self.target.take();
        self.backbuffer.take();
        self.pending_present = false;
        self.content = None;
        unsafe {
            self.swap_chain.ResizeBuffers(
                2,
                size.width,
                size.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
            )
        }
        .context("resize UI composition swap chain")?;
        let (buffer, target) = create_backbuffer(&self.device, &self.swap_chain)?;
        self.backbuffer = Some(buffer);
        self.target = Some(target);
        self.size = size;
        Ok(())
    }

    pub(crate) fn render(
        &mut self,
        context: &egui::Context,
        output: egui_directx11::RendererOutput,
        transparent: bool,
    ) -> Result<UiFrame> {
        match self.render_frame(context, output, transparent) {
            Err(error)
                if crate::platform::windows::swapchain::is_device_lost(&error)
                    || unsafe { self.device.GetDeviceRemovedReason() }.is_err() =>
            {
                tracing::warn!(error = %format!("{error:#}"), "UI device lost; rebuilding the UI layer");
                self.rebuild()?;
                context.request_repaint();
                Ok(UiFrame::Pending)
            }
            result => result,
        }
    }

    fn render_frame(
        &mut self,
        context: &egui::Context,
        output: egui_directx11::RendererOutput,
        transparent: bool,
    ) -> Result<UiFrame> {
        self.defer_output(output);
        let deferred = self.attached && !visibility::drawable(self.window);
        if deferred != self.deferred {
            self.deferred = deferred;
            tracing::debug!(deferred, "UI presentation visibility changed");
        }
        if deferred {
            return Ok(UiFrame::Deferred);
        }
        let resized = self.requested_size != self.size;
        if resized {
            // A frame not yet submitted at the old size is obsolete. Keep the
            // acquired readiness permit and every pending texture delta.
            self.pending_present = false;
        }
        let mut presented = false;
        if self.pending_present {
            if !self.try_present()? {
                context.request_repaint_after(Duration::from_millis(8));
                return Ok(UiFrame::Pending);
            }
            presented = true;
        }
        let output = self.pending_output.as_ref().expect("queued UI output");
        if !resized
            && self
                .content
                .as_ref()
                .is_some_and(|last| last.matches(output, context.zoom_factor(), transparent))
        {
            self.pending_output = None;
            return Ok(if presented {
                UiFrame::Presented
            } else {
                UiFrame::Unchanged
            });
        }
        if !self.readiness.ready()? {
            context.request_repaint_after(Duration::from_millis(8));
            return Ok(UiFrame::Pending);
        }
        if resized {
            self.resize_ready()?;
        }
        let output = self.pending_output.take().expect("queued UI output");
        let content = content::Content::new(&output, context.zoom_factor(), transparent);
        let target = self
            .target
            .as_ref()
            .context("UI render target unavailable")?;
        let alpha = if transparent { 0.0 } else { 1.0 };
        unsafe {
            self.context
                .ClearRenderTargetView(target, &[0.0, 0.0, 0.0, alpha]);
        }
        self.renderer
            .render(&self.context, target, context, output)
            .context("draw UI layer")?;
        self.content = Some(content);
        self.pending_present = true;
        let presented = self.try_present()?;
        if !presented {
            context.request_repaint_after(Duration::from_millis(8));
        }
        Ok(if presented {
            UiFrame::Presented
        } else {
            UiFrame::Pending
        })
    }

    pub(crate) fn defer_output(&mut self, output: egui_directx11::RendererOutput) {
        // Same merge rule as egui::FullOutput::append: only the newest shapes,
        // but all required texture/font changes. This is UI output, not a
        // video-frame queue. Keep processing input while DXGI is occupied.
        if let Some(pending) = &mut self.pending_output {
            content::merge(pending, output);
        } else {
            self.pending_output = Some(output);
        }
    }

    fn try_present(&mut self) -> Result<bool> {
        let started = Instant::now();
        // A UI message-pump thread must never wait for the composition queue.
        // WAS_STILL_DRAWING is backpressure, not a device failure. Retry on a
        // later repaint, without repeatedly uploading/drawing the same frame.
        let status = unsafe { self.swap_chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT) };
        let elapsed = started.elapsed();
        if status == DXGI_ERROR_WAS_STILL_DRAWING {
            return Ok(false);
        }
        if elapsed >= Duration::from_millis(50) || status != windows::core::HRESULT(0) {
            tracing::warn!(
                elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                hresult = status.0,
                "player UI Present completed with delay or nonzero status"
            );
        }
        status.ok().context("present player UI layer")?;
        if !self.attached {
            // Do not expose an uninitialized swap chain during startup or replacement.
            unsafe {
                if let Some(target) = &self.composition_target {
                    target.SetRoot(&self.visual)?;
                }
                self.composition.Commit()?;
            }
            self.attached = true;
        }
        self.pending_present = false;
        self.readiness.presented();
        Ok(true)
    }
}

impl Drop for UiPresenter {
    fn drop(&mut self) {
        if let Some(mut pending) = self.pending_output.take() {
            pending.textures_delta.clear();
        }
        unsafe {
            let _ = self.visual.SetContent(None::<&windows::core::IUnknown>);
            if let Some(target) = &self.composition_target {
                let _ = target.SetRoot(None::<&IDCompositionVisual>);
            }
            let _ = self.composition.Commit();
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

/// Opt-in, aggregated UI-only diagnostics. No RTP hot-path counters or HUD.
pub(crate) struct UiTimingAudit {
    since: Instant,
    previous: Option<(Instant, bool)>,
    frames: u32,
    presented: u32,
    following_immediate: u32,
    immediate_gap: Duration,
    max_immediate_gap: Duration,
    max_layout: Duration,
    max_submit: Duration,
}

impl UiTimingAudit {
    pub(crate) fn active(slot: &mut Option<Self>, at: Instant) -> Option<&mut Self> {
        if tracing::enabled!(target: "farwing::ui_timing", tracing::Level::DEBUG) {
            Some(slot.get_or_insert_with(|| Self::new(at)))
        } else {
            *slot = None;
            None
        }
    }

    fn new(since: Instant) -> Self {
        Self {
            since,
            previous: None,
            frames: 0,
            presented: 0,
            following_immediate: 0,
            immediate_gap: Duration::ZERO,
            max_immediate_gap: Duration::ZERO,
            max_layout: Duration::ZERO,
            max_submit: Duration::ZERO,
        }
    }

    pub(crate) fn record(
        &mut self,
        at: Instant,
        layout: Duration,
        submit: Duration,
        immediate: bool,
        presented: bool,
    ) {
        self.frames += 1;
        self.presented += u32::from(presented);
        if let Some((previous, true)) = self.previous {
            let gap = at.saturating_duration_since(previous);
            self.following_immediate += 1;
            self.immediate_gap += gap;
            self.max_immediate_gap = self.max_immediate_gap.max(gap);
        }
        self.previous = Some((at, immediate));
        self.max_layout = self.max_layout.max(layout);
        self.max_submit = self.max_submit.max(submit);
        if at.duration_since(self.since) >= Duration::from_secs(5) {
            tracing::debug!(target: "farwing::ui_timing",
                frames = self.frames, presented = self.presented,
                seconds = at.duration_since(self.since).as_secs_f64(),
                animation_intervals = self.following_immediate,
                animation_avg_ms = self.immediate_gap.as_secs_f64() * 1000.0 / f64::from(self.following_immediate.max(1)),
                animation_max_ms = self.max_immediate_gap.as_secs_f64() * 1000.0,
                layout_max_ms = self.max_layout.as_secs_f64() * 1000.0,
                submit_max_ms = self.max_submit.as_secs_f64() * 1000.0,
                "UI refresh audit");
            let previous = self.previous;
            *self = Self::new(at);
            self.previous = previous;
        }
    }
}

pub(crate) fn window_hwnd(window: &Window) -> Result<HWND> {
    let RawWindowHandle::Win32(handle) = window
        .window_handle()
        .context("get Windows video window handle")?
        .as_raw()
    else {
        bail!("video window did not expose a Win32 handle");
    };
    Ok(HWND(handle.hwnd.get() as *mut std::ffi::c_void))
}

pub(crate) fn create_backbuffer(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView)> {
    let backbuffer = unsafe { swap_chain.GetBuffer::<ID3D11Texture2D>(0) }
        .context("get D3D11 swap-chain backbuffer")?;
    let mut target = None;
    unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&raw mut target)) }
        .context("create D3D11 swap-chain render target")?;
    Ok((
        backbuffer,
        target.context("D3D11 did not return a render target")?,
    ))
}

pub(crate) fn nonzero_size(size: PhysicalSize<u32>) -> PhysicalSize<u32> {
    PhysicalSize::new(size.width.max(1), size.height.max(1))
}
