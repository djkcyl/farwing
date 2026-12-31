//! D3D11 output fan-out pipeline for Spout2, NDI, and Virtual Camera.
//!
//! - Spout2 receives a zero-copy GPU shared BGRA8 texture directly.
//! - NDI and Virtual Camera share a single GPU BGRA8 -> NV12 conversion and
//!   dual-slot `D3D11_MAP_FLAG_DO_NOT_WAIT` staging readback so enabling both
//!   never duplicates GPU->CPU bandwidth or stalls presentation.

use super::ndi::{NdiSender, Nv12Frame};
use super::spout::SpoutSender;
use super::vcam::VirtualCameraSender;
use super::{OutputConfig, OutputController};
use crate::media::encoding::{Codec as EncodingCodec, Color, Format};
use crate::platform::windows::gpu_conversion::Conversion;
use crate::platform::windows::video_shader::{VideoShaderRenderer, VideoTextureView};
use anyhow::{Context, Result, bail};
use openuuyc_vcam_protocol as proto;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use winit::dpi::PhysicalSize;

struct BgraTarget {
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
}

impl BgraTarget {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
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
            ..Default::default()
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .context("create output BGRA target")?;
        let texture = texture.context("missing output BGRA target")?;
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv)) }
            .context("create output BGRA RTV")?;
        Ok(Self {
            width,
            height,
            texture,
            rtv: rtv.context("missing output BGRA RTV")?,
        })
    }
}

struct StagingSlot {
    texture: ID3D11Texture2D,
    pending: Option<(u32, u32, u32, u32)>,
}

struct Nv12Readback {
    width: u32,
    height: u32,
    conversion: Conversion,
    slots: [StagingSlot; 2],
    next_submit: usize,
    scratch: Vec<u8>,
}

impl Nv12Readback {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let format = Format {
            codec: EncodingCodec::H264,
            chroma: 1,
            depth: 8,
        };
        let conversion = Conversion::new(device, (width, height), format, Color::Sdr)
            .context("create GPU NV12 output converter")?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let make_slot = || -> Result<StagingSlot> {
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
                .context("create NV12 staging texture")?;
            Ok(StagingSlot {
                texture: texture.context("missing NV12 staging texture")?,
                pending: None,
            })
        };
        let slots = [make_slot()?, make_slot()?];
        let scratch = vec![0u8; (width as usize) * (height as usize) * 3 / 2];
        Ok(Self {
            width,
            height,
            conversion,
            slots,
            next_submit: 0,
            scratch,
        })
    }

    fn poll_ready(
        &mut self,
        context: &ID3D11DeviceContext,
        mut on_frame: impl FnMut(u32, u32, u32, u32, &[u8]),
    ) -> Result<()> {
        // Check oldest submitted slot first to preserve frame order.
        let order = [self.next_submit, 1 - self.next_submit];
        for idx in order {
            let Some((w, h, fps_num, fps_den)) = self.slots[idx].pending else {
                continue;
            };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            match unsafe {
                context.Map(
                    &self.slots[idx].texture,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            } {
                Err(err) if err.code() == DXGI_ERROR_WAS_STILL_DRAWING => continue,
                Err(err) => return Err(err.into()),
                Ok(()) => {}
            }
            self.slots[idx].pending = None;
            let row_pitch = mapped.RowPitch as usize;
            let w_usize = w as usize;
            let h_usize = h as usize;
            let needed = w_usize * h_usize * 3 / 2;
            if mapped.pData.is_null() || row_pitch < w_usize {
                unsafe { context.Unmap(&self.slots[idx].texture, 0) };
                bail!("invalid NV12 staging pitch");
            }
            self.scratch.resize(needed, 0);
            let src = mapped.pData as *const u8;
            if row_pitch == w_usize {
                unsafe {
                    core::ptr::copy_nonoverlapping(src, self.scratch.as_mut_ptr(), needed);
                }
            } else {
                for row in 0..h_usize {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            src.add(row * row_pitch),
                            self.scratch.as_mut_ptr().add(row * w_usize),
                            w_usize,
                        );
                    }
                }
                let uv_src = unsafe { src.add(h_usize * row_pitch) };
                let uv_dst = unsafe { self.scratch.as_mut_ptr().add(h_usize * w_usize) };
                for row in 0..(h_usize / 2) {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            uv_src.add(row * row_pitch),
                            uv_dst.add(row * w_usize),
                            w_usize,
                        );
                    }
                }
            }
            unsafe { context.Unmap(&self.slots[idx].texture, 0) };
            on_frame(w, h, fps_num, fps_den, &self.scratch[..needed]);
        }
        Ok(())
    }

    fn enqueue(
        &mut self,
        context: &ID3D11DeviceContext,
        bgra_source: &ID3D11Texture2D,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<()> {
        let slot_idx = if self.slots[self.next_submit].pending.is_none() {
            self.next_submit
        } else if self.slots[1 - self.next_submit].pending.is_none() {
            1 - self.next_submit
        } else {
            // Both staging slots are still busy on the GPU; skip without stalling render.
            return Ok(());
        };
        // Unbind render targets before reading `bgra_tex` as an SRV in the NV12 compute/pixel shader,
        // otherwise D3D11 detects an RTV/SRV hazard and silently binds NULL (all black).
        unsafe {
            context.OMSetRenderTargets(None, None);
        }
        self.conversion.convert(bgra_source)?;
        unsafe {
            context.CopyResource(&self.slots[slot_idx].texture, &self.conversion.output);
        }
        self.slots[slot_idx].pending = Some((self.width, self.height, fps_num, fps_den));
        self.next_submit = 1 - slot_idx;
        Ok(())
    }
}

