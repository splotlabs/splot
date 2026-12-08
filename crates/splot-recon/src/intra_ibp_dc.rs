// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! IBP DC intra prediction modifier.

use crate::intra::{IntraDcEdges, IntraRectBlockSize};
use crate::intra_dc_math::{
    IntraLaneSample, dc_midpoint, load_lanes, predict_intra_dc_rect_value_from_sums, round2_u32,
    store_lanes, validate_dc_edge, validate_output_shape, validate_sample_type,
};
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Bytes, Simd, SimdBase, i16x16, u16x16, u32x8};
use splot_core::simd::SimdBackend;

const IBP_WEIGHT_MAX: u16 = 128;
const IBP_WEIGHT_SHIFT: u8 = 7;

#[rustfmt::skip]
const IBP_WEIGHTS: [[u16; 16]; 5] = [
    [96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [86, 107, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [77, 90, 102, 115, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [71, 78, 86, 92, 100, 107, 114, 121, 0, 0, 0, 0, 0, 0, 0, 0],
    [68, 72, 76, 79, 83, 87, 90, 94, 98, 102, 106, 109, 113, 117, 121, 124],
];

const IBP_INVERSE: [[u16; 16]; 5] = {
    let mut table = [[0u16; 16]; 5];
    let mut row = 0;
    while row < 5 {
        let mut lane = 0;
        while lane < 1 << row {
            table[row][lane] = IBP_WEIGHT_MAX - IBP_WEIGHTS[row][lane];
            lane += 1;
        }
        row += 1;
    }
    table
};

/// Writes rectangular AV2 §7.13.2.10 DC prediction with the §7.13.2.12 IBP blend into caller storage using caller-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_ibp_dc_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    pred: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    validate_output_shape(
        size,
        pred.len(),
        stride_samples,
        "intra prediction output buffer length",
    )?;
    let (left, above) = (edges.left_samples(), edges.above_samples());
    let left_sum = validate_dc_edge(left, size.height(), bit_depth)?;
    let above_sum = validate_dc_edge(above, size.width(), bit_depth)?;
    let dc = predict_intra_dc_rect_value_from_sums::<T>(bit_depth, size, left_sum, above_sum)?;
    let wide = bit_depth.max_sample() > MAX_NARROW_BLEND_SAMPLE;
    macro_rules! predict {
        ($view:ident, $view_mut:ident) => {
            if let Some(pred) = T::$view_mut(pred) {
                let edges = (left.and_then(T::$view), above.and_then(T::$view));
                let block = IbpDcBlock {
                    wide,
                    size,
                    dc: dc.to_u16(),
                    stride: stride_samples,
                };
                return splot_core::with_simd!(backend, simd => ibp_dc_block(simd, block, edges, pred))
                    .ok_or(ReconError::ArithmeticOverflow {
                        context: "IBP DC prediction output shape",
                    });
            }
        };
    }
    predict!(u8_slice, u8_slice_mut);
    predict!(u16_slice, u16_slice_mut);
    Err(ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth,
    })
}

#[cfg(test)]
pub(crate) fn predict_intra_ibp_dc_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    pred: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    predict_intra_ibp_dc_rect_into_with(
        crate::test_backend(),
        bit_depth,
        size,
        edges,
        pred,
        stride_samples,
    )
}

#[derive(Clone, Copy)]
pub(crate) struct DcFrameBlock {
    pub(crate) size: IntraRectBlockSize,
    pub(crate) bit_depth: BitDepth,
    pub(crate) origin: usize,
    pub(crate) stride: usize,
    pub(crate) left: bool,
    pub(crate) above: bool,
    pub(crate) ibp: bool,
}

pub(crate) fn predict_dc_in_frame_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &mut [T],
    block: DcFrameBlock,
) -> Result<()> {
    validate_sample_type::<T>(block.bit_depth)?;
    let written = if let Some(samples) = T::u8_slice_mut(samples) {
        splot_core::with_simd!(backend, simd => dc_frame_block(simd, block, samples))
    } else if let Some(samples) = T::u16_slice_mut(samples) {
        splot_core::with_simd!(backend, simd => dc_frame_block(simd, block, samples))
    } else {
        None
    };
    written.ok_or(ReconError::ArithmeticOverflow {
        context: "DC prediction frame block",
    })
}

#[inline]
fn dc_frame_block<S: Simd, P: IntraLaneSample>(
    simd: S,
    block: DcFrameBlock,
    samples: &mut [P],
) -> Option<()> {
    match block.size.width() {
        4 => dc_frame_rows::<S, P, 4, 1>(simd, block, samples),
        8 => dc_frame_rows::<S, P, 8, 1>(simd, block, samples),
        16 => dc_frame_rows::<S, P, 16, 1>(simd, block, samples),
        32 => dc_frame_rows::<S, P, 32, 2>(simd, block, samples),
        _ => dc_frame_rows::<S, P, 64, 4>(simd, block, samples),
    }
}

