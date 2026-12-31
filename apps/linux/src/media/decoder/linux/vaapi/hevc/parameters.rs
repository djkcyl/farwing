// SPDX-License-Identifier: LGPL-2.1-or-later
//! VA-API long-format HEVC buffers for the shared HEVC parser.
use super::super::abi::*;
use super::{DecodeError, Slice};
use farwing_codec::syntax::hevc::{
    dpb::RpsPocLists,
    poc::NalKind,
    scaling_list::ScalingListData,
    scan::up_right_diagonal,
    slice::{SliceSegmentHeader, SliceType},
};
use farwing_libva_sys::{VA_INVALID_ID, VA_SLICE_DATA_FLAG_ALL};
use std::sync::LazyLock;

pub(super) fn picture(
    first: &Slice,
    slices: &[(Slice, &[u8])],
) -> Result<VAPictureParameterBufferHEVC, DecodeError> {
    let (s, p) = (&first.sps, &first.pps);
    let kind = NalKind::new(first.nal.nal_unit_type);
    let layer = &s.sub_layer_ordering_info[usize::from(s.max_sub_layers_minus1)];
    let mut picture = VAPictureParameterBufferHEVC {
        ReferenceFrames: [VAPictureHEVC {
            picture_id: VA_INVALID_ID,
            flags: VA_PICTURE_HEVC_INVALID,
            ..Default::default()
        }; 15],
        pic_width_in_luma_samples: s.pic_width_in_luma_samples as u16,
        pic_height_in_luma_samples: s.pic_height_in_luma_samples as u16,
        sps_max_dec_pic_buffering_minus1: layer.max_dec_pic_buffering_minus1 as u8,
        log2_min_luma_coding_block_size_minus3: s.log2_min_luma_coding_block_size_minus3,
        log2_diff_max_min_luma_coding_block_size: s.log2_diff_max_min_luma_coding_block_size,
        log2_min_transform_block_size_minus2: s.log2_min_luma_transform_block_size_minus2,
        log2_diff_max_min_transform_block_size: s.log2_diff_max_min_luma_transform_block_size,
        max_transform_hierarchy_depth_intra: s.max_transform_hierarchy_depth_intra,
        max_transform_hierarchy_depth_inter: s.max_transform_hierarchy_depth_inter,
        init_qp_minus26: p.init_qp_minus26 as i8,
        diff_cu_qp_delta_depth: p.diff_cu_qp_delta_depth as u8,
        pps_cb_qp_offset: p.pps_cb_qp_offset,
        pps_cr_qp_offset: p.pps_cr_qp_offset,
        log2_parallel_merge_level_minus2: p.log2_parallel_merge_level_minus2 as u8,
        log2_max_pic_order_cnt_lsb_minus4: s.log2_max_pic_order_cnt_lsb_minus4,
        num_short_term_ref_pic_sets: s.num_short_term_ref_pic_sets as u8,
        num_long_term_ref_pic_sps: s.num_long_term_ref_pics_sps as u8,
        num_ref_idx_l0_default_active_minus1: p.num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1: p.num_ref_idx_l1_default_active_minus1,
        pps_beta_offset_div2: p.deblocking.beta_offset_div2,
        pps_tc_offset_div2: p.deblocking.tc_offset_div2,
        num_extra_slice_header_bits: p.num_extra_slice_header_bits,
        st_rps_bits: first.header.inline_rps_bits as u32,
        ..Default::default()
    };
    // SAFETY: these libva unions are initialized to zero; the bitfield views
    // cover the same integer storage as their corresponding value fields.
    let flags = unsafe { &mut picture.pic_fields.bits };
    flags.set_chroma_format_idc(s.chroma_format_idc.into());
    flags.set_pcm_enabled_flag(s.pcm_enabled_flag.into());
    flags.set_scaling_list_enabled_flag(s.scaling_list_enabled_flag.into());
    flags.set_transform_skip_enabled_flag(p.transform_skip_enabled_flag.into());
    flags.set_amp_enabled_flag(s.amp_enabled_flag.into());
    flags.set_strong_intra_smoothing_enabled_flag(s.strong_intra_smoothing_enabled_flag.into());
    flags.set_sign_data_hiding_enabled_flag(p.sign_data_hiding_enabled_flag.into());
    flags.set_constrained_intra_pred_flag(p.constrained_intra_pred_flag.into());
    flags.set_cu_qp_delta_enabled_flag(p.cu_qp_delta_enabled_flag.into());
    flags.set_weighted_pred_flag(p.weighted_pred_flag.into());
    flags.set_weighted_bipred_flag(p.weighted_bipred_flag.into());
    flags.set_transquant_bypass_enabled_flag(p.transquant_bypass_enabled_flag.into());
    flags.set_tiles_enabled_flag(p.tiles_enabled_flag.into());
    flags.set_entropy_coding_sync_enabled_flag(p.entropy_coding_sync_enabled_flag.into());
    flags.set_pps_loop_filter_across_slices_enabled_flag(
        p.pps_loop_filter_across_slices_enabled_flag.into(),
    );
    flags.set_loop_filter_across_tiles_enabled_flag(p.loop_filter_across_tiles_enabled_flag.into());
    flags.set_NoPicReorderingFlag((layer.max_num_reorder_pics == 0).into());
    flags.set_NoBiPredFlag(
        slices
            .iter()
            .all(|(s, _)| s.header.slice_type != Some(SliceType::B))
            .into(),
    );
    if let Some(pcm) = s.pcm {
        flags.set_pcm_loop_filter_disabled_flag(pcm.loop_filter_disabled_flag.into());
        picture.pcm_sample_bit_depth_luma_minus1 = pcm.bit_depth_luma_minus1;
        picture.pcm_sample_bit_depth_chroma_minus1 = pcm.bit_depth_chroma_minus1;
        picture.log2_min_pcm_luma_coding_block_size_minus3 =
            pcm.log2_min_pcm_luma_coding_block_size_minus3;
        picture.log2_diff_max_min_pcm_luma_coding_block_size =
            pcm.log2_diff_max_min_pcm_luma_coding_block_size;
    }
    let parse = unsafe { &mut picture.slice_parsing_fields.bits };
    parse.set_lists_modification_present_flag(p.lists_modification_present_flag.into());
    parse.set_long_term_ref_pics_present_flag(s.long_term_ref_pics_present_flag.into());
    parse.set_sps_temporal_mvp_enabled_flag(s.sps_temporal_mvp_enabled_flag.into());
    parse.set_cabac_init_present_flag(p.cabac_init_present_flag.into());
    parse.set_output_flag_present_flag(p.output_flag_present_flag.into());
    parse.set_dependent_slice_segments_enabled_flag(p.dependent_slice_segments_enabled_flag.into());
    parse.set_pps_slice_chroma_qp_offsets_present_flag(
        p.pps_slice_chroma_qp_offsets_present_flag.into(),
    );
    parse.set_sample_adaptive_offset_enabled_flag(s.sample_adaptive_offset_enabled_flag.into());
    parse.set_deblocking_filter_override_enabled_flag(p.deblocking.override_enabled_flag.into());
    parse.set_pps_disable_deblocking_filter_flag(p.deblocking.disabled_flag.into());
    parse.set_slice_segment_header_extension_present_flag(
        p.slice_segment_header_extension_present_flag.into(),
    );
    parse.set_RapPicFlag(kind.is_irap().into());
    parse.set_IdrPicFlag(kind.is_idr().into());
    parse.set_IntraPicFlag(
        slices
            .iter()
            .all(|(s, _)| s.header.slice_type.is_none_or(|t| t == SliceType::I))
            .into(),
    );
    if p.tiles_enabled_flag {
        let t = &p.tiles;
        let ctb = 1 << s.log2_ctb_size();
        for (total, last, signalled, target) in [
            (
                s.pic_width_in_luma_samples.div_ceil(ctb),
                t.num_tile_columns_minus1,
                &t.column_width_minus1,
                &mut picture.column_width_minus1[..],
            ),
            (
                s.pic_height_in_luma_samples.div_ceil(ctb),
                t.num_tile_rows_minus1,
                &t.row_height_minus1,
                &mut picture.row_height_minus1[..],
            ),
        ] {
            if last as usize > target.len() || last >= total {
                return Err(DecodeError::InvalidInput);
            }
            let count = last + 1;
            let mut remaining = total;
            for (i, cell) in target.iter_mut().take(last as usize).enumerate() {
                let size = if t.uniform_spacing_flag {
                    (i as u32 + 1) * total / count - i as u32 * total / count
                } else {
                    signalled[i]
                        .checked_add(1)
                        .ok_or(DecodeError::InvalidInput)?
                };
                if size >= remaining {
                    return Err(DecodeError::InvalidInput);
                }
                *cell = (size - 1) as u16;
                remaining -= size;
            }
        }
        picture.num_tile_columns_minus1 = t.num_tile_columns_minus1 as u8;
        picture.num_tile_rows_minus1 = t.num_tile_rows_minus1 as u8;
    }
    Ok(picture)
}

