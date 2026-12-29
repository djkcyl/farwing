//! Decoder configuration and failover. Native resources stay on the decoding thread.
use super::{VideoCodec, VideoFormatSignature, same_configuration};
use crate::media::{
    decode_api::{DecodeError, DecoderNotification},
    decoder_result::{VideoDecodeResult, should_fallback},
    selection::DecoderPreference,
};
use anyhow::Result;
use bytes::Bytes;

pub struct OpenRequest<'a, D: DecoderBackend> {
    pub candidate: D::Candidate,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub extra_data: Bytes,
    pub target: D::Target,
    pub preference: DecoderPreference,
    pub recovered: bool,
    pub lease: Option<&'a D::Lease>,
}

/// Only the native decoder knows the available devices and output surface.
/// No Send bound: a decoder or its capacity lease may be thread-affine.
pub trait DecoderBackend: Sized {
    type Candidate: Copy + Eq + std::fmt::Debug;
    type Target: Clone;
    type Lease;

    fn preferred_candidates(
        codec: VideoCodec,
        preference: DecoderPreference,
        target: &Self::Target,
    ) -> Vec<Self::Candidate>;
    fn supports(
        candidate: Self::Candidate,
        codec: VideoCodec,
        format: VideoFormatSignature,
    ) -> bool;
    fn open_candidate(request: OpenRequest<'_, Self>) -> Result<Self>;
    fn candidate(&self) -> Self::Candidate;
    fn target(&self) -> &Self::Target;
    fn label(&self) -> &str;
    fn is_software(&self) -> bool;
    fn set_notification(&mut self, notification: DecoderNotification);

    /// Retain a scarce slot while a replacement for the same stream is opened.
    fn lease(&self) -> Option<Self::Lease> {
        None
    }
    fn blocked_reason(_error: &anyhow::Error) -> Option<String> {
        None
    }

    fn open(
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: DecoderPreference,
        extra_data: Bytes,
        target: &Self::Target,
    ) -> Result<Self> {
        let mut last_error = None;
        for candidate in Self::preferred_candidates(codec, preference, target) {
            match Self::open_candidate(OpenRequest {
                candidate,
                codec,
                width,
                height,
                frame_rate,
                extra_data: extra_data.clone(),
                target: target.clone(),
                preference,
                recovered: last_error.is_some(),
                lease: None,
            }) {
                Ok(decoder) => return Ok(decoder),
                Err(error) => {
                    tracing::debug!(?candidate, %error, "native decoder candidate unavailable");
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| DecodeError::NoBackend.into()))
    }
}

struct Candidate<C> {
    kind: C,
    enabled: bool,
}

pub struct DecoderPool<D: DecoderBackend> {
    decoder: Option<D>,
    candidates: Vec<Candidate<D::Candidate>>,
    active: usize,
    codec: VideoCodec,
    format: Option<VideoFormatSignature>,
    width: u32,
    height: u32,
    frame_rate: u32,
    preference: DecoderPreference,
    extra_data: Bytes,
    error_count: u32,
    notification: DecoderNotification,
    callback_result: Option<VideoDecodeResult>,
    blocked_reason: Option<String>,
    lease: Option<D::Lease>,
    target: D::Target,
}

pub struct DecoderTransition {
    /// A replaced/released decoder invalidates its inflight generation even if
    /// its replacement fails to initialize.
    pub replaced: bool,
    pub result: Option<VideoDecodeResult>,
}

impl<D: DecoderBackend> DecoderPool<D> {
    pub fn new(
        decoder: D,
        codec: VideoCodec,
        width: u32,
        height: u32,
        frame_rate: u32,
        preference: DecoderPreference,
        extra_data: Bytes,
    ) -> Self {
        let candidates = D::preferred_candidates(codec, preference, decoder.target())
            .into_iter()
            .map(|kind| Candidate {
                kind,
                enabled: true,
            })
            .collect::<Vec<_>>();
        let active = candidates
            .iter()
            .position(|entry| entry.kind == decoder.candidate())
            .expect("opened decoder belongs to the configured candidate list");
        Self {
            target: decoder.target().clone(),
            blocked_reason: None,
            lease: decoder.lease(),
            decoder: Some(decoder),
            candidates,
            active,
            codec,
            format: None,
            width,
            height,
            frame_rate,
            preference,
            extra_data,
            error_count: 0,
            notification: DecoderNotification::default(),
            callback_result: None,
        }
    }

    /// The decoder opened on the first frame already has this configuration
    /// (its visible size, on a candidate that supports it): the first
    /// keyframe keeps it instead of replacing it with an identical one.
    pub fn adopt_format(&mut self, format: Option<VideoFormatSignature>) {
        let Some(format) = format else {
            return;
        };
        if self.width == format.visible_width
            && self.height == format.visible_height
            && self
                .candidates
                .get(self.active)
                .is_some_and(|entry| D::supports(entry.kind, self.codec, format))
        {
            self.format = Some(format);
        }
    }

    pub fn label(&self) -> &str {
        self.decoder
            .as_ref()
            .map_or(crate::i18n::t().session.waiting_for_decoder, D::label)
    }

    pub fn decoder(&mut self) -> Option<&mut D> {
        self.decoder.as_mut()
    }

    pub fn is_software(&self) -> bool {
        self.decoder.as_ref().is_some_and(D::is_software)
    }

    pub fn blocked_reason(&self) -> Option<&str> {
        self.blocked_reason.as_deref()
    }

    pub fn set_notification(&mut self, notification: DecoderNotification) {
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.set_notification(notification.clone());
        }
        self.notification = notification;
    }

    pub fn callback_failed(&mut self, error: &anyhow::Error) {
        // Output errors change adapter state; the next Decode consumes that
        // state. They do not immediately recreate a decoder or send a PLI.
        self.callback_result = Some(
            if matches!(
                error.downcast_ref::<DecodeError>(),
                Some(DecodeError::Unsupported | DecodeError::HardwareFailure)
            ) {
                VideoDecodeResult::Fallback
            } else {
                VideoDecodeResult::RequestKeyframe
            },
        );
    }

    pub fn callback_result(&self) -> Option<VideoDecodeResult> {
        self.callback_result
    }

    pub fn prepare(
        &mut self,
        codec: VideoCodec,
        format: Option<VideoFormatSignature>,
        keyframe: bool,
        parameter_sets: Bytes,
    ) -> DecoderTransition {
        let codec_changed = codec != self.codec;
        // A new codec/configuration must never be seeded with the first stream's
        // VPS/SPS/PPS. Keep the latest keyframe parameters for backend replacement.
        if keyframe && (codec_changed || !parameter_sets.is_empty()) {
            self.extra_data = parameter_sets;
        }
        let format_changed = format.is_some_and(|next| {
            self.format
                .is_none_or(|current| !same_configuration(current, next))
        });
        if !codec_changed && !format_changed {
            // Cropping origin is decoder output metadata, not one of the six
            // Configure comparison fields.
            if format.is_some() {
                self.format = format;
            }
            return DecoderTransition {
                replaced: false,
                result: None,
            };
        }
        if !keyframe {
            return DecoderTransition {
                replaced: false,
                result: Some(VideoDecodeResult::RequestKeyframe),
            };
        }
        if codec_changed {
            self.codec = codec;
            self.candidates = D::preferred_candidates(codec, self.preference, &self.target)
                .into_iter()
                .map(|kind| Candidate {
                    kind,
                    enabled: true,
                })
                .collect();
            self.active = 0;
            self.format = None;
        }
        self.release();
        let width = format.map_or(self.width, |format| format.visible_width);
        let height = format.map_or(self.height, |format| format.visible_height);
        let initialized = self.select(width, height, format);
        if initialized {
            self.width = width;
            self.height = height;
            self.format = format;
            tracing::info!(
                ?codec,
                ?format,
                decoder = self.label(),
                "decoder configuration replaced"
            );
        }
        // Per-frame geometry reconfiguration retains candidate validity; only
        // external Configure or a new codec re-enables the full candidate set.
        DecoderTransition {
            replaced: true,
            result: (!initialized).then_some(VideoDecodeResult::Error),
        }
    }

    pub fn complete(
        &mut self,
        result: VideoDecodeResult,
        keyframe: bool,
        input_format: Option<VideoFormatSignature>,
    ) -> DecoderTransition {
        if !should_fallback(&mut self.error_count, result, keyframe) {
            return DecoderTransition {
                replaced: false,
                result: Some(result),
            };
        }
        let failed_index = self.active;
        let Some(failed) = self.candidates.get(failed_index).map(|entry| entry.kind) else {
            return DecoderTransition {
                replaced: false,
                result: Some(VideoDecodeResult::Error),
            };
        };
        let enabled_count = self.candidates.iter().filter(|entry| entry.enabled).count();
        if enabled_count > 1 {
            self.candidates[self.active].enabled = false;
        }
        if let Some(format) = input_format {
            self.width = format.visible_width;
            self.height = format.visible_height;
            if let Some(current) = self.format.as_mut() {
                current.coded_width = format.coded_width;
                current.coded_height = format.coded_height;
                current.visible_width = format.visible_width;
                current.visible_height = format.visible_height;
            }
        }
        tracing::warn!(
            ?failed,
            ?result,
            errors = self.error_count,
            enabled_count,
            width = self.width,
            height = self.height,
            "decoder fallback transition"
        );
        self.release();
        let format = self.format.or(input_format);
        let mut initialized = self.select(self.width, self.height, format);
        if !initialized && enabled_count > 1 {
            // Other adapters may be alive but lack this stream's format. Only
            // after exhausting alternatives, recover the last usable candidate.
            self.candidates[failed_index].enabled = true;
            initialized = self.select_candidates(
                std::iter::once(failed_index),
                self.width,
                self.height,
                format,
            );
        }
        DecoderTransition {
            replaced: true,
            // Initialize immediately but do not retry the failed frame.
            result: Some(if initialized {
                VideoDecodeResult::RequestKeyframe
            } else {
                VideoDecodeResult::Error
            }),
        }
    }

    fn release(&mut self) {
        self.decoder.take();
        self.error_count = 0;
        self.callback_result = None;
    }

    fn select(&mut self, width: u32, height: u32, format: Option<VideoFormatSignature>) -> bool {
        self.select_candidates(0..self.candidates.len(), width, height, format)
    }

    fn select_candidates(
        &mut self,
        indices: impl IntoIterator<Item = usize>,
        width: u32,
        height: u32,
        format: Option<VideoFormatSignature>,
    ) -> bool {
        self.error_count = 0;
        self.blocked_reason = None;
        for index in indices {
            let entry = &self.candidates[index];
            if !entry.enabled {
                continue;
            }
            // Match actual stream parameters before choosing a backend. In
            // particular H264 4:4:4 belongs to the software candidate, rather
            // than losing its first keyframe to a predictable hardware error.

            if format.is_some_and(|format| !D::supports(entry.kind, self.codec, format)) {
                continue;
            }

            match D::open_candidate(OpenRequest {
                candidate: entry.kind,
                codec: self.codec,
                width,
                height,
                frame_rate: self.frame_rate,
                extra_data: self.extra_data.clone(),
                target: self.target.clone(),
                preference: self.preference,
                recovered: self.candidates.iter().any(|c| !c.enabled),
                lease: self.lease.as_ref(),
            }) {
                Ok(mut decoder) => {
                    self.lease = decoder.lease();
                    decoder.set_notification(self.notification.clone());

                    self.target = decoder.target().clone();
                    self.active = index;
                    self.decoder = Some(decoder);
                    return true;
                }
                Err(error) => {
                    if let Some(reason) = D::blocked_reason(&error) {
                        self.blocked_reason = Some(reason);
                    }
                    tracing::warn!(candidate = ?entry.kind, %error,
                        width, height, "decoder candidate rejected current configuration");
                }
            }
        }

        self.lease = None;
        false
    }
}
