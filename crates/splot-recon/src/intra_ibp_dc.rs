// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! IBP DC intra prediction modifier.

use crate::error::ovf;
use crate::intra::{IntraDcEdges, IntraRectBlockSize};
use crate::intra_dc_math::{
    IntraLaneSample, block_rows, load_lanes, predict_intra_dc_rect_value_from_sums, store_lanes,
    validate_dc_edge, validate_sample_type,
};
use crate::{BitDepth, PlaneMut, ReconSample, Result};
use fearless_simd::{Bytes, Simd, SimdBase, i16x16, u16x16, u32x8};
use splot_core::simd::SimdBackend;

const IBP_WEIGHT_MAX: u16 = 128;
const IBP_WEIGHT_SHIFT: u8 = 7;

#[rustfmt::skip]
const IBP_INVERSE: [[u16; 16]; 5] = [
    [32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [42, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [51, 38, 26, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [57, 50, 42, 36, 28, 21, 14, 7, 0, 0, 0, 0, 0, 0, 0, 0],
    [60, 56, 52, 49, 45, 41, 38, 34, 30, 26, 22, 19, 15, 11, 7, 4],
];

/// Writes rectangular AV2 §7.13.2.10 DC prediction with the §7.13.2.12 IBP blend into the first `size` samples of `pred` using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_ibp_dc_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    pred: PlaneMut<'_, T>,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    let pred = block_rows(size, pred)?;
    let (left, above) = (edges.left_samples(), edges.above_samples());
    let left_sum = validate_dc_edge(left, size.height(), bit_depth)?;
    let above_sum = validate_dc_edge(above, size.width(), bit_depth)?;
    let dc = predict_intra_dc_rect_value_from_sums::<T>(bit_depth, size, left_sum, above_sum)?;
    let block = IbpDcBlock {
        wide: bit_depth.max_sample() > MAX_NARROW_BLEND_SAMPLE,
        size,
        dc: dc.to_u16(),
    };
    with_lane_rows(backend, (left, above), pred, block).ok_or(ovf("IBP DC prediction output shape"))
}

macro_rules! dispatch_width {
    ($width:expr, $f:ident, $simd:expr, $block:expr, $arg:expr, $out:expr) => {
        match $width {
            4 => $f::<_, _, 4, 1>($simd, $block, $arg, $out),
            8 => $f::<_, _, 8, 1>($simd, $block, $arg, $out),
            16 => $f::<_, _, 16, 1>($simd, $block, $arg, $out),
            32 => $f::<_, _, 32, 2>($simd, $block, $arg, $out),
            _ => $f::<_, _, 64, 4>($simd, $block, $arg, $out),
        }
    };
}

/// Runs `predict` over `edges` and `pred` as `u8` or `u16` lane samples.
#[inline]
fn with_lane_rows<T: ReconSample>(
    backend: SimdBackend,
    (left, above): (Option<&[T]>, Option<&[T]>),
    mut pred: PlaneMut<'_, T>,
    predict: impl LanePredict,
) -> Option<()> {
    if let Some(pred) = pred.reborrow().cast::<u8>() {
        let edges = (left.and_then(T::u8_slice), above.and_then(T::u8_slice));
        return splot_core::with_simd!(backend, simd => predict.run(simd, edges, pred));
    }
    let pred = pred.cast::<u16>()?;
    let edges = (left.and_then(T::u16_slice), above.and_then(T::u16_slice));
    splot_core::with_simd!(backend, simd => predict.run(simd, edges, pred))
}

/// A prediction generic over the SIMD level and the lane sample type.
trait LanePredict: Copy {
    fn run<S: Simd, P: IntraLaneSample>(
        self,
        simd: S,
        edges: IbpDcEdges<'_, P>,
        pred: PlaneMut<'_, P>,
    ) -> Option<()>;
}

#[derive(Clone, Copy)]
pub(crate) struct DcFrameBlock {
    pub(crate) size: IntraRectBlockSize,
    pub(crate) bit_depth: BitDepth,
    pub(crate) ibp: bool,
}

/// Predicts a DC or IBP-DC block from stored, in-range `edges` into `target` using `backend`.
pub(crate) fn predict_dc_in_frame_with<T: ReconSample>(
    backend: SimdBackend,
    block: DcFrameBlock,
    edges: (Option<&[T]>, Option<&[T]>),
    target: PlaneMut<'_, T>,
) -> Result<()> {
    validate_sample_type::<T>(block.bit_depth)?;
    let target = block_rows(block.size, target)?;
    with_lane_rows(backend, edges, target, block).ok_or(ovf("DC prediction frame block"))
}

impl LanePredict for DcFrameBlock {
    #[inline]
    fn run<S: Simd, P: IntraLaneSample>(
        self,
        simd: S,
        (left, above): IbpDcEdges<'_, P>,
        target: PlaneMut<'_, P>,
    ) -> Option<()> {
        let Self {
            size,
            bit_depth,
            ibp,
        } = self;
        let sum = |edge: &[P]| crate::sample_range::sum_lanes(simd, edge, false);
        let dc = predict_intra_dc_rect_value_from_sums::<u16>(
            bit_depth,
            size,
            left.map(&sum),
            above.map(&sum),
        )
        .ok()?;
        if !ibp {
            return dispatch_width!(size.width(), dc_fill_rows, simd, dc, (), target);
        }
        let block = IbpDcBlock {
            wide: bit_depth.max_sample() > MAX_NARROW_BLEND_SAMPLE,
            size,
            dc,
        };
        ibp_dc_block(simd, block, (left, above), target)
    }
}

const MAX_NARROW_BLEND_SAMPLE: u16 = 511;

#[inline]
fn dc_fill_rows<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    _simd: S,
    dc: u16,
    (): (),
    target: PlaneMut<'_, P>,
) -> Option<()> {
    let fill = [P::from_lane(dc); W];
    for row in target.into_rows() {
        *row.first_chunk_mut::<W>()? = fill;
    }
    Some(())
}

#[derive(Clone, Copy)]
struct IbpDcBlock {
    wide: bool,
    size: IntraRectBlockSize,
    dc: u16,
}

type IbpDcEdges<'a, P> = (Option<&'a [P]>, Option<&'a [P]>);

impl LanePredict for IbpDcBlock {
    #[inline]
    fn run<S: Simd, P: IntraLaneSample>(
        self,
        simd: S,
        edges: IbpDcEdges<'_, P>,
        pred: PlaneMut<'_, P>,
    ) -> Option<()> {
        ibp_dc_block(simd, self, edges, pred)
    }
}

#[inline]
fn ibp_dc_block<S: Simd, P: IntraLaneSample>(
    simd: S,
    block: IbpDcBlock,
    edges: IbpDcEdges<'_, P>,
    pred: PlaneMut<'_, P>,
) -> Option<()> {
    dispatch_width!(block.size.width(), ibp_dc_rows, simd, block, edges, pred)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn ibp_dc_rows<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    IbpDcBlock { wide, size, dc }: IbpDcBlock,
    (left, above): IbpDcEdges<'_, P>,
    pred: PlaneMut<'_, P>,
) -> Option<()> {
    let height = size.height();
    let row_inverse = IBP_INVERSE.get(usize::from(size.log2_height()) - 2)?;
    let column_inverse =
        u16x16::from_slice(simd, IBP_INVERSE.get(usize::from(size.log2_width()) - 2)?);
    let above_start = if W < height && left.is_some() {
        W / 4
    } else {
        0
    };
    let left_start = if W >= height && above.is_some() {
        height / 4
    } else {
        0
    };
    let lane = u16x16::from_slice(
        simd,
        &core::array::from_fn::<u16, 16, _>(|lane| lane as u16),
    );
    let above_lanes = simd.simd_ge_u16x16(lane, u16x16::splat(simd, above_start as u16));
    let left_lanes = simd.simd_lt_u16x16(lane, u16x16::splat(simd, (W / 4) as u16));
    let dc_lanes = u16x16::splat(simd, dc);
    let above_edge = match above {
        Some(above) => load_lanes::<S, P, W, C>(simd, above.first_chunk::<W>()?)?,
        None => [dc_lanes; C],
    };
    let zero = u16x16::splat(simd, 0);
    let above_rows = if above.is_some() { height / 4 } else { 0 };
    let left_edge = left.unwrap_or(&[]);
    let left_row = |sample: &P| {
        let edge = u16x16::splat(simd, sample.to_u16());
        ibp_dc_lanes(simd, wide, dc_lanes, edge, column_inverse)
    };
    let mut rows = pred.into_rows();
    for (row, &inverse) in row_inverse.iter().enumerate().take(above_rows) {
        let inverse = u16x16::splat(simd, inverse);
        let mut lanes = [dc_lanes; C];
        for (k, (lanes, edge)) in lanes.iter_mut().zip(above_edge).enumerate() {
            let inverse = if k == 0 {
                simd.select_u16x16(above_lanes, inverse, zero)
            } else {
                inverse
            };
            *lanes = ibp_dc_lanes(simd, wide, dc_lanes, edge, inverse);
        }
        if let Some(sample) = left_edge.get(row).filter(|_| left_start == 0) {
            lanes[0] = simd.select_u16x16(left_lanes, left_row(sample), lanes[0]);
        }
        store_lanes::<S, P, W, C>(simd, lanes, rows.next()?.first_chunk_mut::<W>()?)?;
    }
    let rows = rows.take(height - above_rows);
    if left_edge.is_empty() {
        let fill = [P::from_lane(dc); W];
        for out in rows {
            *out.first_chunk_mut::<W>()? = fill;
        }
        return Some(());
    }
    for (out, sample) in rows.zip(left_edge.get(above_rows..)?) {
        let mut lanes = [dc_lanes; C];
        lanes[0] = left_row(sample);
        store_lanes::<S, P, W, C>(simd, lanes, out.first_chunk_mut::<W>()?)?;
    }
    Some(())
}

#[inline]
fn ibp_dc_lanes<S: Simd>(
    simd: S,
    wide: bool,
    dc: u16x16<S>,
    edge: u16x16<S>,
    inverse: u16x16<S>,
) -> u16x16<S> {
    splot_core::in_scope!(simd, {
        if wide {
            return blend_ibp_lanes(
                simd,
                true,
                dc,
                edge,
                u16x16::splat(simd, IBP_WEIGHT_MAX) - inverse,
            );
        }
        let base = (dc << u32::from(IBP_WEIGHT_SHIFT)) + (1 << (IBP_WEIGHT_SHIFT - 1));
        (base + (edge - dc) * inverse) >> u32::from(IBP_WEIGHT_SHIFT)
    })
}

#[inline]
pub(crate) fn blend_ibp_lanes<S: Simd>(
    simd: S,
    wide: bool,
    pred: u16x16<S>,
    edge: u16x16<S>,
    weight: u16x16<S>,
) -> u16x16<S> {
    splot_core::in_scope!(simd, {
        let inverse = u16x16::splat(simd, IBP_WEIGHT_MAX) - weight;
        let round = 1 << (IBP_WEIGHT_SHIFT - 1);
        if !wide {
            return (pred * weight + edge * inverse + round) >> u32::from(IBP_WEIGHT_SHIFT);
        }
        let ints = |lanes: u16x16<S>| lanes.bitcast::<i16x16<S>>();
        let signed = |lanes: u16x16<S>| ints(lanes ^ 0x8000);
        let bias = (1 << 15 << IBP_WEIGHT_SHIFT) + i32::from(round);
        let blend = |samples: i16x16<S>, weights: i16x16<S>| {
            let sum = simd.pairwise_dot_product_i16x16(samples, weights) + bias;
            (sum >> u32::from(IBP_WEIGHT_SHIFT)).bitcast::<u32x8<S>>()
        };
        let low = blend(
            signed(pred).zip_low(signed(edge)),
            ints(weight).zip_low(ints(inverse)),
        );
        let high = blend(
            signed(pred).zip_high(signed(edge)),
            ints(weight).zip_high(ints(inverse)),
        );
        simd.relaxed_narrow_u32x8(low, high)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intra_ibp_dc_oracle::spec_dc;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDcEdges as DcE;
    use predict_intra_ibp_dc_rect_into_with as ibp_dc;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    fn run<T: ReconSample>(
        bd: BitDepth,
        sz: IntraRectBlockSize,
        ed: IntraDcEdges<'_, T>,
        st: usize,
    ) -> Vec<u16> {
        let mut pred = vec![T::try_from_u16(7).unwrap(); st * sz.height()];
        let rows = PlaneMut::new(&mut pred, st, st, sz.height()).unwrap();
        ibp_dc(crate::test_backend(), bd, sz, ed, rows).unwrap();
        pred.chunks(st)
            .flat_map(|row| {
                assert!(row[sz.width()..].iter().all(|sv| sv.to_u16() == 7));
                row[..sz.width()].iter().map(|sv| sv.to_u16())
            })
            .collect()
    }

    #[test]
    fn ibp_dc_matches_spec_and_rejects_invalid_inputs() {
        let (be, mut st) = (crate::test_backend(), 0x0bad_5eed_u64);
        for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 3), (4, 4), (5, 4), (6, 6)] {
            let sz = rs(lw, lh);
            let (bw, bh) = (sz.width(), sz.height());
            for bd in [B8, B10] {
                let max = bd.max_sample();
                for pat in 0..4u8 {
                    let mut sample = |i: usize| match pat {
                        0 => max,
                        1 => 0,
                        2 => [max, 0][i % 2],
                        _ => {
                            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                            ((st >> 33) as u32 % (u32::from(max) + 1)) as u16
                        }
                    };
                    let (lt, ab): (Vec<u16>, Vec<u16>) = (
                        (0..bh).map(&mut sample).collect(),
                        (0..bw).map(&mut sample).collect(),
                    );
                    for (hl, ha) in [(false, false), (false, true), (true, false), (true, true)] {
                        let (lo, ao) = (hl.then_some(&lt[..]), ha.then_some(&ab[..]));
                        let exp = spec_dc(bd, sz, DcE::new(lo, ao), true);
                        assert_eq!(run(bd, sz, DcE::new(lo, ao), bw + 3), exp);
                        if bd == B8 {
                            let nar = |es: &[u16]| es.iter().map(|&v| v as u8).collect::<Vec<_>>();
                            let (l8, a8) = (lo.map(nar), ao.map(nar));
                            assert_eq!(
                                run(bd, sz, DcE::new(l8.as_deref(), a8.as_deref()), bw + 5),
                                exp
                            );
                        }
                    }
                }
            }
        }
        let (s2, mut p8, mut p16) = (rs(2, 2), [9u8; 16], [9u16; 16]);
        let mut err8 = |bd, ed, [w, h]: [usize; 2]| {
            ibp_dc(be, bd, s2, ed, PlaneMut::new(&mut p8, w, w, h).unwrap())
        };
        assert!(err8(B8, DcE::left(&[1, 2, 3]), [4, 4]).is_err());
        assert!(err8(B10, DcE::above(&[1; 4]), [4, 4]).is_err());
        assert!(err8(B8, DcE::above(&[1; 4]), [3, 5]).is_err());
        assert!(err8(B8, DcE::above(&[1; 4]), [4, 3]).is_err());
        let p16_rows = PlaneMut::new(&mut p16, 4, 4, 4).unwrap();
        assert!(ibp_dc(be, B8, s2, DcE::above(&[1u16, 2, 300, 4]), p16_rows).is_err());
        assert_eq!((p8, p16), ([9u8; 16], [9u16; 16]));
        assert_eq!(run::<u8>(B8, s2, DcE::none(), 4), vec![128; 16]);
    }
}
