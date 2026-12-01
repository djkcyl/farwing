//! Stateless VA-API picture and slice parameters, adapted from linux-port
//! 32b412c8dd90e4b47a7286cad8c4438431ad6753, src/platform/linux/decoder/vaapi/avc.rs.
use farwing_codec::syntax::h264::{
    poc::PocResult,
    pps::Pps,
    ref_list::{DpbEntry, MmcoOp, RefMarking},
    slice_header::{MmcoOp as ParsedMmcoOp, SliceHeader, SliceType},
    sps::Sps,
    transform::{select_scaling_list_4x4, select_scaling_list_8x8},
};
use farwing_libva_sys::*;

use super::{DecodeError, PictureSlice, Pool, ref_list};

pub(super) fn mmco(op: &ParsedMmcoOp) -> MmcoOp {
    match *op {
        ParsedMmcoOp::MarkShortTermUnused(value) => MmcoOp::MarkShortTermUnused(value),
        ParsedMmcoOp::MarkLongTermUnused(value) => MmcoOp::MarkLongTermUnused(value),
        ParsedMmcoOp::AssignLongTerm(a, b) => MmcoOp::AssignLongTerm(a, b),
        ParsedMmcoOp::SetMaxLongTermIdx(value) => MmcoOp::SetMaxLongTermIdx(value),
        ParsedMmcoOp::MarkAllUnused => MmcoOp::MarkAllUnused,
        ParsedMmcoOp::AssignCurrentLongTerm(value) => MmcoOp::AssignCurrentLongTerm(value),
    }
}

fn invalid_picture() -> VAPictureH264 {
    VAPictureH264 {
        picture_id: VA_INVALID_ID,
        flags: VA_PICTURE_H264_INVALID,
        ..VAPictureH264::default()
    }
}

fn reference_picture(entry: &DpbEntry, pool: &Pool) -> VAPictureH264 {
    let (frame_idx, flags) = if entry.marking == RefMarking::LongTerm {
        (
            entry.long_term_frame_idx,
            VA_PICTURE_H264_LONG_TERM_REFERENCE,
        )
    } else {
        (entry.frame_num, VA_PICTURE_H264_SHORT_TERM_REFERENCE)
    };
    VAPictureH264 {
        picture_id: pool.surfaces[entry.dpb_key as usize],
        frame_idx,
        flags,
        TopFieldOrderCnt: entry.top_field_order_cnt,
        BottomFieldOrderCnt: entry.bottom_field_order_cnt,
        ..VAPictureH264::default()
    }
}

