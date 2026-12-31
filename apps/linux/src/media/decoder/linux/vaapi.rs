//! VA-API VLD sessions sharing one DRM inventory and owned NV12 readback.
mod av1;
mod display;
mod h264;
mod hevc;
mod output;

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
mod abi {
    include!(concat!(env!("OUT_DIR"), "/va_decode.rs"));
}

use crate::media::{VideoCodec, decode_api::DecodeError};
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub(super) struct Frame {
    pub(super) width: u32,
    pub(super) height: u32,
    /// NV12: luma followed by UV, both with the visible width rounded up to a pair.
    pub(super) data: Vec<u8>,
}

pub(super) use display::max_size;

pub(super) enum Session {
    H264(Box<h264::Session>),
    Hevc(Box<hevc::Session>),
    Av1(Box<av1::Session>),
}

impl Session {
    pub(super) fn open(
        codec: VideoCodec,
        width: u32,
        height: u32,
        parameters: Bytes,
    ) -> Result<Self, DecodeError> {
        match codec {
            VideoCodec::H264 => Ok(Self::H264(Box::new(h264::Session::open(
                width, height, parameters,
            )?))),
            VideoCodec::H265 => Ok(Self::Hevc(Box::new(hevc::Session::open(parameters)?))),
            VideoCodec::Av1 => Ok(Self::Av1(Box::new(av1::Session::open(
                width, height, parameters,
            )?))),
        }
    }

    pub(super) fn reset(&mut self) {
        match self {
            Self::H264(session) => session.reset(),
            Self::Hevc(session) => session.reset(),
            Self::Av1(session) => session.reset(),
        }
    }

    pub(super) fn decode(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        match self {
            Self::H264(session) => session.decode(data, cancel),
            Self::Hevc(session) => session.decode(data, cancel),
            Self::Av1(session) => session.decode(data, cancel),
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), DecodeError> {
    if cancel.load(Ordering::Acquire) {
        Err(DecodeError::Closed)
    } else {
        Ok(())
    }
}

// Exercise the same readback and conversion on CI without requiring a DRM node.
#[cfg(all(test, any(target_arch = "x86", target_arch = "x86_64")))]
#[test]
fn odd_av1_readback_matches_software_pixels() {
    use super::{
        CpuPixels, CpuVideoFrame, DecoderBackend, DecoderPreference, NativeVideoDecoder, Picture,
        PlaybackTarget, RenderColor,
    };
    use farwing_codec::syntax::av1::visible;
    use farwing_libva_sys::{VA_FOURCC_NV12, VAImage};
    use output::{VisibleRect, pack_planes};

    let (width, height) = (1269, 715);
    let au = visible::declare(
        fixture!("matrix/av1_8_1280x720.obu").to_vec(),
        (width, height),
    );
    let mut decoder = NativeVideoDecoder::open(
        VideoCodec::Av1,
        width,
        height,
        60,
        DecoderPreference::from_hardware(false),
        farwing_net::av1::parameters(&au).unwrap(),
        &PlaybackTarget::default(),
    )
    .unwrap();
    let Picture::Surface(reference) = decoder.push(&au, 1).frames.pop().unwrap().picture else {
        panic!("expected a display surface")
    };
    assert_eq!(reference.size(), (width, height));
    let CpuPixels::Nv12(data) = &reference.pixels else {
        panic!("expected NV12")
    };
    let pitch = reference.coded_width;
    let mut image = VAImage {
        width: pitch as u16,
        height: reference.coded_height as u16,
        num_planes: 2,
        pitches: [pitch, pitch, 0],
        offsets: [0, pitch * reference.coded_height, 0],
        ..VAImage::default()
    };
    image.format.fourcc = VA_FOURCC_NV12;
    let rect = VisibleRect {
        x: 0,
        y: 0,
        width,
        height,
    };
    let packed = pack_planes(data.len(), &image, rect, |at, size| &data[at..at + size]).unwrap();
    let surface = CpuVideoFrame::from(Frame {
        width,
        height,
        data: packed,
    });
    assert_eq!(surface.size(), reference.size());
    assert!(
        surface.rgba(RenderColor::default()).unwrap()
            == reference.rgba(RenderColor::default()).unwrap()
    );
}
