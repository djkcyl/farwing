// SPDX-License-Identifier: MIT
// Derived from oxideav-h264 0.1.8, Copyright (c) 2026 Karpelès Lab Inc.
// Adapted from linux-port 32b412c8dd90e4b47a7286cad8c4438431ad6753,
// src/platform/linux/decoder/vaapi/ref_list.rs.
// See crates/codec/kernels/h264/COPYING.OxideAV.
//! §8.2.4.2 / §8.2.4.3 reference picture lists for progressive frames.
use std::cmp::Reverse;

use farwing_codec::syntax::h264::{
    ref_list::{DpbEntry, RefMarking},
    slice_header::RefPicListModificationOp,
};

use super::DecodeError;

pub(super) fn init_p(dpb: &[DpbEntry], frame_num: u32, max_frame_num: u32) -> Vec<&DpbEntry> {
    let mut short: Vec<_> = dpb
        .iter()
        .filter(|e| e.marking == RefMarking::ShortTerm)
        .collect();
    short.sort_by_key(|e| Reverse(e.pic_num(frame_num, max_frame_num, false, false)));
    short.extend(long_term(dpb));
    short
}

pub(super) fn init_b(dpb: &[DpbEntry], poc: i32) -> (Vec<&DpbEntry>, Vec<&DpbEntry>) {
    let mut past = Vec::new();
    let mut future = Vec::new();
    let mut same = Vec::new();
    for reference in dpb.iter().filter(|e| e.marking == RefMarking::ShortTerm) {
        if reference.pic_order_cnt < poc {
            past.push(reference);
        } else if reference.pic_order_cnt == poc {
            same.push(reference);
        } else {
            future.push(reference);
        }
    }
    past.sort_by_key(|e| Reverse(e.pic_order_cnt));
    future.sort_by_key(|e| e.pic_order_cnt);
    let long = long_term(dpb);
    let list0: Vec<_> = past
        .iter()
        .chain(&same)
        .chain(&future)
        .chain(&long)
        .copied()
        .collect();
    let mut list1: Vec<_> = future
        .iter()
        .chain(&same)
        .chain(&past)
        .chain(&long)
        .copied()
        .collect();
    if list1.len() > 1
        && list1
            .iter()
            .map(|e| e.dpb_key)
            .eq(list0.iter().map(|e| e.dpb_key))
    {
        list1.swap(0, 1);
    }
    (list0, list1)
}

fn long_term(dpb: &[DpbEntry]) -> Vec<&DpbEntry> {
    let mut long: Vec<_> = dpb.iter().filter(|e| e.is_long_term()).collect();
    long.sort_by_key(|e| e.long_term_frame_idx);
    long
}

/// Apply the slice's list modifications, rejecting references the DPB lacks.
/// Keep the prefix already selected by previous modifiers; the duplicate
/// removal in §8.2.4.3 applies only to the remaining entries.
pub(super) fn modify<'a>(
    list: &mut Vec<&'a DpbEntry>,
    ops: &[RefPicListModificationOp],
    dpb: &'a [DpbEntry],
    active: usize,
    frame_num: u32,
    max_frame_num: u32,
) -> Result<(), DecodeError> {
    use RefPicListModificationOp::*;
    if ops.len() > active {
        return Err(DecodeError::InvalidInput);
    }
    list.truncate(active);
    let current = frame_num as i32;
    let wrap = max_frame_num as i32;
    let mut predicted = current;
    for (index, op) in ops.iter().enumerate() {
        let target = match *op {
            Subtract(diff) | Add(diff) => {
                if diff >= max_frame_num {
                    return Err(DecodeError::InvalidInput);
                }
                let delta = (diff + 1) as i32;
                predicted = (if matches!(op, Subtract(_)) {
                    predicted - delta
                } else {
                    predicted + delta
                })
                .rem_euclid(wrap);
                let pic_num = if predicted > current {
                    predicted - wrap
                } else {
                    predicted
                };
                dpb.iter().find(|e| {
                    e.marking == RefMarking::ShortTerm
                        && e.pic_num(frame_num, max_frame_num, false, false) == pic_num
                })
            }
            LongTerm(index) => dpb
                .iter()
                .find(|e| e.is_long_term() && e.long_term_frame_idx == index),
        }
        .ok_or(DecodeError::NeedKeyframe)?;
        // Each previous operation added an entry, so index is in bounds.
        let mut remaining = list.split_off(index);
        list.push(target);
        remaining.retain(|e| e.dpb_key != target.dpb_key);
        list.extend(remaining);
        list.truncate(active);
    }
    if list.len() != active {
        return Err(DecodeError::NeedKeyframe);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use farwing_codec::syntax::h264::ref_list::PicStructure;

    use super::*;

    fn reference(key: u32, frame_num: u32, order: i32, marking: RefMarking) -> DpbEntry {
        DpbEntry {
            frame_num,
            top_field_order_cnt: order,
            bottom_field_order_cnt: order,
            pic_order_cnt: order,
            structure: PicStructure::Frame,
            marking,
            long_term_frame_idx: 0,
            dpb_key: key,
            field_markings: [marking; 2],
        }
    }

    #[test]
    fn p_list_wraps_frame_num_and_moves_long_term_reference() {
        use RefMarking::*;
        use RefPicListModificationOp::LongTerm;
        let dpb = [
            reference(4, 15, 0, ShortTerm),
            reference(6, 0, 2, ShortTerm),
            reference(2, 12, -2, RefMarking::LongTerm),
        ];
        let mut list = init_p(&dpb, 1, 16);
        let keys = |list: &[&DpbEntry]| list.iter().map(|e| e.dpb_key).collect::<Vec<_>>();
        assert_eq!(keys(&list), [6, 4, 2]);
        modify(&mut list, &[LongTerm(0)], &dpb, 2, 1, 16).unwrap();
        assert_eq!(keys(&list), [2, 6]);
        assert_eq!(
            modify(&mut list, &[LongTerm(1)], &dpb, 2, 1, 16),
            Err(DecodeError::NeedKeyframe)
        );
    }

    #[test]
    fn b_list_swaps_first_entries_if_initial_lists_are_identical() {
        use RefMarking::ShortTerm;
        let dpb = [reference(4, 1, 2, ShortTerm), reference(6, 2, 4, ShortTerm)];
        let (list0, list1) = init_b(&dpb, 6);
        assert_eq!([list0[0].dpb_key, list0[1].dpb_key], [6, 4]);
        assert_eq!([list1[0].dpb_key, list1[1].dpb_key], [4, 6]);
    }
}