pub(crate) struct OutputPipeline {
    controller: OutputController,
    renderer: Option<VideoShaderRenderer>,
    bgra: Option<BgraTarget>,
    nv12: Option<Nv12Readback>,
    spout: Option<SpoutSender>,
    ndi: Option<NdiSender>,
    vcam: Option<VirtualCameraSender>,
    applied_revision: u64,
    cached_config: OutputConfig,
}

impl OutputPipeline {
    pub fn new(controller: OutputController) -> Self {
        Self {
            controller,
            renderer: None,
            bgra: None,
            nv12: None,
            spout: None,
            ndi: None,
            vcam: None,
            applied_revision: 0,
            cached_config: OutputConfig::default(),
        }
    }

    pub fn include_effects(&self) -> bool {
        self.controller.config().include_effects
    }

    pub fn any_active(&self) -> bool {
        self.controller.any_active()
    }

    pub fn sync_without_frame(&mut self) {
        let rev = self.controller.revision();
        if rev != self.applied_revision {
            self.cached_config = self.controller.config();
            self.applied_revision = rev;
            if !self.cached_config.spout_enabled {
                self.spout = None;
                self.controller.set_spout_status(false, None);
            }
            if !self.cached_config.ndi_enabled {
                self.ndi = None;
                self.controller.set_ndi_status(false, 0, None);
            }
            if !self.cached_config.vcam_enabled {
                self.vcam = None;
                self.controller.set_vcam_status(false, None, None);
            }
            if !self.cached_config.any_active() {
                self.bgra = None;
                self.nv12 = None;
            }
        }
        // Release virtual camera if another viewer window took over ownership.
        if let Some(vcam) = &self.vcam
            && !vcam.still_owner()
        {
            self.vcam = None;
            self.controller.on_vcam_preempted();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_texture: &ID3D11Texture2D,
        view: VideoTextureView,
        display_aspect: Option<(u32, u32)>,
        nominal_fps: f64,
    ) {
        self.sync_without_frame();
        if !self.cached_config.any_active() {
            return;
        }

        let (out_w, out_h) = compute_output_size(&view, display_aspect);
        let (fps_num, fps_den) = quantize_fps(nominal_fps);

        // 1. Reconcile Spout2 lifecycle.
        if self.cached_config.spout_enabled {
            let need_recreate = self
                .spout
                .as_ref()
                .is_none_or(|s| s.name() != self.cached_config.spout_name.trim());
            if need_recreate {
                self.spout = None;
                match SpoutSender::new(device, &self.cached_config.spout_name, out_w, out_h) {
                    Ok(sender) => {
                        self.spout = Some(sender);
                        self.controller.set_spout_status(true, None);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "Spout2 start failed");
                        self.controller
                            .set_spout_status(false, Some(format!("{err:#}")));
                    }
                }
            } else if let Some(sender) = self.spout.as_mut()
                && let Err(err) = sender.ensure_size(device, out_w, out_h)
            {
                tracing::warn!(%err, "Spout2 resize failed");
                self.spout = None;
                self.controller
                    .set_spout_status(false, Some(format!("{err:#}")));
            }
        }

        // 2. Reconcile NDI lifecycle.
        if self.cached_config.ndi_enabled {
            let need_recreate = self
                .ndi
                .as_ref()
                .is_none_or(|s| s.name() != self.cached_config.ndi_name.trim());
            if need_recreate {
                self.ndi = None;
                let audio_tap = self.controller.subscribe_audio_tap();
                match NdiSender::new(
                    &self.cached_config.ndi_name,
                    audio_tap,
                    self.cached_config.ndi_audio,
                ) {
                    Ok(sender) => {
                        self.ndi = Some(sender);
                        self.controller.set_ndi_status(true, 0, None);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "NDI start failed");
                        self.controller
                            .set_ndi_status(false, 0, Some(format!("{err:#}")));
                        self.controller.disable_ndi_after_error();
                        self.cached_config.ndi_enabled = false;
                    }
                }
            } else if let Some(sender) = self.ndi.as_ref() {
                sender.set_audio_enabled(self.cached_config.ndi_audio);
                self.controller
                    .set_ndi_status(true, sender.connections(), None);
            }
        }

