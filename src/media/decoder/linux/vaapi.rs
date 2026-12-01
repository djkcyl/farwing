//! Progressive 8-bit 4:2:0 H.264 decoding and owned NV12 readback.
//! Adapted from linux-port 32b412c8dd90e4b47a7286cad8c4438431ad6753,
//! src/platform/linux/decoder/vaapi/{mod,avc}.rs.
mod display;
mod output;
mod parameters;
mod ref_list;

use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use farwing_codec::syntax::h264::{
    Error,
    headers::{Headers, Slice},
    nal::{AnnexBSplitter, parse_nal_unit},
    poc::{PocSlice, PocSps, PocState, derive_poc},
    ref_list::{DpbEntry, PicStructure, RefMarking, perform_marking},
    slice_header::{RefPicListModificationOp, SliceHeader, SliceType},
    sps::{FrameCropping, Sps},
};
use farwing_libva_sys::VAProfile;

use crate::media::decode_api::DecodeError;
use display::Pool;
use output::VisibleRect;

pub(super) fn max_size() -> Option<(u32, u32)> {
    display::max_size()
}

#[derive(Debug)]
pub(super) struct Frame {
    pub(super) width: u32,
    pub(super) height: u32,
    /// Tight NV12: all luma rows followed by the interleaved UV rows.
    pub(super) data: Vec<u8>,
}

pub(super) struct Session {
    headers: Headers,
    pool: Option<Pool>,
    poc: PocState,
    refs: Vec<DpbEntry>,
    mmco5: bool,
    prev_top: i32,
    need_idr: bool,
    prev_ref_frame_num: Option<u32>,
}