#[inline]
fn dc_frame_rows<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    DcFrameBlock {
        size,
        bit_depth,
        origin,
        stride,
        left,
        above,
        ibp,
    }: DcFrameBlock,
    samples: &mut [P],
) -> Option<()> {
    let height = size.height();
    let max = bit_depth.max_sample();
    let sum = |edge: &[P]| crate::sample_range::sum_lanes(simd, edge, false);
    let dc_from_sums = |left_sum: Option<u32>, above_sum: Option<u32>| -> Option<u16> {
        let v = match (left_sum, above_sum) {
            (Some(l), Some(a)) => {
                let (shift, scale) =
                    crate::intra_dc_math::resolve_divisor_32((W + height) as u32).ok()?;
                round2_u32((l + a).wrapping_mul(u32::from(scale)), shift)
            }
            (Some(l), None) => round2_u32(l, size.log2_height()),
            (None, Some(a)) => round2_u32(a, size.log2_width()),
            (None, None) => u32::from(dc_midpoint(bit_depth)),
        };
        Some(v.min(u32::from(max)) as u16)
    };
    let mut column = [P::default(); 64];
    let left_col = if left {
        let rows = samples.get(origin.checked_sub(1)?..)?;
        let mut count = 0usize;
        for (slot, row) in column
            .get_mut(..height)?
            .iter_mut()
            .zip(rows.chunks(stride))
        {
            *slot = *row.first()?;
            count += 1;
        }
        (count == height).then_some(column.get(..height)?)?
    } else {
        &[][..]
    };
    let left_slice = left.then_some(left_col);
    let (before, target) = samples.split_at_mut_checked(origin)?;
    let above_slice = if above {
        Some(
            before
                .get(origin.checked_sub(stride)?..)?
                .first_chunk::<W>()?
                .as_slice(),
        )
    } else {
        None
    };
    let dc = dc_from_sums(left_slice.map(&sum), above_slice.map(&sum))?;
    if !ibp {
        let fill = [P::from_lane(dc); W];
        for row in target.chunks_mut(stride).take(height) {
            *row.first_chunk_mut::<W>()? = fill;
        }
        return Some(());
    }
    let block = IbpDcBlock {
        wide: max > MAX_NARROW_BLEND_SAMPLE,
        size,
        dc,
        stride,
    };
    ibp_dc_rows::<S, P, W, C>(simd, block, (left_slice, above_slice), target)
}

const MAX_NARROW_BLEND_SAMPLE: u16 = 511;

#[derive(Clone, Copy)]
struct IbpDcBlock {
    wide: bool,
    size: IntraRectBlockSize,
    dc: u16,
    stride: usize,
}

type IbpDcEdges<'a, P> = (Option<&'a [P]>, Option<&'a [P]>);

