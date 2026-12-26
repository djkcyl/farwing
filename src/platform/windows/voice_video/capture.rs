//! Windows sources, scaling and encoder ownership for shared video.
use super::super::{capture, encoder, preprocess, process_loopback, source, window_capture};
use crate::media::capture::{Screen, Source};
use crate::media::encoding::{Color, Encoded, Format, FrameControl, Rate};
use crate::media::geometry::Tier;
use anyhow::Result;
use farwing_client_core::media::publish::video;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

pub(crate) use process_loopback::Capture as SoundCapture;
#[cfg(feature = "desktop")]
pub(crate) use process_loopback::supported as supports_window_audio;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shown {
    Screen(Screen),
    Window(window_capture::WindowId),
}

impl Shown {
    pub(crate) fn start_sound(
        &self,
        mut samples: impl FnMut(&[f32]) + Send + 'static,
    ) -> Result<SoundCapture> {
        use process_loopback::Target;
        let target = match self {
            Self::Screen(_) => Target::AllBut(std::process::id()),
            Self::Window(id) => Target::Only(id.pid),
        };
        SoundCapture::start(target, move |block| samples(block))
    }
}

pub(crate) struct Frame {
    texture: ID3D11Texture2D,
    pub captured: Instant,
}

impl video::Frame for Frame {
    fn captured(&self) -> Instant {
        self.captured
    }
    fn size(&self) -> (u32, u32) {
        let mut desc = Default::default();
        unsafe { self.texture.GetDesc(&mut desc) };
        (desc.Width, desc.Height)
    }
}

enum Input {
    Camera(Box<source::FrameSource>),
    Desktop(Box<source::FrameSource>),
    Window(
        window_capture::WindowId,
        window_capture::Capture,
        preprocess::Converter,
    ),
}

pub(crate) struct Capture {
    input: Input,
    device: ID3D11Device,
    small: preprocess::Converter,
    cancel: Arc<AtomicBool>,
    // Release the device and capture resources before uninitializing COM.
    _runtime: encoder::Runtime,
}

impl Capture {
    pub(crate) fn camera(spec: &crate::media::camera::Spec) -> Result<Self> {
        let runtime = encoder::Runtime::new()?;
        let camera = source::open(&Source::Camera(spec.clone()))?;
        Self::new(Input::Camera(camera), runtime)
    }

    pub(crate) fn share(shown: &Shown) -> Result<Self> {
        let runtime = encoder::Runtime::new()?;
        let input = match shown {
            Shown::Screen(screen) => {
                Input::Desktop(Box::new(capture::Desktop::open_local(screen)?))
            }
            Shown::Window(id) => {
                let capture = window_capture::Capture::open(id.hwnd)?;
                let converter = preprocess::Converter::new(capture.device())?;
                Input::Window(*id, capture, converter)
            }
        };
        Self::new(input, runtime)
    }

    fn new(input: Input, runtime: encoder::Runtime) -> Result<Self> {
        let device = match &input {
            Input::Camera(source) | Input::Desktop(source) => source.device().clone(),
            Input::Window(_, capture, _) => capture.device().clone(),
        };
        let small = preprocess::Converter::new(&device)?;
        Ok(Self {
            input,
            device,
            small,
            cancel: Arc::new(AtomicBool::new(false)),
            _runtime: runtime,
        })
    }
}

