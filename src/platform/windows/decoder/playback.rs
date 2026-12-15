//! Playback resources shared by the decoder and the Windows presenter.
use super::{WindowsDecodedFrame, WindowsVideoDecoder};
use crate::media::VideoCodec;
use crate::media::decode_api::{DecodeError, VideoDecoderConfig};
use crate::media::decoder::{DecodedBatch, DecodedFrame, DecoderOutputIssue, Picture};
use crate::platform::surface::{D3D11Surface, D3D11SurfaceWriter};
use anyhow::{Context, Result};
use farwing_protocol::session::Decoder;
use std::sync::{Arc, Mutex};

pub(crate) type RenderSurface = D3D11Surface;

#[derive(Clone, Default)]
pub(crate) struct ViewerDisplayHandle {
    pub surface_writer: Option<D3D11SurfaceWriter>,
    /// The video presenter's device on the writer's adapter, created while
    /// the connection is made (taken once).
    pub renderer_device: PreparedRenderer,
    /// Wakes the window's event loop to take a queued window event now
    /// rather than at its next UI update.
    pub wake: Option<WindowWake>,
}

pub(crate) type WindowWake = Arc<dyn Fn() + Send + Sync>;

pub(crate) type PreparedRenderer = Arc<Mutex<Option<PreparedVideo>>>;

/// The video presenter's device, and the swap chain of the hidden video
/// window it will show in, made while the connection is established.
pub(crate) struct PreparedVideo {
    pub device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pub swap_chain: Option<PreparedSwapChain>,
}

pub(crate) struct PreparedSwapChain {
    pub hwnd: isize,
    pub size: winit::dpi::PhysicalSize<u32>,
    pub creation: crate::platform::swapchain::SwapChainCreation,
}
// Made on the warm-up thread and handed over once to the render thread; DXGI
// swap chains are free-threaded and this one is never used concurrently.
unsafe impl Send for PreparedSwapChain {}

