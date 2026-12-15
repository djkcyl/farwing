//! Decode H.264 on the display adapter and publish a completed frame to the UI.
use super::super::decoder::{WindowsDecodedFrame, WindowsVideoDecoder};
use super::super::video_shader::{VideoShaderRenderer, VideoTextureView};
use anyhow::{Context, Result};
use bytes::Bytes;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIResource;
use windows::core::Interface;

/// Textures drawn in turn, so the window never reads the one being drawn.
const OUTPUTS: usize = 4;

/// The newest picture of one track: a shared texture on the window's
/// adapter (`super::textures::texture`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Picture {
    pub(super) handle: isize,
    pub width: u32,
    pub height: u32,
    /// When it was drawn.
    pub at: Option<Instant>,
}

impl Picture {
    /// A new picture came lately (the sender still sends).
    pub(crate) fn fresh(&self) -> bool {
        self.at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
    }
}

/// The decoder, opened on the first keyframe: hardware first.
fn open_decoder(device: &ID3D11Device) -> Result<WindowsVideoDecoder> {
    use crate::media::decode_api::{DecoderMode, VideoDecoderConfig};
    let config = |mode| VideoDecoderConfig {
        codec: crate::media::VideoCodec::H264,
        width: 1280,
        height: 720,
        mode,
        extra_data: Bytes::new(),
    };
    WindowsVideoDecoder::open(&config(DecoderMode::Hardware), Some(device.clone()))
        .or_else(|e| {
            tracing::debug!(error = ?e, "voice picture: software decoder");
            WindowsVideoDecoder::open(&config(DecoderMode::Software), None)
        })
        .map_err(|e| anyhow::anyhow!("open decoder: {e:?}"))
}

/// Where decoded pictures are drawn: textures shared with the window.
struct Outputs {
    size: (u32, u32),
    textures: Vec<(ID3D11Texture2D, ID3D11RenderTargetView, isize)>,
    turn: usize,
}

impl Outputs {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut textures = Vec::with_capacity(OUTPUTS);
        for _ in 0..OUTPUTS {
            // SAFETY: a texture and its target on our device; the shared
            // handle lives as long as the texture.
            unsafe {
                let mut texture = None;
                device.CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture = texture.context("picture texture")?;
                let mut target = None;
                device.CreateRenderTargetView(&texture, None, Some(&mut target))?;
                let handle = texture.cast::<IDXGIResource>()?.GetSharedHandle()?;
                textures.push((
                    texture,
                    target.context("picture target")?,
                    handle.0 as isize,
                ));
            }
        }
        Ok(Self {
            size,
            textures,
            turn: 0,
        })
    }
}

pub(crate) fn decode_loop(
    frames: &Receiver<(Vec<u8>, bool)>,
    picture: &Mutex<Option<Picture>>,
    count: &AtomicU64,
    wants_keyframe: &AtomicBool,
    large: bool,
) -> Result<()> {
    let adapter = super::textures::adapter()
        .or_else(|| {
            let screens = super::super::capture::screens().ok()?;
            let screen = screens.iter().find(|s| s.primary).or(screens.first())?;
            Some(screen.render_adapter.unwrap_or(screen.adapter))
        })
        .context("no graphics adapter")?;
    let (device, context) = super::super::capture::create_device(adapter)?;
    let mut renderer = VideoShaderRenderer::new(&device)?;
    let mut decoder: Option<WindowsVideoDecoder> = None;
    let mut outputs: Option<Outputs> = None;
    let mut token = 0i64;
    // SAFETY: an event query on our device.
    let query = unsafe {
        let mut query = None;
        device.CreateQuery(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            },
            Some(&mut query),
        )?;
        query.context("picture query")?
    };
    loop {
        let (frame, keyframe) = match frames.recv_timeout(Duration::from_secs(1)) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        if decoder.is_none() {
            if !keyframe {
                continue;
            }
            decoder = Some(open_decoder(&device)?);
        }
        let Some(dec) = decoder.as_mut() else {
            continue;
        };
        token += 1;
        if let Err(e) = dec.push_packet(&frame, token) {
            tracing::debug!(error = ?e, "voice picture not decoded");
            wants_keyframe.store(true, Ordering::Release);
            if dec.reset_for_keyframe().is_err() {
                decoder = None;
            }
            continue;
        }
        let mut latest = None;
        loop {
            match dec.poll_owned_frame() {
                Ok(Some(f)) => latest = Some(f),
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(error = ?e, "voice picture not decoded");
                    wants_keyframe.store(true, Ordering::Release);
                    break;
                }
            }
        }
        let Some(decoded) = latest else { continue };
        let drawn = draw(
            &device,
            &context,
            &mut renderer,
            &mut outputs,
            &decoded,
            large,
        )?;
        // Done on the GPU before the window may read it.
        // SAFETY: the query was ended on this context; polled until done.
        unsafe {
            context.End(&query);
            context.Flush();
            let started = Instant::now();
            loop {
                let mut finished = windows::core::BOOL(0);
                let polled = context.GetData(
                    &query,
                    Some((&raw mut finished).cast()),
                    size_of::<windows::core::BOOL>() as u32,
                    0,
                );
                if polled.is_err()
                    || finished.as_bool()
                    || started.elapsed() > Duration::from_millis(50)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        count.fetch_add(1, Ordering::Relaxed);
        *picture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(drawn);
    }
}