pub(super) fn matrix(first: &Slice) -> Option<VAIQMatrixBufferHEVC> {
    let (s, p) = (&first.sps, &first.pps);
    if !s.scaling_list_enabled_flag {
        return None;
    }
    static DEFAULT: LazyLock<ScalingListData> = LazyLock::new(ScalingListData::all_default);
    let m = p
        .scaling_list_data
        .as_ref()
        .or(s.scaling_list_data.as_ref())
        .unwrap_or(&DEFAULT);
    let mut out = VAIQMatrixBufferHEVC::default();
    // The bitstream visits each scaling list diagonally. VA expects raster order.
    let scan4 = up_right_diagonal(4);
    let scan8 = up_right_diagonal(8);
    for i in 0..6 {
        for (j, pos) in scan4.iter().enumerate() {
            out.ScalingList4x4[i][usize::from(pos.y * 4 + pos.x)] = m.lists[0][i].coef[j] as u8;
        }
        for (j, pos) in scan8.iter().enumerate() {
            let at = usize::from(pos.y * 8 + pos.x);
            out.ScalingList8x8[i][at] = m.lists[1][i].coef[j] as u8;
            out.ScalingList16x16[i][at] = m.lists[2][i].coef[j] as u8;
            if i < 2 {
                out.ScalingList32x32[i][at] = m.lists[3][i * 3].coef[j] as u8;
            }
        }
        out.ScalingListDC16x16[i] = m.lists[2][i].dc_coef as u8;
    }
    out.ScalingListDC32x32 = [0, 3].map(|i| m.lists[3][i].dc_coef as u8);
    Some(out)
}