#[allow(clippy::too_many_arguments, reason = "One VA picture parameter buffer")]
pub(super) fn picture(
    sps: &Sps,
    pps: &Pps,
    head: &SliceHeader,
    is_reference: bool,
    poc: &PocResult,
    surface: VASurfaceID,
    refs: &[DpbEntry],
    pool: &Pool,
) -> VAPictureParameterBufferH264 {
    let extension = pps.extension.as_ref();
    let current = VAPictureH264 {
        picture_id: surface,
        frame_idx: head.frame_num,
        flags: if is_reference {
            VA_PICTURE_H264_SHORT_TERM_REFERENCE
        } else {
            0
        },
        TopFieldOrderCnt: poc.top_field_order_cnt,
        BottomFieldOrderCnt: poc.bottom_field_order_cnt,
        ..VAPictureH264::default()
    };
    let mut reference_frames = [invalid_picture(); 16];
    for (slot, entry) in reference_frames.iter_mut().zip(refs) {
        *slot = reference_picture(entry, pool);
    }
    let sequence = _VAPictureParameterBufferH264__bindgen_ty_1__bindgen_ty_1 {
        _bitfield_1: _VAPictureParameterBufferH264__bindgen_ty_1__bindgen_ty_1::new_bitfield_1(
            sps.chroma_format_idc,
            0,
            u32::from(sps.gaps_in_frame_num_value_allowed_flag),
            1,
            0,
            u32::from(sps.direct_8x8_inference_flag),
            u32::from(sps.level_idc >= 31), // MinLumaBiPredSize8x8
            sps.log2_max_frame_num_minus4,
            sps.pic_order_cnt_type,
            sps.log2_max_pic_order_cnt_lsb_minus4,
            u32::from(sps.delta_pic_order_always_zero_flag),
        ),
        ..Default::default()
    };
    let picture = _VAPictureParameterBufferH264__bindgen_ty_2__bindgen_ty_1 {
        _bitfield_1: _VAPictureParameterBufferH264__bindgen_ty_2__bindgen_ty_1::new_bitfield_1(
            u32::from(pps.entropy_coding_mode_flag),
            u32::from(pps.weighted_pred_flag),
            pps.weighted_bipred_idc,
            u32::from(extension.is_some_and(|extension| extension.transform_8x8_mode_flag)),
            0,
            u32::from(pps.constrained_intra_pred_flag),
            u32::from(pps.bottom_field_pic_order_in_frame_present_flag),
            u32::from(pps.deblocking_filter_control_present_flag),
            u32::from(pps.redundant_pic_cnt_present_flag),
            u32::from(is_reference),
        ),
        ..Default::default()
    };
    VAPictureParameterBufferH264 {
        CurrPic: current,
        ReferenceFrames: reference_frames,
        picture_width_in_mbs_minus1: sps.pic_width_in_mbs_minus1 as u16,
        picture_height_in_mbs_minus1: sps.pic_height_in_map_units_minus1 as u16,
        num_ref_frames: sps.max_num_ref_frames as u8,
        seq_fields: _VAPictureParameterBufferH264__bindgen_ty_1 { bits: sequence },
        pic_init_qp_minus26: pps.pic_init_qp_minus26 as i8,
        pic_init_qs_minus26: pps.pic_init_qs_minus26 as i8,
        chroma_qp_index_offset: pps.chroma_qp_index_offset as i8,
        second_chroma_qp_index_offset: extension.map_or(pps.chroma_qp_index_offset, |ext| {
            ext.second_chroma_qp_index_offset
        }) as i8,
        pic_fields: _VAPictureParameterBufferH264__bindgen_ty_2 { bits: picture },
        frame_num: head.frame_num as u16,
        ..VAPictureParameterBufferH264::default()
    }
}

pub(super) fn iq_matrix(sps: &Sps, pps: &Pps) -> VAIQMatrixBufferH264 {
    // Unlike DXVA, libva requires the syntax module's native raster order.
    VAIQMatrixBufferH264 {
        ScalingList4x4: std::array::from_fn(|index| {
            select_scaling_list_4x4(index, sps, pps).map(|x| x as u8)
        }),
        ScalingList8x8: std::array::from_fn(|index| {
            select_scaling_list_8x8(index, sps, pps).map(|x| x as u8)
        }),
        va_reserved: Default::default(),
    }
}

