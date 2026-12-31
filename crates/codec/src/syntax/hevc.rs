// SPDX-License-Identifier: LGPL-2.1-or-later
//! HEVC parameter sets and reference metadata shared by DXVA and VA-API.
pub use farwing_h265_syntax::*;

use anyhow::{Context, Result, ensure};
use bitreader::BitReader;
use dpb::{LongTermEntry, RpsPocLists, build_rps_poc_lists};
use nal::{NalHeader, strip_emulation_prevention};
use poc::NalKind;
use pps::PicParameterSet;
use slice::{SliceLongTermRefPicSource, SliceSegmentHeader};
use sps::{MaterializedShortTermRefPicSet, SeqParameterSet};
use std::sync::Arc;

#[derive(Clone)]
pub struct Headers {
    sps: [Option<Arc<SeqParameterSet>>; 16],
    pps: [Option<Arc<PicParameterSet>>; 64],
}

impl Default for Headers {
    fn default() -> Self {
        Self {
            sps: Default::default(),
            pps: std::array::from_fn(|_| None),
        }
    }
}

pub struct Slice {
    pub nal: NalHeader,
    pub header: SliceSegmentHeader,
    pub sps: Arc<SeqParameterSet>,
    pub pps: Arc<PicParameterSet>,
}

impl Headers {
    /// Feed a NAL without its Annex B start code. All slices in an access unit
    /// must agree with the first slice, even if parameter sets change in-band.
    pub fn process(&mut self, bytes: &[u8], first: Option<&Slice>) -> Result<Option<Slice>> {
        let nal = NalHeader::parse(bytes)?;
        ensure!(nal.nuh_layer_id == 0, "layered HEVC unsupported");
        let payload = &bytes[2..];
        match nal.nal_unit_type {
            33 => {
                let s = SeqParameterSet::parse(&strip_emulation_prevention(payload))?;
                let id = usize::from(s.sps_id);
                self.sps[id] = Some(Arc::new(s));
            }
            34 => {
                let p = PicParameterSet::parse(&strip_emulation_prevention(payload))?;
                let id = usize::from(p.pps_id);
                self.pps[id] = Some(Arc::new(p));
            }
            0..=31 => {
                let slice = parse_slice_header(payload, |rbsp| {
                    let mut bits = BitReader::new(rbsp);
                    bits.u1()?;
                    if NalKind::new(nal.nal_unit_type).is_irap() {
                        bits.u1()?;
                    }
                    let id = bits.ue()? as usize;
                    let pps = self
                        .pps
                        .get(id)
                        .context("invalid HEVC PPS id")?
                        .as_ref()
                        .context("missing HEVC PPS")?;
                    let sps = self.sps[usize::from(pps.sps_id)]
                        .as_ref()
                        .context("missing HEVC SPS")?;
                    let header = SliceSegmentHeader::parse(rbsp, nal.nal_unit_type, sps, pps)?;
                    Ok(Slice {
                        nal,
                        header,
                        sps: Arc::clone(sps),
                        pps: Arc::clone(pps),
                    })
                })?;
                if let Some(old) = first {
                    ensure!(
                        !slice.header.first_slice_segment_in_pic_flag
                            && old.sps == slice.sps
                            && old.pps == slice.pps
                            && old.nal.nal_unit_type == nal.nal_unit_type
                            && old.nal.temporal_id == nal.temporal_id
                            && (slice.header.dependent_slice_segment_flag
                                || old.header.slice_pic_order_cnt_lsb
                                    == slice.header.slice_pic_order_cnt_lsb),
                        "AU contains different HEVC pictures or parameter sets"
                    );
                } else {
                    ensure!(
                        slice.header.first_slice_segment_in_pic_flag,
                        "missing first HEVC slice"
                    );
                }
                return Ok(Some(slice));
            }
            _ => {}
        }
        Ok(None)
    }
}

