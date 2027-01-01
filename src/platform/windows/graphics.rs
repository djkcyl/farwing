//! D3D11 egui composition shared by the device center and playback windows.
//! Uses `IDCompositionSurface` rather than a DXGI composition swap chain so the
//! UI layer never calls `IDXGISwapChain::Present` or `ResizeBuffers` and never
//! competes with the video swap chain in external DXGI game-capture hooks.
use crate::ui::gfx::nonzero_size;
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;
use winit::dpi::PhysicalSize;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

mod content;
mod visibility;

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

struct UiComposition {
    // Keep the entire composition tree alive until its surface is released.
    composition: IDCompositionDevice,
    composition_target: IDCompositionTarget,
    visual: IDCompositionVisual,
    surface: Option<IDCompositionSurface>,
}

impl Drop for UiComposition {
    fn drop(&mut self) {
        unsafe {
            let _ = self.visual.SetContent(None::<&windows::core::IUnknown>);
            let _ = self
                .composition_target
                .SetRoot(None::<&IDCompositionVisual>);
            let _ = self.composition.Commit();
        }
    }
}

pub(crate) struct UiPresenter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target: Option<ID3D11RenderTargetView>,
    render_texture: Option<ID3D11Texture2D>,
    renderer: egui_directx11::Renderer,
    size: PhysicalSize<u32>,
    requested_size: PhysicalSize<u32>,
    window: HWND,
    deferred: bool,
    composition: Option<UiComposition>,
    pending_output: Option<egui_directx11::RendererOutput>,
    attached: bool,
    content: Option<content::Content>,
}

fn create_offscreen_target(
    device: &ID3D11Device,
    size: PhysicalSize<u32>,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&raw mut texture)) }
        .context("create offscreen UI render texture")?;
    let texture = texture.context("D3D11 did not return an offscreen UI render texture")?;
    let mut target = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&raw mut target)) }
        .context("create offscreen UI render target")?;
    Ok((
        texture,
        target.context("D3D11 did not return an offscreen UI render target")?,
    ))
}

fn create_composition_surface(
    composition: &IDCompositionDevice,
    size: PhysicalSize<u32>,
) -> Result<IDCompositionSurface> {
    unsafe {
        composition.CreateSurface(
            size.width,
            size.height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
        )
    }
    .context("create DirectComposition UI surface")
}

impl UiPresenter {
    pub(crate) fn new(window: std::sync::Arc<Window>, graphics: &Graphics) -> Result<Self> {
        Self::from_device(&window, graphics.device.clone(), graphics.context.clone())
    }