impl Session {
    pub(super) fn open(width: u32, height: u32, parameters: Bytes) -> Result<Self, DecodeError> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(DecodeError::InvalidInput);
        }
        let mut headers = Headers::new();
        let mut sps = None;
        let mut sps_count = 0;
        let mut parameter_count = 0;
        for nal in AnnexBSplitter::new(&parameters) {
            let kind = nal.first().ok_or(DecodeError::InvalidInput)? & 31;
            if !matches!(kind, 7 | 8) {
                return Err(DecodeError::InvalidInput);
            }
            headers.process(nal).map_err(parse_error)?;
            parameter_count += 1;
            if kind == 7 {
                sps = Some(nal);
                sps_count += 1;
            }
        }
        if !parameters.is_empty() && parameter_count == 0 {
            return Err(DecodeError::InvalidInput);
        }
        let pool = if let Some(nal) = sps.filter(|_| sps_count == 1) {
            let nal = parse_nal_unit(nal).map_err(|_| DecodeError::InvalidInput)?;
            let sps = Sps::parse(&nal.rbsp).map_err(|_| DecodeError::InvalidInput)?;
            let stream = Stream::from_sps(&sps)?;
            Pool::open(stream.profiles, stream.coded, stream.surfaces)?
        } else {
            // Until a slice activates its SPS, establish a real context at
            // the requested size. The first IDR may select a different one.
            Pool::open(
                &display::PROFILES,
                (width.next_multiple_of(16), height.next_multiple_of(16)),
                2,
            )?
        };
        Ok(Self {
            headers,
            pool: Some(pool),
            poc: PocState::default(),
            refs: Vec::new(),
            mmco5: false,
            prev_top: 0,
            need_idr: true,
            prev_ref_frame_num: None,
        })
    }

    pub(super) fn reset(&mut self) {
        // In-band and negotiated SPS/PPS survive a reset. A subsequent IDR
        // may omit them, and old negotiation bytes must not overwrite them.
        self.refs.clear();
        self.poc = PocState::default();
        self.mmco5 = false;
        self.prev_top = 0;
        self.need_idr = true;
        self.prev_ref_frame_num = None;
    }

    pub(super) fn decode(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        let result = self.decode_inner(data, cancel);
        if let Err(error) = &result {
            self.reset();
            if *error == DecodeError::HardwareFailure {
                self.pool = None;
            }
        }
        result
    }

    fn decode_inner(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        check_cancel(cancel)?;
        // Invalid and canceled access units cannot change the parameter registry.
        let mut headers = self.headers.clone();
        let mut slices = Vec::new();
        let mut first = None::<Slice<'_>>;
        let mut has_nal = false;
        for nal in AnnexBSplitter::new(data) {
            check_cancel(cancel)?;
            has_nal = true;
            let Some(slice) = headers.process(nal).map_err(parse_error)? else {
                continue;
            };
            let head = &slice.header;
            if head.field_pic_flag
                || slice.pps.num_slice_groups_minus1 != 0
                || head.redundant_pic_cnt != 0
                || matches!(head.slice_type, SliceType::SP | SliceType::SI)
            {
                return Err(DecodeError::Unsupported);
            }
            if let Some(previous) = &first {
                let old = &previous.header;
                if previous.sps != slice.sps
                    || previous.pps != slice.pps
                    || (previous.nal_unit_type == 5) != (slice.nal_unit_type == 5)
                    || (previous.nal_ref_idc == 0) != (slice.nal_ref_idc == 0)
                    || old.frame_num != head.frame_num
                    || old.idr_pic_id != head.idr_pic_id
                    || old.pic_parameter_set_id != head.pic_parameter_set_id
                    || old.pic_order_cnt_lsb != head.pic_order_cnt_lsb
                    || old.delta_pic_order_cnt_bottom != head.delta_pic_order_cnt_bottom
                    || old.delta_pic_order_cnt != head.delta_pic_order_cnt
                {
                    return Err(DecodeError::InvalidInput);
                }
            }
            if slices
                .last()
                .map_or(head.first_mb_in_slice != 0, |prev: &PictureSlice<'_>| {
                    prev.header.first_mb_in_slice >= head.first_mb_in_slice
                })
            {
                // Missing first slice or arbitrary slice ordering.
                return Err(DecodeError::NeedKeyframe);
            }
            slices.push(PictureSlice {
                nal,
                header: head.clone(),
                data_cursor: slice.slice_data_cursor,
            });
            if first.is_none() {
                first = Some(slice);
            }
        }
        if !has_nal {
            return Err(DecodeError::InvalidInput);
        }
        check_cancel(cancel)?;
        let Some(first) = first else {
            self.headers = headers;
            return Ok(None);
        };
        let Slice {
            header: head,
            sps,
            pps,
            nal_unit_type,
            nal_ref_idc,
            ..
        } = first;
        let idr = nal_unit_type == 5;
        let is_reference = nal_ref_idc != 0;
        if self.need_idr && !idr {
            return Err(DecodeError::NeedKeyframe);
        }
        if idr {
            self.reset();
        }
        let max_frame_num = 1u32 << (sps.log2_max_frame_num_minus4 + 4);
        if let Some(previous) = self.prev_ref_frame_num {
            let next = (previous + 1) % max_frame_num;
            if head.frame_num != previous
                && head.frame_num != next
                && !slices
                    .iter()
                    .all(|slice| self.is_ltr_recovery(&slice.header))
            {
                return Err(DecodeError::NeedKeyframe);
            }
        }
        let stream = Stream::from_sps(&sps)?;
        let mut poc_state = self.poc.clone();
        let poc = derive_poc(
            &PocSps {
                pic_order_cnt_type: sps.pic_order_cnt_type,
                log2_max_pic_order_cnt_lsb_minus4: sps.log2_max_pic_order_cnt_lsb_minus4,
                log2_max_frame_num_minus4: sps.log2_max_frame_num_minus4,
                delta_pic_order_always_zero_flag: sps.delta_pic_order_always_zero_flag,
                offset_for_non_ref_pic: sps.offset_for_non_ref_pic,
                offset_for_top_to_bottom_field: sps.offset_for_top_to_bottom_field,
                num_ref_frames_in_pic_order_cnt_cycle: sps.num_ref_frames_in_pic_order_cnt_cycle,
                offset_for_ref_frame: sps.offset_for_ref_frame.clone(),
                frame_mbs_only_flag: true,
            },
            &PocSlice {
                is_reference,
                is_idr: idr,
                frame_num: head.frame_num,
                field_pic_flag: false,
                bottom_field_flag: false,
                pic_order_cnt_lsb: head.pic_order_cnt_lsb,
                delta_pic_order_cnt_bottom: head.delta_pic_order_cnt_bottom,
                delta_pic_order_cnt: head.delta_pic_order_cnt,
                prev_had_mmco5: self.mmco5,
                prev_reference_top_foc_for_mmco5: self.prev_top,
            },
            &mut poc_state,
        )
        .map_err(|_| DecodeError::InvalidInput)?;

        if self
            .pool
            .as_ref()
            .is_none_or(|pool| !pool.supports(stream.profiles, stream.coded, stream.surfaces))
        {
            if !self.refs.is_empty() {
                return Err(DecodeError::NeedKeyframe);
            }
            self.pool = None;
            check_cancel(cancel)?;
            self.pool = Some(Pool::open(stream.profiles, stream.coded, stream.surfaces)?);
        }
        let pool = self.pool.as_mut().ok_or(DecodeError::HardwareFailure)?;
        let (index, surface) = pool
            .surfaces
            .iter()
            .copied()
            .enumerate()
            .find(|(index, _)| self.refs.iter().all(|r| r.dpb_key as usize != *index))
            .ok_or(DecodeError::NeedKeyframe)?;
        let mut picture = parameters::picture(
            &sps,
            &pps,
            &head,
            is_reference,
            &poc,
            surface,
            &self.refs,
            pool,
        );
        let mut matrix = parameters::iq_matrix(&sps, &pps);
        let mut slice_parameters = Vec::with_capacity(slices.len());
        let mut slice_data = Vec::new();
        for slice in &slices {
            check_cancel(cancel)?;
            let offset = u32::try_from(slice_data.len()).map_err(|_| DecodeError::InvalidInput)?;
            slice_parameters.push(parameters::slice(
                slice,
                offset,
                &self.refs,
                pool,
                poc.pic_order_cnt,
                max_frame_num,
            )?);
            slice_data.extend_from_slice(slice.nal);
        }
        let data = pool.decode(
            surface,
            &mut picture,
            &mut matrix,
            &mut slice_parameters,
            &mut slice_data,
            stream.visible,
            cancel,
        )?;

        self.poc = poc_state;
        self.mmco5 = false;
        if is_reference {
            let marking = head
                .dec_ref_pic_marking
                .as_ref()
                .ok_or(DecodeError::InvalidInput)?;
            let ops = marking
                .adaptive_marking
                .as_ref()
                .map(|ops| ops.iter().map(parameters::mmco).collect::<Vec<_>>());
            let mut entry = DpbEntry {
                frame_num: head.frame_num,
                top_field_order_cnt: poc.top_field_order_cnt,
                bottom_field_order_cnt: poc.bottom_field_order_cnt,
                pic_order_cnt: poc.pic_order_cnt,
                structure: PicStructure::Frame,
                marking: RefMarking::ShortTerm,
                long_term_frame_idx: 0,
                dpb_key: index as u32,
                field_markings: [RefMarking::ShortTerm; 2],
            };
            self.mmco5 = perform_marking(
                &mut self.refs,
                &mut entry,
                sps.max_num_ref_frames,
                idr,
                marking.long_term_reference_flag,
                marking.no_output_of_prior_pics_flag,
                ops.as_deref(),
                head.frame_num,
                max_frame_num,
            );
            if self.mmco5 {
                // §8.2.1: MMCO 5 rebases the current picture's order to zero.
                let origin = entry.pic_order_cnt;
                entry.frame_num = 0;
                entry.top_field_order_cnt = entry
                    .top_field_order_cnt
                    .checked_sub(origin)
                    .ok_or(DecodeError::InvalidInput)?;
                entry.bottom_field_order_cnt = entry
                    .bottom_field_order_cnt
                    .checked_sub(origin)
                    .ok_or(DecodeError::InvalidInput)?;
                entry.pic_order_cnt = 0;
                self.poc = PocState::default();
            }
            self.refs
                .retain(|entry| entry.marking != RefMarking::Unused);
            self.prev_top = entry.top_field_order_cnt;
            self.prev_ref_frame_num = Some(entry.frame_num);
            self.refs.push(entry);
            if self.refs.len() >= stream.surfaces {
                return Err(DecodeError::NeedKeyframe);
            }
        }
        check_cancel(cancel)?;
        self.headers = headers;
        self.need_idr = false;
        Ok(Some(Frame {
            width: stream.visible.width,
            height: stream.visible.height,
            data,
        }))
    }

    fn is_ltr_recovery(&self, head: &SliceHeader) -> bool {
        // Farwing's reference recovery can bridge a missing frame_num only
        // when the P slice names a long-term reference we actually hold.
        head.slice_type == SliceType::P
            && head.num_ref_idx_l0_active_minus1 == 0
            && matches!(head.ref_pic_list_modification.modifications_l0.as_slice(),
                [RefPicListModificationOp::LongTerm(index)] if self.refs.iter().any(|entry|
                    entry.marking == RefMarking::LongTerm && entry.long_term_frame_idx == *index))
    }
}