impl Slice {
    /// Return the reference picture sets and the number of delta POCs in the
    /// predictor of an inline set. The device backend owns the actual surfaces.
    pub fn references(&self, poc: i32) -> Result<(RpsPocLists, u8)> {
        let s = &self.sps;
        let sh = &self.header;
        let kind = NalKind::new(self.nal.nal_unit_type);
        let sets = s.materialize_short_term_ref_pic_sets()?;
        let mut delta_count = 0;
        let rps = if kind.is_idr() {
            MaterializedShortTermRefPicSet::default()
        } else if let Some(inline) = &sh.inline_short_term_ref_pic_set {
            let source = if inline.inter_ref_pic_set_prediction_flag {
                let index = sets
                    .len()
                    .checked_sub(inline.delta_idx_minus1 as usize + 1)
                    .context("invalid predicted RPS index")?;
                delta_count = sets[index].num_delta_pocs().try_into()?;
                Some(&sets[index])
            } else {
                None
            };
            inline.materialize(source)?
        } else {
            sets.get(sh.short_term_ref_pic_set_idx.unwrap_or(0) as usize)
                .context("invalid SPS RPS index")?
                .clone()
        };
        let mut cycle = 0u32;
        let mut long = Vec::with_capacity(sh.long_term_ref_pics.len());
        for (i, entry) in sh.long_term_ref_pics.iter().enumerate() {
            cycle = if i == 0 || i == sh.num_long_term_sps.unwrap_or(0) as usize {
                entry.delta_poc_msb_cycle_lt
            } else {
                cycle
                    .checked_add(entry.delta_poc_msb_cycle_lt)
                    .context("HEVC long-term MSB cycle overflow")?
            };
            let (lsb, used) = match entry.source {
                SliceLongTermRefPicSource::Sps { lt_idx_sps } => {
                    let e = s
                        .long_term_ref_pics
                        .get(lt_idx_sps as usize)
                        .context("invalid SPS long term index")?;
                    (e.poc_lsb, e.used_by_curr_pic)
                }
                SliceLongTermRefPicSource::InSlice {
                    poc_lsb_lt,
                    used_by_curr_pic_lt_flag,
                } => (poc_lsb_lt, used_by_curr_pic_lt_flag),
            };
            long.push(LongTermEntry {
                poc_lsb_lt: lsb,
                used_by_curr_pic_lt: used,
                delta_poc_msb_present: entry.delta_poc_msb_present_flag,
                delta_poc_msb_cycle_lt: cycle,
            });
        }
        Ok((
            build_rps_poc_lists(kind.is_idr(), poc, s.max_pic_order_cnt_lsb(), &rps, &long),
            delta_count,
        ))
    }
}

// Both accelerators consume the original NAL. Unescape just a prefix unless
// a long extension or reference list actually needs more input.
fn parse_slice_header<T>(payload: &[u8], parse: impl Fn(&[u8]) -> Result<T>) -> Result<T> {
    const PREFIX: usize = 1024;
    if payload.len() > PREFIX
        && let Ok(header) = parse(&strip_emulation_prevention(&payload[..PREFIX]))
    {
        return Ok(header);
    }
    parse(&strip_emulation_prevention(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_prefix_matches_full_slice_headers() -> Result<()> {
        let samples: [&[u8]; 2] = [
            include_bytes!("../../../../src/media/decoder/fixtures/matrix/hevc_3840x2160.annexb"),
            include_bytes!(
                "../../../../src/media/decoder/fixtures/matrix/hevc_444_10_3840x2160.annexb"
            ),
        ];
        for sample in samples {
            let mut headers = Headers::default();
            let mut first = None;
            for nal in crate::syntax::h264::nal::AnnexBSplitter::new(sample) {
                if let Some(slice) = headers.process(nal, first.as_ref())? {
                    let rbsp = strip_emulation_prevention(&nal[2..]);
                    let expected = SliceSegmentHeader::parse(
                        &rbsp,
                        slice.nal.nal_unit_type,
                        &slice.sps,
                        &slice.pps,
                    )?;
                    let actual = parse_slice_header(&nal[2..], |prefix| {
                        assert!(prefix.len() < rbsp.len());
                        Ok(SliceSegmentHeader::parse(
                            prefix,
                            slice.nal.nal_unit_type,
                            &slice.sps,
                            &slice.pps,
                        )?)
                    })?;
                    assert_eq!(actual, expected);
                    assert_eq!(slice.header, expected);
                    first.get_or_insert(slice);
                }
            }
            assert!(first.is_some());
        }
        Ok(())
    }

    #[test]
    fn hevc_long_header_retries_across_an_escape_sequence() -> Result<()> {
        let mut payload = vec![0x55; 1022];
        payload.extend_from_slice(&[0, 0, 3, 1, 0xa5]);
        let value = parse_slice_header(&payload, |rbsp| {
            let mut reader = BitReader::new(rbsp);
            reader.skip(1024 * 8)?;
            Ok(reader.u(16)?)
        })?;
        assert_eq!(value, 0x01a5);
        Ok(())
    }
}
