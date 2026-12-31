// SPDX-License-Identifier: LGPL-2.1-or-later
//! VA-API AV1 picture parameters for a validated 8-bit 4:2:0 sequence.
use super::super::abi::*;
use farwing_codec::syntax::av1::syntax::{FrameHeaderObu, SequenceHeaderObu};
use farwing_libva_sys::VA_INVALID_ID;

pub(super) fn picture(
    s: &SequenceHeaderObu,
    h: &FrameHeaderObu,
    surface: VASurfaceID,
    refs: [VASurfaceID; 8],
) -> VADecPictureParameterBufferAV1 {
    let t = &h.tile_info;
    let f = &h.loop_filter_params;
    let q = &h.quantization_params;
    let c = &h.cdef_params;
    let mut p = VADecPictureParameterBufferAV1 {
        profile: s.seq_profile as u8,
        order_hint_bits_minus_1: s.order_hint_bits_minus_1.max(0) as u8,
        bit_depth_idx: s.bit_depth as u8,
        matrix_coefficients: s.color_config.matrix_coefficients as u8,
        current_frame: surface,
        current_display_picture: VA_INVALID_ID,
        frame_width_minus1: (h.upscaled_width - 1) as u16,
        frame_height_minus1: (h.frame_height - 1) as u16,
        ref_frame_map: refs,
        ref_frame_idx: h.ref_frame_idx,
        primary_ref_frame: h.primary_ref_frame as u8,
        order_hint: h.order_hint as u8,
        tile_cols: t.tile_cols as u8,
        tile_rows: t.tile_rows as u8,
        context_update_tile_id: t.context_update_tile_id as u16,
        superres_scale_denominator: h.superres_denom as u8,
        interp_filter: h.interpolation_filter as u8,
        filter_level: [f.loop_filter_level[0], f.loop_filter_level[1]],
        filter_level_u: f.loop_filter_level[2],
        filter_level_v: f.loop_filter_level[3],
        ref_deltas: f.loop_filter_ref_deltas,
        mode_deltas: f.loop_filter_mode_deltas,
        base_qindex: q.base_q_idx as u8,
        y_dc_delta_q: q.delta_q_y_dc as i8,
        u_dc_delta_q: q.delta_q_u_dc as i8,
        u_ac_delta_q: q.delta_q_u_ac as i8,
        v_dc_delta_q: q.delta_q_v_dc as i8,
        v_ac_delta_q: q.delta_q_v_ac as i8,
        cdef_damping_minus_3: (c.cdef_damping - 3) as u8,
        cdef_bits: c.cdef_bits as u8,
        ..Default::default()
    };
    // SAFETY: bindgen zero-initializes these libva unions. Their bitfields and
    // integer views have the same storage, and every bit pattern is valid.
    let seq = unsafe { &mut p.seq_info_fields.fields };
    seq.set_still_picture(s.still_picture.into());
    seq.set_use_128x128_superblock(s.use_128x128_superblock.into());
    seq.set_enable_filter_intra(s.enable_filter_intra.into());
    seq.set_enable_intra_edge_filter(s.enable_intra_edge_filter.into());
    seq.set_enable_interintra_compound(s.enable_interintra_compound.into());
    seq.set_enable_masked_compound(s.enable_masked_compound.into());
    seq.set_enable_dual_filter(s.enable_dual_filter.into());
    seq.set_enable_order_hint(s.enable_order_hint.into());
    seq.set_enable_jnt_comp(s.enable_jnt_comp.into());
    seq.set_enable_cdef(s.enable_cdef.into());
    seq.set_color_range(s.color_config.color_range.into());
    seq.set_subsampling_x(s.color_config.subsampling_x.into());
    seq.set_subsampling_y(s.color_config.subsampling_y.into());
    seq.set_film_grain_params_present(s.film_grain_params_present.into());

    let flags = unsafe { &mut p.pic_info_fields.bits };
    flags.set_frame_type(h.frame_type as u32);
    flags.set_show_frame(h.show_frame.into());
    flags.set_showable_frame(h.showable_frame.into());
    flags.set_error_resilient_mode(h.error_resilient_mode.into());
    flags.set_disable_cdf_update(h.disable_cdf_update.into());
    flags.set_allow_screen_content_tools(h.allow_screen_content_tools);
    flags.set_force_integer_mv(h.force_integer_mv);
    flags.set_allow_intrabc(h.allow_intrabc.into());
    flags.set_use_superres(h.use_superres.into());
    flags.set_allow_high_precision_mv(h.allow_high_precision_mv.into());
    flags.set_is_motion_mode_switchable(h.is_motion_mode_switchable.into());
    flags.set_use_ref_frame_mvs(h.use_ref_frame_mvs.into());
    flags.set_disable_frame_end_update_cdf(h.disable_frame_end_update_cdf.into());
    flags.set_uniform_tile_spacing_flag(t.uniform_tile_spacing_flag.into());
    flags.set_allow_warped_motion(h.allow_warped_motion.into());
    // The driver derives the last column and row from the picture dimensions.
    for i in 0..t.tile_cols as usize - 1 {
        p.width_in_sbs_minus_1[i] = t.width_in_sbs_minus_1[i] as u16;
    }
    for i in 0..t.tile_rows as usize - 1 {
        p.height_in_sbs_minus_1[i] = t.height_in_sbs_minus_1[i] as u16;
    }

    let seg = &h.segmentation_params;
    let fields = unsafe { &mut p.seg_info.segment_info_fields.bits };
    fields.set_enabled(seg.segmentation_enabled.into());
    fields.set_update_map(seg.segmentation_update_map.into());
    fields.set_temporal_update(seg.segmentation_temporal_update.into());
    fields.set_update_data(seg.segmentation_update_data.into());
    p.seg_info.feature_data = seg.feature_data;
    for (mask, features) in p.seg_info.feature_mask.iter_mut().zip(seg.feature_enabled) {
        for (i, enabled) in features.into_iter().enumerate() {
            *mask |= u8::from(enabled) << i;
        }
    }

    let filter = unsafe { &mut p.loop_filter_info_fields.bits };
    filter.set_sharpness_level(f.loop_filter_sharpness);
    filter.set_mode_ref_delta_enabled(f.loop_filter_delta_enabled.into());
    filter.set_mode_ref_delta_update(f.loop_filter_delta_update.into());
    let matrix = unsafe { &mut p.qmatrix_fields.bits };
    matrix.set_using_qmatrix(q.using_qmatrix.into());
    matrix.set_qm_y(q.qm_y as u16);
    matrix.set_qm_u(q.qm_u as u16);
    matrix.set_qm_v(q.qm_v as u16);
    let mode = unsafe { &mut p.mode_control_fields.bits };
    mode.set_delta_q_present_flag(q.delta_q_present.into());
    mode.set_log2_delta_q_res(q.delta_q_res);
    mode.set_delta_lf_present_flag(f.delta_lf_present.into());
    mode.set_log2_delta_lf_res(f.delta_lf_res.into());
    mode.set_delta_lf_multi(f.delta_lf_multi.into());
    mode.set_tx_mode(h.tx_mode as u32);
    mode.set_reference_select(h.reference_select.into());
    mode.set_reduced_tx_set_used(h.reduced_tx_set.into());
    mode.set_skip_mode_present(h.skip_mode_present.into());

    // Syntax expands secondary strength 3 to 4; VA expects the coded two bits.
    let strength = |primary: u32, secondary: u32| ((primary << 2) | secondary.min(3)) as u8;
    for i in 0..8 {
        p.cdef_y_strengths[i] = strength(c.cdef_y_pri_strength[i], c.cdef_y_sec_strength[i]);
        p.cdef_uv_strengths[i] = strength(c.cdef_uv_pri_strength[i], c.cdef_uv_sec_strength[i]);
    }
    let lr = &h.loop_restoration_params;
    let restoration = unsafe { &mut p.loop_restoration_fields.bits };
    restoration.set_yframe_restoration_type(lr.frame_restoration_type[0] as u16);
    restoration.set_cbframe_restoration_type(lr.frame_restoration_type[1] as u16);
    restoration.set_crframe_restoration_type(lr.frame_restoration_type[2] as u16);
    restoration.set_lr_unit_shift(lr.lr_unit_shift.into());
    restoration.set_lr_uv_shift(lr.lr_uv_shift.into());

    let gm = &h.global_motion_params;
    for (i, wm) in p.wm.iter_mut().enumerate() {
        // The syntax table starts at INTRA_FRAME; VA starts at LAST_FRAME.
        wm.wmtype = gm.gm_type[i + 1] as u32;
        wm.wmmat[..6].copy_from_slice(&gm.gm_params[i + 1]);
        wm.invalid = (!gm.warp_valid[i + 1]).into();
    }
    p
}