impl video::Capture for Capture {
    type Frame = Frame;
    type Encoder = Encoder;
    fn backend(&self) -> &'static str {
        match &self.input {
            Input::Camera(source) | Input::Desktop(source) => source.backend_name(),
            Input::Window(..) => "WGC",
        }
    }

    /// A closed window ends a share. A minimized one keeps its last frame.
    fn minimized(&self) -> Option<bool> {
        match &self.input {
            Input::Window(id, ..) => {
                window_capture::exists(id.hwnd).then(|| window_capture::minimized(id.hwnd))
            }
            _ => Some(false),
        }
    }

    fn next(&mut self, timeout: u32, tier: Tier, maximum: (u32, u32)) -> Result<Option<Frame>> {
        let frame = match &mut self.input {
            Input::Camera(source) => {
                let Some(frame) = source
                    .next(timeout, tier, false, false, maximum)?
                    .filter(|frame| frame.is_new)
                else {
                    return Ok(None);
                };
                Frame {
                    texture: frame.texture,
                    captured: frame.captured,
                }
            }
            Input::Desktop(source) => {
                let Some(frame) = source.next(timeout, tier, true, false, maximum)? else {
                    return Ok(None);
                };
                Frame {
                    texture: frame.texture,
                    captured: frame.captured,
                }
            }
            Input::Window(_, capture, converter) => {
                let Some(texture) = capture.next(Duration::from_millis(u64::from(timeout)))? else {
                    return Ok(None);
                };
                let texture = scaled(converter, &self.device, &texture, tier, maximum)?;
                Frame {
                    texture,
                    captured: Instant::now(),
                }
            }
        };
        Ok(Some(frame))
    }

    fn scaled(&mut self, frame: &Frame, tier: Tier, maximum: (u32, u32)) -> Result<Frame> {
        let texture = scaled(&mut self.small, &self.device, &frame.texture, tier, maximum)?;
        Ok(Frame {
            texture,
            captured: frame.captured,
        })
    }
}

/// Scales `texture` within `maximum` on its device.
fn scaled(
    converter: &mut preprocess::Converter,
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    tier: Tier,
    maximum: (u32, u32),
) -> Result<ID3D11Texture2D> {
    let mut desc = Default::default();
    // SAFETY: as above; the device's own context.
    let context = unsafe {
        texture.GetDesc(&mut desc);
        device.GetImmediateContext()?
    };
    converter.convert(
        device,
        &context,
        texture,
        desc,
        DXGI_MODE_ROTATION_IDENTITY,
        1.0,
        None,
        preprocess::Request {
            tier,
            maximum,
            hdr: false,
        },
        None,
    )
}

/// An encoder for pictures of `size` (later any within `room`) at `rate`:
/// hardware first.
fn encoder(
    device: &ID3D11Device,
    size: (u32, u32),
    room: (u32, u32),
    rate: Rate,
) -> Result<encoder::Encoder> {
    encoder::Encoder::hardware_within(device, size, Some(room), Format::AVC, rate, Color::Sdr)
        .or_else(|e| {
            tracing::debug!(error = %format!("{e:#}"), "voice picture: software encoder");
            encoder::Encoder::software_format(device, size, Format::AVC, rate)
        })
}

#[derive(Default)]
pub(crate) struct Encoder {
    active: Option<(encoder::Encoder, (u32, u32))>,
}

impl video::Encoder<Capture> for Encoder {
    fn encode(
        &mut self,
        source: &Capture,
        frame: &Frame,
        room: (u32, u32),
        rate: Rate,
        timestamp: i64,
        mut keyframe: bool,
    ) -> Result<Vec<Encoded>> {
        let device = &source.device;
        let size = video::Frame::size(frame);
        if let Some((enc, shape)) = self.active.as_mut()
            && *shape != size
        {
            match enc.reconfigure_stream(device, size, Format::AVC, rate, Color::Sdr) {
                Ok(true) => {
                    *shape = size;
                    keyframe = true;
                }
                Ok(false) => self.active = None,
                Err(e) => {
                    tracing::debug!(error = %format!("{e:#}"), "voice picture: encoder not resized");
                    self.active = None;
                }
            }
        }
        if self.active.is_none() {
            self.active = Some((encoder(device, size, room, rate)?, size));
            keyframe = true;
        }
        let (enc, _) = self.active.as_mut().expect("made above");
        keyframe |= enc.configure_rate(rate)?;
        enc.encode_with(
            &frame.texture,
            timestamp,
            FrameControl {
                keyframe,
                ..Default::default()
            },
            &source.cancel,
        )
    }
}