    /// The player already owns a device shared with its decoder surfaces.
    pub(crate) fn from_device(
        window: &Window,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self> {
        let size = nonzero_size(window.inner_size());
        let dxgi: IDXGIDevice = device.cast()?;
        let composition: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi) }?;
        let hwnd = window_hwnd(window)?;
        let composition_target = unsafe { composition.CreateTargetForHwnd(hwnd, true) }?;
        let visual = unsafe { composition.CreateVisual() }?;
        let surface = create_composition_surface(&composition, size)?;
        let (render_texture, target) = create_offscreen_target(&device, size)?;
        let renderer = egui_directx11::Renderer::new(&device)?;
        Ok(Self {
            device,
            context,
            target: Some(target),
            render_texture: Some(render_texture),
            renderer,
            size,
            requested_size: size,
            window: hwnd,
            deferred: false,
            composition: Some(UiComposition {
                composition,
                composition_target,
                visual,
                surface: Some(surface),
            }),
            pending_output: None,
            attached: false,
            content: None,
        })
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.attached
    }

    pub(crate) fn resize(&mut self, size: PhysicalSize<u32>) -> Result<()> {
        if size.width > 0 && size.height > 0 {
            self.requested_size = size;
        }
        Ok(())
    }

    fn prepare_render_target(&mut self, size: PhysicalSize<u32>) -> Result<()> {
        if self.size == size && self.target.is_some() && self.render_texture.is_some() {
            return Ok(());
        }
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.target.take();
        self.render_texture.take();
        self.content = None;
        let (texture, target) = create_offscreen_target(&self.device, size)?;
        self.render_texture = Some(texture);
        self.target = Some(target);
        self.size = size;
        Ok(())
    }

    fn commit_surface(&mut self, recreate_surface: bool) -> Result<()> {
        let render_texture = self
            .render_texture
            .as_ref()
            .context("offscreen UI render texture unavailable")?;
        let comp = self
            .composition
            .as_mut()
            .context("UI composition tree unavailable")?;
        let new_surface = if recreate_surface || comp.surface.is_none() {
            Some(create_composition_surface(&comp.composition, self.size)?)
        } else {
            None
        };
        let surface = new_surface
            .as_ref()
            .or(comp.surface.as_ref())
            .expect("DirectComposition UI surface available");
        let started = Instant::now();
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        let mut offset = POINT::default();
        let dcomp_texture: ID3D11Texture2D = unsafe { surface.BeginDraw(None, &mut offset) }
            .context("begin DirectComposition UI surface draw")?;
        let copy_result = (|| -> Result<()> {
            let dst_x =
                u32::try_from(offset.x).context("negative DirectComposition surface offset x")?;
            let dst_y =
                u32::try_from(offset.y).context("negative DirectComposition surface offset y")?;
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.size.width,
                bottom: self.size.height,
                back: 1,
            };
            unsafe {
                self.context.CopySubresourceRegion(
                    &dcomp_texture,
                    0,
                    dst_x,
                    dst_y,
                    0,
                    render_texture,
                    0,
                    Some(&src_box),
                );
            }
            Ok(())
        })();
        drop(dcomp_texture);
        let end_result =
            unsafe { surface.EndDraw() }.context("end DirectComposition UI surface draw");
        copy_result?;
        end_result?;
        let mut bind_visual = !self.attached;
        if let Some(surface) = new_surface {
            comp.surface = Some(surface);
            bind_visual = true;
        }
        if bind_visual {
            let surface = comp
                .surface
                .as_ref()
                .expect("DirectComposition UI surface installed");
            unsafe {
                comp.visual.SetContent(surface)?;
            }
        }
        if !self.attached {
            // Do not expose an uninitialized visual during startup or replacement.
            unsafe {
                comp.composition_target.SetRoot(&comp.visual)?;
            }
        }
        unsafe { comp.composition.Commit() }.context("commit DirectComposition UI layer")?;
        self.attached = true;
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(50) {
            tracing::warn!(
                elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                "player UI DirectComposition commit completed with delay"
            );
        }
        Ok(())
    }

    pub(crate) fn render(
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
        let size = nonzero_size(self.requested_size);
        let resized = size != self.size
            || self.target.is_none()
            || self.render_texture.is_none()
            || self
                .composition
                .as_ref()
                .is_none_or(|comp| comp.surface.is_none());
        let output = self.pending_output.as_ref().expect("queued UI output");
        if !resized
            && self
                .content
                .as_ref()
                .is_some_and(|last| last.matches(output, context.zoom_factor(), transparent))
        {
            self.pending_output = None;
            return Ok(UiFrame::Unchanged);
        }
        if resized {
            self.prepare_render_target(size)?;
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
        self.commit_surface(resized)?;
        self.content = Some(content);
        Ok(UiFrame::Presented)
    }

    pub(crate) fn render_or_recover(
        &mut self,
        window: &Window,
        context: &egui::Context,
        output: egui_directx11::RendererOutput,
        transparent: bool,
    ) -> Result<UiFrame> {
        match self.render(context, output, transparent) {
            Ok(frame) => Ok(frame),
            Err(error)
                if crate::platform::swapchain::is_device_lost(&error)
                    || unsafe { self.device.GetDeviceRemovedReason().is_err() } =>
            {
                tracing::warn!(%error, "UI D3D11 device lost; recreating UI presenter");
                self.recreate(window, context)?;
                Ok(UiFrame::Pending)
            }
            Err(error) => Err(error),
        }
    }

    fn recreate(&mut self, window: &Window, context: &egui::Context) -> Result<()> {
        if let Some(mut pending) = self.pending_output.take() {
            pending.textures_delta.clear();
        }
        // Release the existing DComp target BEFORE creating a replacement on the same HWND.
        self.composition = None;
        self.target = None;
        self.render_texture = None;
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
        let (device, device_context) =
            crate::platform::surface::D3D11SurfaceWriter::new()?.create_renderer_device()?;
        let replacement = Self::from_device(window, device, device_context)?;
        *self = replacement;
        crate::ui::fonts::install(context);
        context.forget_all_images();
        context.request_repaint();
        Ok(())
    }

    pub(crate) fn defer_output(&mut self, output: egui_directx11::RendererOutput) {
        // Same merge rule as egui::FullOutput::append: only the newest shapes,
        // but all required texture/font changes. This is UI output, not a
        // video-frame queue. Keep processing input while deferred.
        if let Some(pending) = &mut self.pending_output {
            content::merge(pending, output);
        } else {
            self.pending_output = Some(output);
        }
    }
}