pub(super) fn slice(
    segment: &SliceSegmentHeader,
    sh: &SliceSegmentHeader,
    nal: &[u8],
    last: bool,
    lists: &RpsPocLists,
    picture: &VAPictureParameterBufferHEVC,
) -> Result<VASliceParameterBufferHEVC, DecodeError> {
    let kind = sh.slice_type.ok_or(DecodeError::InvalidInput)?;
    let deblock = sh.deblocking.ok_or(DecodeError::InvalidInput)?;
    // Slice offsets include the NAL header, but count emulation prevention bytes separately.
    let offset = segment
        .byte_offset_to_slice_data
        .ok_or(DecodeError::InvalidInput)?
        + 2;
    let mut escapes = 0;
    let mut i = 2;
    while i < offset + escapes {
        if nal.get(i..i + 3) == Some(&[0, 0, 3]) {
            escapes += 1;
            i += 3;
        } else {
            i += 1;
        }
    }
    if offset + escapes >= nal.len() {
        return Err(DecodeError::InvalidInput);
    }
    let mut v = VASliceParameterBufferHEVC {
        slice_data_size: nal
            .len()
            .try_into()
            .map_err(|_| DecodeError::InvalidInput)?,
        slice_data_flag: VA_SLICE_DATA_FLAG_ALL,
        slice_data_byte_offset: offset as u32,
        slice_data_num_emu_prevn_bytes: escapes
            .try_into()
            .map_err(|_| DecodeError::InvalidInput)?,
        slice_segment_address: segment.slice_segment_address,
        RefPicList: [[0xff; 15]; 2],
        collocated_ref_idx: if sh.slice_temporal_mvp_enabled_flag {
            sh.collocated_ref_idx.unwrap_or(0) as u8
        } else {
            0xff
        },
        num_ref_idx_l0_active_minus1: sh.num_ref_idx_l0_active_minus1.unwrap_or(0),
        num_ref_idx_l1_active_minus1: sh.num_ref_idx_l1_active_minus1.unwrap_or(0),
        slice_qp_delta: sh
            .slice_qp_delta
            .ok_or(DecodeError::InvalidInput)?
            .try_into()
            .map_err(|_| DecodeError::InvalidInput)?,
        slice_cb_qp_offset: sh.slice_cb_qp_offset,
        slice_cr_qp_offset: sh.slice_cr_qp_offset,
        slice_beta_offset_div2: deblock.beta_offset_div2,
        slice_tc_offset_div2: deblock.tc_offset_div2,
        five_minus_max_num_merge_cand: sh.five_minus_max_num_merge_cand.unwrap_or(0) as u8,
        ..Default::default()
    };
    // SAFETY: LongSliceFlags is a zero-initialized integer/bitfield union.
    let flags = unsafe { &mut v.LongSliceFlags.fields };
    flags.set_LastSliceOfPic(last.into());
    flags.set_dependent_slice_segment_flag(segment.dependent_slice_segment_flag.into());
    flags.set_slice_type(kind as u32);
    flags.set_slice_sao_luma_flag(sh.slice_sao_luma_flag.into());
    flags.set_slice_sao_chroma_flag(sh.slice_sao_chroma_flag.into());
    flags.set_mvd_l1_zero_flag(sh.mvd_l1_zero_flag.unwrap_or(false).into());
    flags.set_cabac_init_flag(sh.cabac_init_flag.unwrap_or(false).into());
    flags.set_slice_temporal_mvp_enabled_flag(sh.slice_temporal_mvp_enabled_flag.into());
    flags.set_slice_deblocking_filter_disabled_flag(deblock.disabled_flag.into());
    flags.set_collocated_from_l0_flag(sh.collocated_from_l0_flag.unwrap_or(true).into());
    flags.set_slice_loop_filter_across_slices_enabled_flag(
        sh.slice_loop_filter_across_slices_enabled_flag
            .unwrap_or(false)
            .into(),
    );
    if kind == SliceType::I {
        return Ok(v);
    }
    let (before, after) = (lists.st_curr_before.len(), lists.st_curr_after.len());
    let active = before + after + lists.lt_curr.len();
    if active == 0 {
        return Err(DecodeError::NeedKeyframe);
    }
    for list in 0..=usize::from(kind == SliceType::B) {
        let count = if list == 0 {
            v.num_ref_idx_l0_active_minus1
        } else {
            v.num_ref_idx_l1_active_minus1
        };
        let modified = sh.ref_pic_lists_modification.as_ref().and_then(|m| {
            if list == 0 {
                m.ref_pic_list_modification_flag_l0
                    .then_some(&m.list_entry_l0)
            } else {
                m.ref_pic_list_modification_flag_l1
                    .unwrap_or(false)
                    .then_some(&m.list_entry_l1)
            }
        });
        for i in 0..=usize::from(count) {
            let index = modified.map_or(i % active, |order| order[i] as usize);
            // L1 starts with the positive short-term POCs, followed by the negative ones.
            let index = if list == 0 || index >= before + after {
                index
            } else if index < after {
                index + before
            } else {
                index - after
            };
            if index >= active || picture.ReferenceFrames[index].picture_id == VA_INVALID_ID {
                return Err(DecodeError::NeedKeyframe);
            }
            v.RefPicList[list][i] = index as u8;
        }
    }
    if let Some(table) = &sh.pred_weight_table {
        v.luma_log2_weight_denom = table.luma_log2_weight_denom;
        v.delta_chroma_log2_weight_denom = table.delta_chroma_log2_weight_denom as i8;
        for (i, e) in table.entries_l0.iter().enumerate() {
            v.delta_luma_weight_l0[i] = e.delta_luma_weight as i8;
            v.luma_offset_l0[i] = e.luma_offset as i8;
            v.delta_chroma_weight_l0[i] = e.delta_chroma_weight.map(|x| x as i8);
            v.ChromaOffsetL0[i] = [0, 1].map(|j| table.chroma_offset_l0(i, j, 128).unwrap() as i8);
        }
        for (i, e) in table.entries_l1.iter().enumerate() {
            v.delta_luma_weight_l1[i] = e.delta_luma_weight as i8;
            v.luma_offset_l1[i] = e.luma_offset as i8;
            v.delta_chroma_weight_l1[i] = e.delta_chroma_weight.map(|x| x as i8);
            v.ChromaOffsetL1[i] = [0, 1].map(|j| table.chroma_offset_l1(i, j, 128).unwrap() as i8);
        }
    }
    Ok(v)
}
