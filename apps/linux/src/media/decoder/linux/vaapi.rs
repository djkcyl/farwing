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