struct PictureSlice<'a> {
    nal: &'a [u8],
    header: SliceHeader,
    data_cursor: (usize, u8),
}

struct Stream {
    profiles: &'static [VAProfile::Type],
    coded: (u32, u32),
    visible: VisibleRect,
    surfaces: usize,
}

impl Stream {
    fn from_sps(sps: &Sps) -> Result<Self, DecodeError> {
        use VAProfile::*;
        if !sps.frame_mbs_only_flag
            || sps.chroma_format_idc != 1
            || sps.bit_depth_luma_minus8 != 0
            || sps.bit_depth_chroma_minus8 != 0
            || sps.pic_width_in_mbs_minus1 >= 1024
            || sps.pic_height_in_map_units_minus1 >= 1024
            || sps.max_num_ref_frames > 16
        {
            return Err(DecodeError::Unsupported);
        }
        let profiles: &[VAProfile::Type] = match sps.profile_idc {
            66 if sps.constraint_set_flags & 2 != 0 => &[
                VAProfileH264ConstrainedBaseline,
                VAProfileH264Main,
                VAProfileH264High,
                VAProfileH264Baseline,
            ],
            66 => &[VAProfileH264Baseline],
            77 => &[VAProfileH264Main, VAProfileH264High],
            100 => &[VAProfileH264High],
            _ => return Err(DecodeError::Unsupported),
        };
        let coded = (
            (sps.pic_width_in_mbs_minus1 + 1) * 16,
            (sps.pic_height_in_map_units_minus1 + 1) * 16,
        );
        let visible = visible_rect(coded, sps.frame_cropping.as_ref())?;
        // Pool holds the SPS reference budget plus the target picture. Output
        // is copied, so the renderer never holds a reference surface.
        let surfaces = sps.max_num_ref_frames.max(1) as usize + 1;
        Ok(Self {
            profiles,
            coded,
            visible,
            surfaces,
        })
    }
}