        // 3. Reconcile Virtual Camera lifecycle.
        if self.cached_config.vcam_enabled && self.vcam.is_none() {
            match VirtualCameraSender::start(self.controller.vcam_owner_id()) {
                Ok(sender) => {
                    let backend = sender.backend();
                    self.vcam = Some(sender);
                    self.controller.set_vcam_status(true, Some(backend), None);
                }
                Err(err) => {
                    tracing::warn!(%err, "virtual camera start failed");
                    self.controller
                        .set_vcam_status(false, None, Some(format!("{err:#}")));
                    self.controller.disable_vcam_after_error();
                    self.cached_config.vcam_enabled = false;
                }
            }
        }

        let need_spout = self.spout.is_some();
        let need_nv12 = self.ndi.is_some() || self.vcam.is_some();
        if !need_spout && !need_nv12 {
            return;
        }

        // 4. Render normalized SDR BGRA8 frame once (handles NV12/P010/AYUV/RGBA16F/rotation/aspect/HDR tone-map).
        if self.renderer.is_none() {
            match VideoShaderRenderer::new(device) {
                Ok(mut r) => {
                    r.set_fill_output(true);
                    self.renderer = Some(r);
                }
                Err(err) => {
                    tracing::warn!(%err, "create output video shader renderer failed");
                    return;
                }
            }
        }
        let renderer = self.renderer.as_mut().expect("renderer initialized");
        renderer.set_display_aspect(display_aspect);
        let out_size = PhysicalSize::new(out_w, out_h);