pub(super) fn slice(
    slice: &PictureSlice<'_>,
    offset: u32,
    refs: &[DpbEntry],
    pool: &Pool,
    poc: i32,
    max_frame_num: u32,
) -> Result<VASliceParameterBufferH264, DecodeError> {
    let head = &slice.header;
    let active = |minus1: u32| {
        if minus1 >= 32 {
            Err(DecodeError::InvalidInput)
        } else {
            Ok(minus1 as usize + 1)
        }
    };
    let (mut list0, mut list1) = match head.slice_type {
        SliceType::P => (
            ref_list::init_p(refs, head.frame_num, max_frame_num),
            Vec::new(),
        ),
        SliceType::B => ref_list::init_b(refs, poc),
        _ => (Vec::new(), Vec::new()),
    };
    if matches!(head.slice_type, SliceType::P | SliceType::B) {
        ref_list::modify(
            &mut list0,
            &head.ref_pic_list_modification.modifications_l0,
            refs,
            active(head.num_ref_idx_l0_active_minus1)?,
            head.frame_num,
            max_frame_num,
        )?;
    }
    if head.slice_type == SliceType::B {
        ref_list::modify(
            &mut list1,
            &head.ref_pic_list_modification.modifications_l1,
            refs,
            active(head.num_ref_idx_l1_active_minus1)?,
            head.frame_num,
            max_frame_num,
        )?;
    }
    let entries = |list: &[&DpbEntry]| {
        std::array::from_fn(|i| {
            list.get(i)
                .map_or_else(invalid_picture, |e| reference_picture(e, pool))
        })
    };
    let (byte, bit) = slice.data_cursor;
    // Include the NAL header byte. The VA cursor counts RBSP bits, while the
    // actual slice buffer retains the original emulation-prevention bytes.
    let bit_offset =
        u16::try_from((byte + 1) * 8 + usize::from(bit)).map_err(|_| DecodeError::InvalidInput)?;
    let mut buffer = VASliceParameterBufferH264 {
        slice_data_size: u32::try_from(slice.nal.len()).map_err(|_| DecodeError::InvalidInput)?,
        slice_data_offset: offset,
        slice_data_flag: VA_SLICE_DATA_FLAG_ALL,
        slice_data_bit_offset: bit_offset,
        first_mb_in_slice: u16::try_from(head.first_mb_in_slice)
            .map_err(|_| DecodeError::InvalidInput)?,
        slice_type: (head.slice_type_raw % 5) as u8,
        direct_spatial_mv_pred_flag: u8::from(head.direct_spatial_mv_pred_flag),
        num_ref_idx_l0_active_minus1: list0.len().saturating_sub(1) as u8,
        num_ref_idx_l1_active_minus1: list1.len().saturating_sub(1) as u8,
        cabac_init_idc: head.cabac_init_idc as u8,
        slice_qp_delta: i8::try_from(head.slice_qp_delta).map_err(|_| DecodeError::InvalidInput)?,
        disable_deblocking_filter_idc: head.disable_deblocking_filter_idc as u8,
        slice_alpha_c0_offset_div2: head.slice_alpha_c0_offset_div2 as i8,
        slice_beta_offset_div2: head.slice_beta_offset_div2 as i8,
        RefPicList0: entries(&list0),
        RefPicList1: entries(&list1),
        ..VASliceParameterBufferH264::default()
    };
    fill_weights(&mut buffer, head)?;
    Ok(buffer)
}

fn fill_weights(
    buffer: &mut VASliceParameterBufferH264,
    head: &SliceHeader,
) -> Result<(), DecodeError> {
    let Some(table) = &head.pred_weight_table else {
        return Ok(());
    };
    buffer.luma_log2_weight_denom = table.luma_log2_weight_denom as u8;
    buffer.chroma_log2_weight_denom = table.chroma_log2_weight_denom as u8;
    let luma_default = 1i16 << table.luma_log2_weight_denom;
    let chroma_default = 1i16 << table.chroma_log2_weight_denom;
    let value = |v| {
        i8::try_from(v)
            .map(i16::from)
            .map_err(|_| DecodeError::InvalidInput)
    };
    for (source, flag, weights, offsets) in [
        (
            &table.luma_weights_l0,
            &mut buffer.luma_weight_l0_flag,
            &mut buffer.luma_weight_l0,
            &mut buffer.luma_offset_l0,
        ),
        (
            &table.luma_weights_l1,
            &mut buffer.luma_weight_l1_flag,
            &mut buffer.luma_weight_l1,
            &mut buffer.luma_offset_l1,
        ),
    ] {
        weights.fill(luma_default);
        for (i, entry) in source.iter().enumerate() {
            if let Some((weight, offset)) = *entry {
                *flag = 1;
                weights[i] = value(weight)?;
                offsets[i] = value(offset)?;
            }
        }
    }
    for (source, flag, weights, offsets) in [
        (
            &table.chroma_weights_l0,
            &mut buffer.chroma_weight_l0_flag,
            &mut buffer.chroma_weight_l0,
            &mut buffer.chroma_offset_l0,
        ),
        (
            &table.chroma_weights_l1,
            &mut buffer.chroma_weight_l1_flag,
            &mut buffer.chroma_weight_l1,
            &mut buffer.chroma_offset_l1,
        ),
    ] {
        weights.fill([chroma_default; 2]);
        for (i, entry) in source.iter().enumerate() {
            if let Some(pair) = *entry {
                *flag = 1;
                for (j, (weight, offset)) in pair.into_iter().enumerate() {
                    weights[i][j] = value(weight)?;
                    offsets[i][j] = value(offset)?;
                }
            }
        }
    }
    Ok(())
}