#[inline]
fn ibp_dc_block<S: Simd, P: IntraLaneSample>(
    simd: S,
    block: IbpDcBlock,
    edges: IbpDcEdges<'_, P>,
    pred: &mut [P],
) -> Option<()> {
    match block.size.width() {
        4 => ibp_dc_rows::<S, P, 4, 1>(simd, block, edges, pred),
        8 => ibp_dc_rows::<S, P, 8, 1>(simd, block, edges, pred),
        16 => ibp_dc_rows::<S, P, 16, 1>(simd, block, edges, pred),
        32 => ibp_dc_rows::<S, P, 32, 2>(simd, block, edges, pred),
        _ => ibp_dc_rows::<S, P, 64, 4>(simd, block, edges, pred),
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn ibp_dc_rows<S: Simd, P: IntraLaneSample, const W: usize, const C: usize>(
    simd: S,
    IbpDcBlock {
        wide,
        size,
        dc,
        stride,
    }: IbpDcBlock,
    (left, above): IbpDcEdges<'_, P>,
    pred: &mut [P],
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
    let mut rows = pred.chunks_mut(stride);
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
    use crate::intra::predict_intra_dc_rect_value;
    use crate::intra_dc_math::round2_u32;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    fn blend(edge: u16, pred: u16, w: u16) -> u16 {
        round2_u32(
            u32::from(edge) * u32::from(IBP_WEIGHT_MAX - w) + u32::from(pred) * u32::from(w),
            IBP_WEIGHT_SHIFT,
        ) as u16
    }

    fn spec_ibp_dc(
        bd: BitDepth,
        size: IntraRectBlockSize,
        left: Option<&[u16]>,
        above: Option<&[u16]>,
    ) -> Vec<u16> {
        let (w, h) = (size.width(), size.height());
        let dc = predict_intra_dc_rect_value(bd, size, IntraDcEdges::new(left, above)).unwrap();
        let mut pred = vec![dc; w * h];
        let wt = |l2: u8, i: usize| IBP_WEIGHTS[usize::from(l2) - 2][i];
        if let Some(a) = above {
            let s = if w < h && left.is_some() { w >> 2 } else { 0 };
            for i in 0..h >> 2 {
                for j in s..w {
                    pred[i * w + j] = blend(a[j], pred[i * w + j], wt(size.log2_height(), i));
                }
            }
        }
        if let Some(l) = left {
            let s = if w >= h && above.is_some() { h >> 2 } else { 0 };
            for i in s..h {
                for j in 0..w >> 2 {
                    pred[i * w + j] = blend(l[i], pred[i * w + j], wt(size.log2_width(), j));
                }
            }
        }
        pred
    }

    fn run<T: ReconSample>(
        bd: BitDepth,
        size: IntraRectBlockSize,
        edges: IntraDcEdges<'_, T>,
        stride: usize,
    ) -> Vec<u16> {
        let mut pred = vec![T::try_from_u16(7).unwrap(); stride * size.height()];
        predict_intra_ibp_dc_rect_into(bd, size, edges, &mut pred, stride).unwrap();
        pred.chunks(stride)
            .flat_map(|r| {
                assert!(r[size.width()..].iter().all(|s| s.to_u16() == 7));
                r[..size.width()].iter().map(|s| s.to_u16())
            })
            .collect()
    }

    #[test]
    fn ibp_dc_matches_spec_and_rejects_invalid_inputs() {
        let mut state = 0x0bad_5eed_u64;
        let mut next = |max: u16| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as u32 % (u32::from(max) + 1)) as u16
        };
        for (lw, lh) in (2..=6u8).flat_map(|w| (2..=6u8).map(move |h| (w, h))) {
            let size = rs(lw, lh);
            let (w, h) = (size.width(), size.height());
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                let max = bd.max_sample();
                for pat in 0..5 {
                    let mut sample = |i: usize| match pat {
                        0 => max,
                        1 => 0,
                        2 => [max, 0][i % 2],
                        _ => next(max),
                    };
                    let (left, above): (Vec<u16>, Vec<u16>) = (
                        (0..h).map(&mut sample).collect(),
                        (0..w).map(&mut sample).collect(),
                    );
                    for (hl, ha) in [(false, false), (false, true), (true, false), (true, true)] {
                        let (lo, ao) = (hl.then_some(&left[..]), ha.then_some(&above[..]));
                        let exp = spec_ibp_dc(bd, size, lo, ao);
                        assert_eq!(run(bd, size, IntraDcEdges::new(lo, ao), w + 3), exp);
                        if bd == BitDepth::Eight {
                            let n = |e: &[u16]| e.iter().map(|&v| v as u8).collect::<Vec<_>>();
                            let (l8, a8) = (lo.map(n), ao.map(n));
                            assert_eq!(
                                run(
                                    bd,
                                    size,
                                    IntraDcEdges::new(l8.as_deref(), a8.as_deref()),
                                    w + 5
                                ),
                                exp
                            );
                        }
                    }
                }
            }
        }
        let s2 = rs(2, 2);
        let mut p8 = [9u8; 16];
        let mut p16 = [9u16; 16];
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Eight,
                s2,
                IntraDcEdges::left(&[1u8, 2, 3]),
                &mut p8,
                4
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Eight,
                s2,
                IntraDcEdges::above(&[1u16, 2, 300, 4]),
                &mut p16,
                4
            ),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Ten,
                s2,
                IntraDcEdges::above(&[1u8; 4]),
                &mut p8,
                4
            ),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        ));
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Eight,
                s2,
                IntraDcEdges::above(&[1u8; 4]),
                &mut p8[..15],
                3
            ),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Eight,
                s2,
                IntraDcEdges::above(&[1u8; 4]),
                &mut p8[..15],
                4
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            predict_intra_ibp_dc_rect_into(
                BitDepth::Eight,
                s2,
                IntraDcEdges::above(&[1u8; 4]),
                &mut p8,
                usize::MAX
            ),
            Err(ReconError::ArithmeticOverflow {
                context: "intra prediction output buffer length"
            })
        ));
        assert_eq!((p8, p16), ([9u8; 16], [9u16; 16]));
    }
}