impl Drop for UiPresenter {
    fn drop(&mut self) {
        if let Some(mut pending) = self.pending_output.take() {
            pending.textures_delta.clear();
        }
        self.composition = None;
        self.target = None;
        self.render_texture = None;
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

/// Win32 hides a window in place (`can_hide` is always true), so the control
/// center never destroys its window while it lives in the tray: the updater
/// and notification activation find the process by that HWND, and the
/// presenter's composition tree stays bound to it. No drawing resources ever
/// outlive their window here, hence an uninhabited type.
pub(crate) enum Retained {}

impl Retained {
    pub(crate) fn take(_presenter: UiPresenter) -> Self {
        unreachable!("Windows hides the control center instead of destroying its window")
    }

    pub(crate) fn reuse(
        self,
        _window: std::sync::Arc<Window>,
        _graphics: &Graphics,
    ) -> Result<UiPresenter> {
        match self {}
    }

    pub(crate) fn defer_output(&mut self, _output: egui_directx11::RendererOutput) {
        match *self {}
    }
}

/// `set_visible(false)` takes a Win32 window off screen.
pub(crate) fn can_hide(_window: &Window) -> bool {
    true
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

/// The D3D11 device behind each shell window.
pub(crate) use device::{Graphics, create_device};
/// egui output for the presenter, kept apart from what the platform consumes.
pub(crate) use egui_directx11::split_output;

mod device {
    use anyhow::{Context, Result, anyhow};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
    use windows::core::Interface;

    pub(crate) struct Graphics {
        pub(crate) device: ID3D11Device,
        pub(crate) context: ID3D11DeviceContext,
        label: String,
    }

    impl Graphics {
        pub(crate) fn label(&self) -> &str {
            &self.label
        }
    }

    /// Same shape as the Linux device, which is picked to suit the first
    /// window; a D3D11 device presents to any window through DXGI.
    pub(crate) fn create_device(
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _window: &winit::window::Window,
    ) -> Result<Graphics> {
        let mut last_error = None;
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device = None;
            let mut context = None;
            let result = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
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
                )
            };
            match result {
                Ok(()) => {
                    let device = device.context("D3D11 did not return a GUI device")?;
                    let context = context.context("D3D11 did not return a GUI context")?;
                    let adapter: IDXGIAdapter1 =
                        unsafe { device.cast::<IDXGIDevice>()?.GetAdapter() }?.cast()?;
                    let desc = unsafe { adapter.GetDesc1() }?;
                    let length = desc
                        .Description
                        .iter()
                        .position(|value| *value == 0)
                        .unwrap_or(desc.Description.len());
                    let label = format!(
                        "{} · D3D11",
                        String::from_utf16_lossy(&desc.Description[..length])
                    );
                    return Ok(Graphics {
                        device,
                        context,
                        label,
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(anyhow!("create GUI D3D11 device: {:?}", last_error))
    }
}
