//! One ordinary video SSRC, with only SDP-negotiated codec payload types.
use super::{
    format::{Codec, Format},
    lock,
};
use async_trait::async_trait;
use bytes::Bytes;
use std::{
    any::Any,
    sync::{Arc, Mutex},
};
use webrtc::{
    Error,
    rtp::packet::Packet,
    rtp_transceiver::rtp_codec::{RTCRtpCodecParameters, RTPCodecType},
    track::track_local::{TrackLocal, TrackLocalContext, TrackLocalWriter},
};

struct BoundSnapshot {
    id: String,
    ssrc: u32,
    codecs: Vec<RTCRtpCodecParameters>,
    h264_pt: Option<u8>,
    h265_pt: Option<u8>,
    av1_420_pt: Option<u8>,
    av1_444_pt: Option<u8>,
    mid_ext: Option<(u8, Bytes)>,
    write_stream: Arc<dyn TrackLocalWriter + Send + Sync>,
}

impl BoundSnapshot {
    fn from_context(context: &TrackLocalContext) -> Self {
        let codecs = context.codec_parameters().to_vec();
        let resolve = |codec: Codec, chroma_444: bool| -> Option<u8> {
            codecs
                .iter()
                .filter(|p| p.capability.mime_type.eq_ignore_ascii_case(codec.mime()))
                .filter(|p| {
                    codec != Codec::Av1
                        || crate::media::av1::rtp_profile(&p.capability.sdp_fmtp_line)
                            .is_some_and(|profile| profile >= u8::from(chroma_444))
                })
                .min_by_key(|p| {
                    if codec == Codec::Av1 {
                        crate::media::av1::rtp_profile(&p.capability.sdp_fmtp_line).unwrap_or(255)
                    } else {
                        0
                    }
                })
                .map(|p| p.payload_type)
        };
        let mid_ext = context.mid().and_then(|mid| {
            context
                .header_extensions()
                .iter()
                .find(|e| e.uri == "urn:ietf:params:rtp-hdrext:sdes:mid")
                .map(|ext| (ext.id as u8, Bytes::copy_from_slice(mid.as_bytes())))
        });
        Self {
            id: context.id(),
            ssrc: context.ssrc(),
            h264_pt: resolve(Codec::H264, false),
            h265_pt: resolve(Codec::H265, false),
            av1_420_pt: resolve(Codec::Av1, false),
            av1_444_pt: resolve(Codec::Av1, true),
            mid_ext,
            write_stream: context.write_stream(),
            codecs,
        }
    }
    fn payload_type(&self, format: Format) -> Option<u8> {
        match format.codec {
            Codec::H264 => self.h264_pt,
            Codec::H265 => self.h265_pt,
            Codec::Av1 if format.chroma == 3 => self.av1_444_pt,
            Codec::Av1 => self.av1_420_pt,
        }
    }
}

pub(crate) struct VideoTrack {
    id: String,
    preferred: Codec,
    negotiated: Mutex<Arc<super::format::Negotiated>>,
    binding: Mutex<Option<Arc<BoundSnapshot>>>,
}
impl VideoTrack {
    pub fn new(index: usize, preferred: Codec, negotiated: Arc<super::format::Negotiated>) -> Self {
        Self {
            id: format!("video_{index}"),
            preferred,
            negotiated: Mutex::new(negotiated),
            binding: Mutex::new(None),
        }
    }
    pub fn mid_len(&self) -> usize {
        lock(&self.binding)
            .as_ref()
            .and_then(|b| b.mid_ext.as_ref())
            .map_or(0, |(_, v)| v.len())
    }
    pub fn configure(&self, negotiated: Arc<super::format::Negotiated>) {
        let mut current = lock(&self.negotiated);
        if let Some(binding) = lock(&self.binding).as_ref() {
            negotiated.bind_codecs(&binding.codecs);
        }
        *current = negotiated;
    }
    pub async fn write(&self, format: Format, mut packet: Packet) -> webrtc::error::Result<usize> {
        let Some(binding) = lock(&self.binding).clone() else {
            return Ok(0);
        };
        let payload = binding
            .payload_type(format)
            .ok_or(Error::ErrUnsupportedCodec)?;
        packet.header.ssrc = binding.ssrc;
        packet.header.payload_type = payload;
        if let Some((ext_id, mid)) = &binding.mid_ext {
            packet.header.set_extension(*ext_id, mid.clone())?;
        }
        binding.write_stream.write_rtp(&packet).await
    }
}
#[async_trait]
impl TrackLocal for VideoTrack {
    async fn bind(
        &self,
        context: &TrackLocalContext,
    ) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let selected = context
            .codec_parameters()
            .iter()
            .find(|c| {
                c.capability
                    .mime_type
                    .eq_ignore_ascii_case(self.preferred.mime())
            })
            .or_else(|| {
                context.codec_parameters().iter().find(|c| {
                    [Codec::Av1, Codec::H265, Codec::H264].iter().any(|codec| {
                        let negotiated = lock(&self.negotiated);
                        (negotiated.choices.is_empty() || negotiated.supports_codec(*codec))
                            && c.capability.mime_type.eq_ignore_ascii_case(codec.mime())
                    })
                })
            })
            .cloned()
            .ok_or(Error::ErrUnsupportedCodec)?;
        lock(&self.negotiated).bind_codecs(context.codec_parameters());
        *lock(&self.binding) = Some(Arc::new(BoundSnapshot::from_context(context)));
        Ok(selected)
    }
    async fn unbind(&self, context: &TrackLocalContext) -> webrtc::error::Result<()> {
        let mut binding = lock(&self.binding);
        if binding.as_ref().is_some_and(|b| b.id == context.id()) {
            *binding = None;
            Ok(())
        } else {
            Err(Error::ErrUnbindFailed)
        }
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn rid(&self) -> Option<&str> {
        None
    }
    fn stream_id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Video
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}