impl ViewerDisplayHandle {
    pub(crate) fn decoder_target(&mut self, hardware: bool) -> PlaybackTarget {
        // Only a hardware-capable presenter reuses the decoder's adapter.
        let writer = if hardware {
            self.surface_writer.clone()
        } else {
            self.surface_writer.take()
        };
        PlaybackTarget {
            writer,
            headless: false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct PlaybackTarget {
    writer: Option<D3D11SurfaceWriter>,
    headless: bool,
}

impl PlaybackTarget {
    pub(crate) fn headless() -> Self {
        Self {
            writer: None,
            headless: true,
        }
    }

    pub(crate) fn adapter(&self) -> Option<u64> {
        self.writer.as_ref().map(D3D11SurfaceWriter::adapter_id)
    }

    pub(crate) fn adapters() -> Result<Vec<u64>> {
        D3D11SurfaceWriter::adapter_ids()
    }

    pub(crate) fn open_hardware(
        &mut self,
        config: &VideoDecoderConfig,
        adapter: u64,
        depth: u8,
        chroma: u8,
    ) -> Result<WindowsVideoDecoder> {
        let writer = match self.writer.take().filter(|writer| {
            writer.adapter_id() == adapter
                && unsafe { writer.device_handle().GetDeviceRemovedReason().is_ok() }
        }) {
            Some(writer) => writer,
            None => D3D11SurfaceWriter::for_adapter(adapter)?,
        };
        if !WindowsVideoDecoder::probe_format(
            writer.device_handle(),
            config.codec,
            config.width,
            config.height,
            depth,
            chroma,
        ) {
            return Err(DecodeError::Unsupported.into());
        }
        let decoder = WindowsVideoDecoder::open(config, Some(writer.device_handle()))?;
        self.writer = Some(writer);
        Ok(decoder)
    }

    pub(crate) fn open_software(
        &mut self,
        config: &VideoDecoderConfig,
    ) -> Result<WindowsVideoDecoder> {
        let decoder = WindowsVideoDecoder::open(config, None)?;
        if self.headless {
            self.writer = None;
        } else if self.writer.is_none() {
            self.writer = Some(D3D11SurfaceWriter::new()?);
        }
        Ok(decoder)
    }

    pub(crate) fn poll(&self, decoder: &mut WindowsVideoDecoder) -> DecodedBatch {
        let mut batch = DecodedBatch::default();

        loop {
            let frame = match decoder
                .poll_owned_frame()
                .context("poll owning Windows decoded frame")
            {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    batch
                        .output_issues
                        .push(DecoderOutputIssue::Failed { token: None, error });
                    break;
                }
            };
            let ready_at = std::time::Instant::now();
            let (pts, width, height, picture) = match frame {
                WindowsDecodedFrame::Gpu(frame) => (
                    frame.pts(),
                    frame.width(),
                    frame.height(),
                    self.writer
                        .as_ref()
                        .expect("hardware decoder owns its device")
                        .wrap_decoded_surface(frame)
                        .map(Picture::Surface),
                ),
                WindowsDecodedFrame::Cpu(frame) => (
                    frame.pts,
                    frame.width,
                    frame.height,
                    match &self.writer {
                        Some(writer) => writer.upload_cpu(&frame).map(Picture::Surface),
                        None => Ok(Picture::Cpu(frame)),
                    },
                ),
            };
            match picture {
                Ok(picture) => batch.frames.push(DecodedFrame {
                    pts,
                    width,
                    height,
                    picture,
                    ready_at,
                }),
                Err(error) => batch.output_issues.push(DecoderOutputIssue::Failed {
                    token: Some(pts),
                    error,
                }),
            }
        }
        while let Some(token) = decoder.poll_dropped_token() {
            batch.output_issues.push(DecoderOutputIssue::Dropped(token));
        }
        batch
    }
}

/// The sizes a hardware decoder is probed at, largest first.
pub(crate) const PROBE_SIZES: [(u32, u32); 3] = [(3840, 2160), (2560, 1440), (1920, 1080)];

fn session_codec(codec: VideoCodec) -> farwing_protocol::session::Codec {
    match codec {
        VideoCodec::H264 => farwing_protocol::session::Codec::H264,
        VideoCodec::H265 => farwing_protocol::session::Codec::Hevc,
        VideoCodec::Av1 => farwing_protocol::session::Codec::Av1,
    }
}

pub(crate) fn probe_hardware_decoders() -> Vec<(VideoCodec, Decoder)> {
    let mut capabilities = Vec::new();
    let Ok(writers) = D3D11SurfaceWriter::available() else {
        return capabilities;
    };
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        for chroma in [1, 3] {
            for depth in [8, 10] {
                for (width, height) in PROBE_SIZES {
                    if writers.iter().any(|writer| {
                        WindowsVideoDecoder::probe_format(
                            writer.device_handle(),
                            codec,
                            width,
                            height,
                            depth,
                            chroma,
                        )
                    }) {
                        capabilities.push((
                            codec,
                            Decoder {
                                codec: session_codec(codec),
                                chroma444: chroma == 3,
                                bit10: depth == 10,
                                width,
                                height,
                                hardware: true,
                                av1_visible_size: true,
                            },
                        ));
                        break;
                    }
                }
            }
        }
    }
    capabilities
}

pub(crate) fn probe_software_av1(headless: bool) -> Vec<Decoder> {
    let writer = if headless {
        None
    } else if let Ok(writer) = D3D11SurfaceWriter::new() {
        Some(writer)
    } else {
        return Vec::new();
    };
    let mut capabilities = Vec::new();
    for chroma in [1, 3] {
        for depth in [8, 10] {
            let format = farwing_codec::Format {
                codec: VideoCodec::Av1,
                chroma,
                depth,
            };
            if format.can_decode()
                && writer
                    .as_ref()
                    .is_none_or(|w| w.supports_software_av1(depth, chroma))
            {
                capabilities.push(Decoder {
                    codec: farwing_protocol::session::Codec::Av1,
                    chroma444: chroma == 3,
                    bit10: depth == 10,
                    width: 1920,
                    height: 1080,
                    hardware: false,
                    av1_visible_size: true,
                });
            }
        }
    }
    capabilities
}
