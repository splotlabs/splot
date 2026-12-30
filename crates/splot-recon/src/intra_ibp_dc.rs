// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! IBP DC intra prediction modifier.

use crate::error::ovf;
use crate::intra::{IntraDcEdges, IntraRectBlockSize};
use crate::intra_dc_math::{
    IntraLaneSample, load_lanes, predict_intra_dc_rect_value_from_sums, store_lanes,
    validate_dc_edge, validate_output_shape, validate_sample_type,
};
use crate::{BitDepth, ReconSample, Result};
use fearless_simd::{Simd, SimdBase, u16x16};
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

macro_rules! dispatch_dc {
    ($backend:expr, $f:ident, $block:ident, $arg:expr, $out:expr) => {
        splot_core::with_simd!($backend, simd => match $block.size.width() {
            4 => $f::<_, _, 4, 1>(simd, $block, $arg, $out),
            8 => $f::<_, _, 8, 1>(simd, $block, $arg, $out),
            16 => $f::<_, _, 16, 1>(simd, $block, $arg, $out),
            32 => $f::<_, _, 32, 2>(simd, $block, $arg, $out),
            _ => $f::<_, _, 64, 4>(simd, $block, $arg, $out),
        })
    };
}

/// Writes rectangular AV2 §7.13.2.10 DC prediction with the §7.13.2.12 IBP blend into caller storage using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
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
    let left_sum = validate_dc_edge(backend, left, size.height(), bit_depth)?;
    let above_sum = validate_dc_edge(backend, above, size.width(), bit_depth)?;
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
                return dispatch_dc!(backend, ibp_dc_rows, block, edges, pred)
                    .ok_or(ovf("IBP DC prediction output shape"));
            }
        };
    }
    predict!(u8_slice, u8_slice_mut);
    predict!(u16_slice, u16_slice_mut);
    Err(crate::error::bad_depth::<T>(bit_depth))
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
        dispatch_dc!(backend, dc_frame_rows, block, (), samples)
    } else if let Some(samples) = T::u16_slice_mut(samples) {
        dispatch_dc!(backend, dc_frame_rows, block, (), samples)
    } else {
        None
    };
    written.ok_or(ovf("DC prediction frame block"))
}

