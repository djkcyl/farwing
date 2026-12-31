// SPDX-License-Identifier: LGPL-2.1-or-later
//! HEVC Main, progressive 8-bit 4:2:0. The stream uses one low-delay picture per AU.
mod parameters;

use super::{
    DecodeError, Frame,
    abi::*,
    check_cancel,
    display::{HEVC, Parameters, Pool},
    output::VisibleRect,
};
use bytes::Bytes;
use farwing_codec::syntax::{
    h264::nal::AnnexBSplitter,
    hevc::{
        Headers, Slice,
        poc::{NalKind, PocState},
        sps::SeqParameterSet,
    },
};
use farwing_libva_sys::VA_INVALID_ID;
use std::sync::atomic::AtomicBool;

pub(crate) struct Session {
    headers: Headers,
    pool: Option<Pool>,
    refs: Vec<VAPictureHEVC>,
    poc: PocState,
    fresh: bool,
    no_rasl: bool,
}

impl Session {
    pub(super) fn open(parameters: Bytes) -> Result<Self, DecodeError> {
        let mut headers = Headers::default();
        for nal in AnnexBSplitter::new(&parameters) {
            if headers
                .process(nal, None)
                .map_err(|_| DecodeError::InvalidInput)?
                .is_some()
            {
                return Err(DecodeError::InvalidInput);
            }
        }
        Ok(Self {
            headers,
            pool: None,
            refs: Vec::new(),
            poc: PocState::new(),
            fresh: true,
            no_rasl: true,
        })
    }

    pub(super) fn reset(&mut self) {
        self.refs.clear();
        self.poc = PocState::new();
        self.fresh = true;
        self.no_rasl = true;
    }

    pub(super) fn decode(
        &mut self,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        check_cancel(cancel)?;
        let mut headers = self.headers.clone();
        let result = self.decode_picture(&mut headers, data, cancel);
        match &result {
            Ok(_) => self.headers = headers,
            Err(reason) => {
                self.reset();
                if *reason == DecodeError::HardwareFailure {
                    self.pool = None;
                }
            }
        }
        result
    }