/// Draws `decoded` into the next output texture.
fn draw(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    renderer: &mut VideoShaderRenderer,
    outputs: &mut Option<Outputs>,
    decoded: &WindowsDecodedFrame,
    large: bool,
) -> Result<Picture> {
    // The decoder's surfaces are shared under a keyed mutex: owned while
    // drawn, even on their own device.
    let mut sync = None;
    let (texture, view, size) = match decoded {
        WindowsDecodedFrame::Gpu(frame) => {
            sync = super::super::surface::acquire_owned_texture_sync(frame.texture(), 100)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: a description query of the decoder's texture.
            unsafe { frame.texture().GetDesc(&mut desc) };
            let size = (frame.width(), frame.height());
            (
                frame.texture().clone(),
                VideoTextureView {
                    color: color(size, large),
                    array_slice: frame.subresource(),
                    input_format: desc.Format,
                    visible_x: frame.visible_x(),
                    visible_y: frame.visible_y(),
                    coded_width: desc.Width,
                    coded_height: desc.Height,
                    width: size.0,
                    height: size.1,
                },
                size,
            )
        }
        WindowsDecodedFrame::Cpu(frame) => {
            anyhow::ensure!(
                frame.format == farwing_codec::PixelFormat::Nv12,
                "picture format {:?}",
                frame.format
            );
            let desc = D3D11_TEXTURE2D_DESC {
                Width: frame.coded_width,
                Height: frame.coded_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA {
                pSysMem: frame.data.as_ptr().cast(),
                SysMemPitch: frame.coded_width,
                SysMemSlicePitch: 0,
            };
            let mut uploaded = None;
            // SAFETY: the frame's bytes outlive the call.
            unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut uploaded))? };
            let size = (frame.width, frame.height);
            (
                uploaded.context("picture upload")?,
                VideoTextureView {
                    color: color(size, large),
                    array_slice: 0,
                    input_format: DXGI_FORMAT_NV12,
                    visible_x: 0,
                    visible_y: 0,
                    coded_width: frame.coded_width,
                    coded_height: frame.coded_height,
                    width: size.0,
                    height: size.1,
                },
                size,
            )
        }
    };
    if outputs.as_ref().is_none_or(|o| o.size != size) {
        *outputs = Some(Outputs::new(device, size)?);
    }
    let out = outputs.as_mut().expect("made above");
    out.turn = (out.turn + 1) % out.textures.len();
    let (_, target, handle) = &out.textures[out.turn];
    let drawn = renderer.draw(
        device,
        context,
        target,
        &texture,
        view,
        winit::dpi::PhysicalSize::new(size.0, size.1),
        0,
    );
    if let Some(sync) = sync {
        // SAFETY: acquired above on this thread.
        let _ = unsafe { sync.ReleaseSync(0) };
    }
    drawn?;
    Ok(Picture {
        handle: *handle,
        width: size.0,
        height: size.1,
        at: Some(Instant::now()),
    })
}

/// Senders signal no color (browsers' small pictures are BT.601, the rest
/// BT.709), limited range.
fn color(size: (u32, u32), large: bool) -> crate::media::video_color::RenderColor {
    use crate::media::video_color::{ColorMatrix, RenderColor};
    RenderColor {
        matrix: if large && size.1 >= 720 {
            ColorMatrix::Bt709
        } else {
            ColorMatrix::Bt601
        },
        full_range: false,
        hdr_peak_nits: None,
    }
}