        let bgra_tex: ID3D11Texture2D = if let Some(spout) = self.spout.as_ref() {
            let draw_res = spout.render_and_publish(context, |rtv| {
                renderer.draw(device, context, rtv, source_texture, view, out_size)
            });
            if let Err(err) = draw_res {
                tracing::warn!(%err, "Spout2 draw failed");
                return;
            }
            spout.texture().clone()
        } else {
            let need_bgra = self
                .bgra
                .as_ref()
                .is_none_or(|t| t.width != out_w || t.height != out_h);
            if need_bgra {
                match BgraTarget::new(device, out_w, out_h) {
                    Ok(target) => self.bgra = Some(target),
                    Err(err) => {
                        tracing::warn!(%err, "create output BGRA target failed");
                        return;
                    }
                }
            }
            let bgra = self.bgra.as_ref().expect("bgra target initialized");
            if let Err(err) =
                renderer.draw(device, context, &bgra.rtv, source_texture, view, out_size)
            {
                tracing::warn!(%err, "output BGRA draw failed");
                return;
            }
            bgra.texture.clone()
        };

        // 5. Shared async GPU->CPU NV12 readback for NDI + Virtual Camera.
        if !need_nv12 {
            self.nv12 = None;
            return;
        }
        let need_nv12_recreate = self
            .nv12
            .as_ref()
            .is_none_or(|r| r.width != out_w || r.height != out_h);
        if need_nv12_recreate {
            match Nv12Readback::new(device, out_w, out_h) {
                Ok(rb) => self.nv12 = Some(rb),
                Err(err) => {
                    tracing::warn!(%err, "create NV12 output readback failed");
                    return;
                }
            }
        }
        let nv12 = self.nv12.as_mut().expect("nv12 readback initialized");
        let ndi = self.ndi.as_ref();
        let vcam = self.vcam.as_mut();
        let mut vcam_cell = vcam;
        if let Err(err) = nv12.poll_ready(context, |w, h, fn_num, fn_den, bytes| {
            if let Some(vcam) = vcam_cell.as_deref_mut() {
                vcam.submit_nv12(w, h, fn_num, fn_den, bytes);
            }
            if let Some(ndi) = ndi {
                ndi.submit_nv12(Nv12Frame {
                    width: w,
                    height: h,
                    fps_num: fn_num,
                    fps_den: fn_den,
                    data: bytes.to_vec(),
                });
            }
        }) {
            tracing::warn!(%err, "NV12 staging readback failed");
        }
        if let Err(err) = nv12.enqueue(context, &bgra_tex, fps_num, fps_den) {
            tracing::warn!(%err, "NV12 GPU conversion enqueue failed");
        }
    }

    pub fn reset_gpu(&mut self) {
        self.renderer = None;
        self.bgra = None;
        self.nv12 = None;
        self.spout = None;
    }
}

fn compute_output_size(view: &VideoTextureView, display_aspect: Option<(u32, u32)>) -> (u32, u32) {
    let rotated = if matches!(view.rotation, 90 | 270) {
        (view.height, view.width)
    } else {
        (view.width, view.height)
    };
    let (mut w, mut h) =
        crate::media::geometry::DisplayAspect::stretched_size(rotated, display_aspect);
    // Clamp to protocol max (3840x2160) while keeping aspect ratio, and align to even dimensions for NV12.
    if w > proto::MAX_WIDTH || h > proto::MAX_HEIGHT {
        let sx = proto::MAX_WIDTH as f64 / w.max(1) as f64;
        let sy = proto::MAX_HEIGHT as f64 / h.max(1) as f64;
        let scale = sx.min(sy);
        w = (w as f64 * scale).round() as u32;
        h = (h as f64 * scale).round() as u32;
    }
    w = (w & !1).clamp(2, proto::MAX_WIDTH);
    h = (h & !1).clamp(2, proto::MAX_HEIGHT);
    (w, h)
}

fn quantize_fps(fps: f64) -> (u32, u32) {
    if !fps.is_finite() || fps < 10.0 {
        (60, 1)
    } else {
        ((fps.round() as u32).clamp(15, 144), 1)
    }
}