fn visible_rect(
    coded: (u32, u32),
    crop: Option<&FrameCropping>,
) -> Result<VisibleRect, DecodeError> {
    let (left, right, top, bottom) =
        crop.map_or((0, 0, 0, 0), |c| (c.left, c.right, c.top, c.bottom));
    // The crop unit is two pixels in both axes for progressive 4:2:0.
    let pixels = |units: u32| units.checked_mul(2).ok_or(DecodeError::InvalidInput);
    let (x, y) = (pixels(left)?, pixels(top)?);
    let width = coded
        .0
        .checked_sub(x)
        .and_then(|w| w.checked_sub(right.checked_mul(2)?))
        .filter(|w| *w > 0)
        .ok_or(DecodeError::InvalidInput)?;
    let height = coded
        .1
        .checked_sub(y)
        .and_then(|h| h.checked_sub(bottom.checked_mul(2)?))
        .filter(|h| *h > 0)
        .ok_or(DecodeError::InvalidInput)?;
    Ok(VisibleRect {
        x,
        y,
        width,
        height,
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), DecodeError> {
    if cancel.load(Ordering::Acquire) {
        Err(DecodeError::Closed)
    } else {
        Ok(())
    }
}

fn parse_error(error: Error) -> DecodeError {
    match error {
        Error::Unsupported(_) => DecodeError::Unsupported,
        Error::NeedKeyframe => DecodeError::NeedKeyframe,
        Error::Cancelled | Error::Closed => DecodeError::Closed,
        Error::Allocation => DecodeError::Backend,
        Error::Truncated | Error::Invalid(_) => DecodeError::InvalidInput,
    }
}

#[cfg(test)]
mod tests;