    fn decode_picture(
        &mut self,
        headers: &mut Headers,
        data: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Option<Frame>, DecodeError> {
        let mut slices: Vec<(Slice, &[u8])> = Vec::new();
        for nal in AnnexBSplitter::new(data) {
            check_cancel(cancel)?;
            let first = slices.first().map(|(slice, _)| slice);
            if let Some(slice) = headers
                .process(nal, first)
                .map_err(|_| DecodeError::InvalidInput)?
            {
                slices.push((slice, nal));
            }
        }
        let Some((first, _)) = slices.first() else {
            return Ok(None);
        };
        let kind = NalKind::new(first.nal.nal_unit_type);
        if kind.is_rasl() && self.no_rasl {
            return Ok(None);
        }
        let s = &first.sps;
        let visible = visible_rect(s)?;
        let size = (s.pic_width_in_luma_samples, s.pic_height_in_luma_samples);
        let dpb = s.sub_layer_ordering_info[usize::from(s.max_sub_layers_minus1)]
            .max_dec_pic_buffering_minus1;
        if dpb >= 16 {
            return Err(DecodeError::InvalidInput);
        }
        let count = dpb as usize + 1;
        let rebuild = self
            .pool
            .as_ref()
            .is_none_or(|p| !p.supports(&HEVC, size, count));
        if kind.is_idr() || kind.is_bla() || (rebuild && kind.is_cra()) {
            self.reset();
        }
        if (self.fresh || rebuild) && !(kind.is_idr() || kind.is_bla() || kind.is_cra()) {
            return Err(DecodeError::NeedKeyframe);
        }
        if kind.is_irap() {
            self.no_rasl = self.fresh;
        }
        if rebuild {
            // A slice selects the active SPS, including coded size and reference budget.
            self.pool = None;
            self.pool = Some(Pool::open(&HEVC, size, count)?);
        }
        let pool = self.pool.as_mut().ok_or(DecodeError::HardwareFailure)?;
        let poc = self.poc.decode_picture_poc(
            kind,
            first.nal.temporal_id,
            self.no_rasl,
            first.header.slice_pic_order_cnt_lsb.unwrap_or(0),
            s.max_pic_order_cnt_lsb(),
        );
        let mut picture = parameters::picture(first, &slices)?;
        let lists = first
            .references(poc.val)
            .map_err(|_| DecodeError::InvalidInput)?
            .0;
        // Use the RefPicListTemp0 order as VA indices. An unselected missing
        // short-term picture can coexist with a valid long-term recovery slice.
        let mut slots = picture.ReferenceFrames.iter_mut();
        let mask = (s.max_pic_order_cnt_lsb() - 1) as i32;
        for (pocs, flags, msb) in [
            (
                &lists.st_curr_before,
                VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                None,
            ),
            (
                &lists.st_curr_after,
                VA_PICTURE_HEVC_RPS_ST_CURR_AFTER,
                None,
            ),
            (
                &lists.lt_curr,
                VA_PICTURE_HEVC_LONG_TERM_REFERENCE | VA_PICTURE_HEVC_RPS_LT_CURR,
                Some(&lists.curr_delta_poc_msb_present),
            ),
            (&lists.st_foll, 0, None),
            (
                &lists.lt_foll,
                VA_PICTURE_HEVC_LONG_TERM_REFERENCE,
                Some(&lists.foll_delta_poc_msb_present),
            ),
        ] {
            for (i, &wanted) in pocs.iter().enumerate() {
                let slot = slots.next().ok_or(DecodeError::InvalidInput)?;
                let mask = if msb.is_some_and(|bits| !bits[i]) {
                    mask
                } else {
                    -1
                };
                if let Some(old) = self
                    .refs
                    .iter()
                    .find(|r| (r.pic_order_cnt & mask) == (wanted & mask))
                {
                    *slot = VAPictureHEVC { flags, ..*old };
                }
            }
        }
        let surface = pool
            .surfaces
            .iter()
            .copied()
            .find(|&id| picture.ReferenceFrames.iter().all(|r| r.picture_id != id))
            .ok_or(DecodeError::NeedKeyframe)?;
        picture.CurrPic = VAPictureHEVC {
            picture_id: surface,
            pic_order_cnt: poc.val,
            ..Default::default()
        };
        let mut controls = Vec::with_capacity(slices.len());
        let mut independent = &first.header;
        for (i, (slice, nal)) in slices.iter().enumerate() {
            if !slice.header.dependent_slice_segment_flag {
                independent = &slice.header;
            }
            let control = parameters::slice(
                &slice.header,
                independent,
                nal,
                i + 1 == slices.len(),
                &lists,
                &picture,
            )?;
            controls.push((control, *nal));
        }
        let matrix = parameters::matrix(first);
        pool.submit(
            surface,
            Parameters::Hevc(&picture, matrix.as_ref(), &controls),
            cancel,
        )?;
        self.refs.clear();
        self.refs.extend(
            picture
                .ReferenceFrames
                .into_iter()
                .filter(|frame| frame.picture_id != VA_INVALID_ID),
        );
        if !kind.is_slnr() {
            self.refs.push(picture.CurrPic);
        }
        self.fresh = false;
        first
            .header
            .pic_output_flag
            .then(|| pool.read(surface, visible, cancel))
            .transpose()
    }
}

fn visible_rect(s: &SeqParameterSet) -> Result<VisibleRect, DecodeError> {
    if s.chroma_format_idc != 1
        || s.bit_depth_luma_minus8 != 0
        || s.bit_depth_chroma_minus8 != 0
        || s.sps_scc_extension.is_some()
    {
        return Err(DecodeError::Unsupported);
    }
    let crop = &s.conformance_window;
    let axis = |size: u32, start: u32, end: u32| {
        let padding = start
            .checked_add(end)
            .filter(|&total| total < size / 2)
            .ok_or(DecodeError::InvalidInput)?;
        Ok::<_, DecodeError>((start * 2, size - padding * 2))
    };
    let (x, width) = axis(
        s.pic_width_in_luma_samples,
        crop.left_offset,
        crop.right_offset,
    )?;
    let (y, height) = axis(
        s.pic_height_in_luma_samples,
        crop.top_offset,
        crop.bottom_offset,
    )?;
    Ok(VisibleRect {
        x,
        y,
        width,
        height,
    })
}