#[inline]
fn dc_column_sum<S: Simd, P: IntraLaneSample>(
    simd: S,
    rows: &[P],
    stride: usize,
    column: &mut [P],
) -> u32 {
    splot_core::in_scope!(simd, {
        let pairs = |word: &[P; 8]| {
            let (lo, hi) = simd.widen_u16x8(P::load8(simd, word));
            lo + hi
        };
        let mut acc = fearless_simd::u32x4::splat(simd, 0);
        for (i, word) in column.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let at = i * 8 * stride;
            let lanes = splot_core::simd::lanes_from_fn(|k| rows[at + k * stride]);
            *word = lanes;
            acc += pairs(&lanes);
        }
        if let Some(short) = column.as_mut_array::<4>() {
            let lanes = splot_core::simd::lanes_from_fn(|k| rows[k * stride]);
            *short = lanes;
            let [a, b, c, d] = lanes;
            let zero = P::default();
            acc = pairs(&[a, b, c, d, zero, zero, zero, zero]);
        }
        simd.reduce_sum_u32x4(acc)
    })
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
    (): (),
    samples: &mut [P],
) -> Option<()> {
    let height = size.height();
    let mut column;
    let (left_slice, left_sum) = if left {
        column = [P::default(); 64];
        let rows = samples.get(origin.checked_sub(1)?..)?;
        let column = column.get_mut(..height)?;
        rows.get((height - 1).checked_mul(stride)?)?;
        let left_sum = dc_column_sum(simd, rows, stride, column);
        (Some(&*column), Some(left_sum))
    } else {
        (None, None)
    };
    let (before, target) = samples.split_at_mut_checked(origin)?;
    let above_slice = if above {
        let row = before.get(origin.checked_sub(stride)?..)?;
        Some(row.first_chunk::<W>()?.as_slice())
    } else {
        None
    };
    let above_sum = above_slice.map(|edge| crate::sample_range::sum_lanes(simd, edge, false));
    let dc = if let (4, None, Some(top)) = (W, left_sum, above_sum) {
        crate::intra_dc_math::round2_u32(top, 2) as u16
    } else {
        predict_intra_dc_rect_value_from_sums::<u16>(bit_depth, size, left_sum, above_sum).ok()?
    };
    if !ibp {
        let fill = [P::from_lane(dc); W];
        if height == 4 {
            let last = (height - 1).checked_mul(stride)?.checked_add(W)?;
            let target = target.get_mut(..last)?;
            for row in 0..4 {
                *target[row * stride..].first_chunk_mut::<W>()? = fill;
            }
        } else {
            for row in target.chunks_mut(stride).take(height) {
                *row.first_chunk_mut::<W>()? = fill;
            }
        }
        return Some(());
    }
    let block = IbpDcBlock {
        wide: bit_depth.max_sample() > MAX_NARROW_BLEND_SAMPLE,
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
    splot_core::in_scope!(simd, {
        let height = size.height();
        let row_inverse = IBP_INVERSE.get(usize::from(size.log2_height()) - 2)?;
        let column_inverse =
            u16x16::from_slice(simd, IBP_INVERSE.get(usize::from(size.log2_width()) - 2)?);
        let above_start = if W < height && left.is_some() {
            W / 4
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
            if let Some(sample) = left_edge.get(row).filter(|_| W < height) {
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
    })
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn ibp_dc_mulhrs_avx2(
        token: Avx2,
        dc: u16x16<fearless_simd::Avx2>,
        edge: u16x16<fearless_simd::Avx2>,
        inverse: u16x16<fearless_simd::Avx2>,
    ) -> u16x16<fearless_simd::Avx2> {
        use core::arch::x86_64::{
            __m256i, _mm256_add_epi16, _mm256_mulhrs_epi16, _mm256_slli_epi16, _mm256_sub_epi16,
        };
        use fearless_simd::SimdInto;
        let dc_v: __m256i = dc.into();
        let edge_v: __m256i = edge.into();
        let inv_v: __m256i = inverse.into();
        let delta = _mm256_mulhrs_epi16(
            _mm256_sub_epi16(edge_v, dc_v),
            _mm256_slli_epi16::<8>(inv_v),
        );
        _mm256_add_epi16(dc_v, delta).simd_into(token)
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline]
    fn ibp_dc_mulhrs_neon(
        token: Neon,
        dc: u16x16<fearless_simd::Neon>,
        edge: u16x16<fearless_simd::Neon>,
        inverse: u16x16<fearless_simd::Neon>,
    ) -> u16x16<fearless_simd::Neon> {
        use core::arch::aarch64::{
            vaddq_s16, vqrdmulhq_s16, vreinterpretq_s16_u16, vreinterpretq_u16_s16, vshlq_n_s16,
            vsubq_s16,
        };
        use fearless_simd::{SimdCombine, SimdFrom, SimdSplit, u16x8};
        let (dc0, dc1) = dc.split();
        let (e0, e1) = edge.split();
        let (i0, i1) = inverse.split();
        let half = |d: u16x8<fearless_simd::Neon>,
                    e: u16x8<fearless_simd::Neon>,
                    inv: u16x8<fearless_simd::Neon>| {
            let d = vreinterpretq_s16_u16(d.into());
            let e = vreinterpretq_s16_u16(e.into());
            let inv = vreinterpretq_s16_u16(inv.into());
            let delta = vqrdmulhq_s16(vsubq_s16(e, d), vshlq_n_s16::<8>(inv));
            u16x8::simd_from(token, vreinterpretq_u16_s16(vaddq_s16(d, delta)))
        };
        half(dc0, e0, i0).combine(half(dc1, e1, i1))
    }
);

#[inline]
fn ibp_dc_lanes<S: Simd>(
    simd: S,
    wide: bool,
    dc: u16x16<S>,
    edge: u16x16<S>,
    inverse: u16x16<S>,
) -> u16x16<S> {
    #[cfg(target_arch = "x86_64")]
    if wide && let Some(token) = simd.level().as_avx2() {
        let (dc_a, edge_a, inv_a): ([u16; 16], [u16; 16], [u16; 16]) =
            (dc.into(), edge.into(), inverse.into());
        let out: [u16; 16] = ibp_dc_mulhrs_avx2(
            token,
            u16x16::from_slice(token, &dc_a),
            u16x16::from_slice(token, &edge_a),
            u16x16::from_slice(token, &inv_a),
        )
        .into();
        return u16x16::from_slice(simd, &out);
    }
    #[cfg(target_arch = "aarch64")]
    if wide && let Some(token) = simd.level().as_neon() {
        let (dc_a, edge_a, inv_a): ([u16; 16], [u16; 16], [u16; 16]) =
            (dc.into(), edge.into(), inverse.into());
        let out: [u16; 16] = ibp_dc_mulhrs_neon(
            token,
            u16x16::from_slice(token, &dc_a),
            u16x16::from_slice(token, &edge_a),
            u16x16::from_slice(token, &inv_a),
        )
        .into();
        return u16x16::from_slice(simd, &out);
    }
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

/// Blends 8-bit samples or 10-bit DC edges. For DC the inverse weight is at most 60,
/// so both rounded products fit in u16. Negative deltas use a bias of 63 to round ties up.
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
        let up = simd.saturating_sub_u16x16(edge, pred) * inverse + round;
        let down = simd.saturating_sub_u16x16(pred, edge) * inverse + (round - 1);
        let shift = u32::from(IBP_WEIGHT_SHIFT);
        pred + (up >> shift) - (down >> shift)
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
        ibp_dc(crate::test_backend(), bd, sz, ed, &mut pred, st).unwrap();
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
        let err8 = |bd, ed, out: &mut [u8], st| ibp_dc(be, bd, s2, ed, out, st);
        assert!(err8(B8, DcE::left(&[1, 2, 3]), &mut p8, 4).is_err());
        assert!(err8(B10, DcE::above(&[1; 4]), &mut p8, 4).is_err());
        assert!(err8(B8, DcE::above(&[1; 4]), &mut p8[..15], 3).is_err());
        assert!(err8(B8, DcE::above(&[1; 4]), &mut p8[..15], 4).is_err());
        assert!(err8(B8, DcE::above(&[1; 4]), &mut p8, usize::MAX).is_err());
        assert!(ibp_dc(be, B8, s2, DcE::above(&[1u16, 2, 300, 4]), &mut p16, 4).is_err());
        assert_eq!((p8, p16), ([9u8; 16], [9u16; 16]));
        assert_eq!(run::<u8>(B8, s2, DcE::none(), 4), vec![128; 16]);
        let mut short = [9u8; 15];
        assert!(ibp_dc(be, B8, s2, DcE::none(), &mut short, 4).is_err() && short == [9; 15]);
    }
}
