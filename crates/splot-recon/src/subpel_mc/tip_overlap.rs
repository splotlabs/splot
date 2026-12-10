// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use fearless_simd::{Bytes, Simd, SimdBase, SimdWiden, i16x8, u8x16, u16x8};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{Neon, SimdFrom};

/// Output columns 4..12 of the last block that `subpel_predict_12x12_bilinear_overlap_into_with` predicted, with the reference and geometry it read them at.
pub struct BilinearOverlapCarry<'a, T: ReconSample> {
    source: Option<(&'a [T], usize, [i32; 4])>,
    columns: [[u16; 8]; 12],
}

impl<T: ReconSample> Default for BilinearOverlapCarry<'_, T> {
    fn default() -> Self {
        Self {
            source: None,
            columns: [[0; 8]; 12],
        }
    }
}

#[cfg(feature = "test-oracle")]
/// Returns the carried geometry and all samples for exact fixture checks.
pub fn tip_carry_fixture_state<'a, T: ReconSample>(
    carry: &'a BilinearOverlapCarry<'_, T>,
) -> (Option<[i32; 4]>, &'a [[u16; 8]; 12]) {
    (
        carry.source.map(|(_, _, geometry)| geometry),
        &carry.columns,
    )
}

/// Predicts an unscaled 12x12 bilinear block whose every tap lies inside both the clip bounds and the plane, so no sample is clamped, writing it at `stride` using caller-selected `backend`; returns `Ok(false)` without writing for any other block.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn subpel_predict_12x12_bilinear_overlap_into_with<'a, T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
    carry: &mut BilinearOverlapCarry<'a, T>,
) -> Result<bool> {
    tip_overlap_observed(
        backend,
        reference,
        params,
        output,
        stride,
        carry,
        &mut |_| {},
    )
}

#[inline]
fn tip_overlap_observed<'a, T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
    carry: &mut BilinearOverlapCarry<'a, T>,
    observe: &mut impl FnMut(&'static str),
) -> Result<bool> {
    let Some((window, output, geometry, ref_stride, reuse)) =
        prepare_12x12_overlap(reference, params, output, stride, carry)?
    else {
        return Ok(false);
    };
    let [_, _, h_phase, v_phase] = geometry;
    let block = (window, ref_stride, output, stride, &mut carry.columns);
    splot_core::with_simd!(backend, simd => {
        if reuse {
            observe("tip.overlap.fearless-reuse");
            bilinear_12x12_block::<_, T, true>(simd, block, (h_phase, v_phase));
        } else {
            observe("tip.overlap.fearless-fresh");
            bilinear_12x12_block::<_, T, false>(simd, block, (h_phase, v_phase));
        }
    });
    carry.source = Some((reference.samples(), ref_stride, geometry));
    Ok(true)
}

#[cfg(feature = "test-oracle")]
/// Returns the observed paths for a pair of overlapping predictions.
///
/// # Errors
/// Returns an error on invalid fixture geometry or storage.
pub fn tip_overlap_fixture_paths<T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: [SubpelPredictParams; 2],
    stride: usize,
) -> Result<Option<String>> {
    let mut routes = Vec::new();
    let mut output = vec![0; 12 * stride];
    let mut carry = BilinearOverlapCarry::default();
    for params in params {
        if !tip_overlap_observed(
            backend,
            reference,
            &params,
            &mut output,
            stride,
            &mut carry,
            &mut |route| routes.push(route),
        )? {
            return Ok(None);
        }
    }
    Ok(Some(routes.join("+")))
}

#[inline]
#[expect(clippy::type_complexity)]
fn prepare_12x12_overlap<'a, 'o, T: ReconSample>(
    reference: &PlaneSlice<'a, T>,
    params: &SubpelPredictParams,
    output: &'o mut [u16],
    stride: usize,
    carry: &BilinearOverlapCarry<'a, T>,
) -> Result<Option<(&'a [T], &'o mut [u16], [i32; 4], usize, bool)>> {
    const SIZE: usize = 12;
    if params.interp != InterpolationFilter::Bilinear
        || params.step_x != 1 << SCALE_SUBPEL_BITS
        || params.step_y != 1 << SCALE_SUBPEL_BITS
        || params.w != SIZE
        || params.h != SIZE
        || stride < SIZE
    {
        return Ok(None);
    }
    let x0 = params.start_x >> SCALE_SUBPEL_BITS;
    let y0 = params.start_y >> SCALE_SUBPEL_BITS;
    if x0 < params.first_x.max(0)
        || y0 < params.first_y.max(0)
        || x0 + SIZE as i32 > params.last_x.min(reference.width() as i32 - 1)
        || y0 + SIZE as i32 > params.last_y.min(reference.readable_rows() as i32 - 1)
    {
        return Ok(None);
    }
    let needed = stride
        .checked_mul(SIZE - 1)
        .and_then(|rows| rows.checked_add(SIZE))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "12x12 bilinear overlap output length",
        })?;
    if output.len() < needed {
        return Err(ReconError::BufferLengthMismatch {
            expected: needed,
            actual: output.len(),
        });
    }
    let output = &mut output[..needed];
    let h_phase = (params.start_x >> 6) & SUBPEL_MASK;
    let v_phase = (params.start_y >> 6) & SUBPEL_MASK;
    let geometry = [x0, y0, h_phase, v_phase];
    let (x0, y0) = (x0 as usize, y0 as usize);
    let ref_stride = reference.stride_samples();
    let origin = y0 * ref_stride + x0;
    let Some(window) = reference
        .samples()
        .get(origin..origin + SIZE * ref_stride + SIZE + 1)
    else {
        return Ok(None);
    };
    let reuse = carry
        .source
        .is_some_and(|(samples, carry_stride, [x, y, h, v])| {
            samples.as_ptr() == reference.samples().as_ptr()
                && carry_stride == ref_stride
                && [x + 8, y, h, v] == geometry
        });
    Ok(Some((window, output, geometry, ref_stride, reuse)))
}

pub(super) type Block12x12<'s, T> = (&'s [T], usize, &'s mut [u16], usize, &'s mut [[u16; 8]; 12]);

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn bilinear_12x12_block<S: Simd, T: ReconSample, const REUSE: bool>(
    simd: S,
    block: Block12x12<'_, T>,
    (h_phase, v_phase): (i32, i32),
) {
    let lanes = |line: &[T], col: usize| sample_lanes(simd, line, col);
    let (left_weight, right_weight) = (16 - h_phase as u16, h_phase as u16);
    let horizontal = |line: &[T], col: usize| {
        lanes(line, col) * left_weight + lanes(line, col + 1) * right_weight
    };
    let (top_weight, bottom_weight) = (16 - v_phase as u16, v_phase as u16);
    match (h_phase, v_phase) {
        (0, 0) => bilinear_12x12_rows::<S, T, REUSE>(block, lanes, |top, _| top),
        (_, 0) => {
            bilinear_12x12_rows::<S, T, REUSE>(block, horizontal, |top, _| (top + 8) >> 4);
        }
        (0, _) => bilinear_12x12_rows::<S, T, REUSE>(block, lanes, |top, bottom| {
            (top * top_weight + bottom * bottom_weight + 8) >> 4
        }),
        _ => bilinear_12x12_rows::<S, T, REUSE>(block, horizontal, |top, bottom| {
            bilinear_blend_rows::<S, T>(top, bottom, v_phase as u16)
        }),
    }
}

/// `Round2(top * (16 - v) + bottom * v, 8)` of two horizontal bilinear rows of `T` samples, in 16-bit lanes.
#[doc(hidden)]
#[expect(clippy::inline_always)]
#[inline(always)]
pub fn bilinear_blend_rows<S: Simd, T: ReconSample>(
    top: u16x8<S>,
    bottom: u16x8<S>,
    v: u16,
) -> u16x8<S> {
    blend_rows_observed::<S, T>(top, bottom, v, &mut |_| {})
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn blend_rows_observed<S: Simd, T: ReconSample>(
    top: u16x8<S>,
    bottom: u16x8<S>,
    v: u16,
    observe: &mut impl FnMut(&'static str),
) -> u16x8<S> {
    if u8::try_from(T::MAX_VALUE).is_ok() {
        observe("tip.row-blend.byte-fearless");
        return (top * (16 - v) + bottom * v + 128) >> 8;
    }
    const { assert!(16 * BitDepth::Ten.max_sample() as i32 <= i16::MAX as i32 / 2) };
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = top.simd.level().as_neon() {
        observe("tip.row-blend.word-neon");
        let blended = neon_blend_rows(neon, top.to_array(), bottom.to_array(), v);
        return u16x8::load_array(top.simd, blended);
    }
    observe("tip.row-blend.word-fearless");
    let (top, bottom, v) = (
        top.bitcast::<i16x8<S>>(),
        bottom.bitcast::<i16x8<S>>(),
        v as i16,
    );
    let delta = bottom - top;
    let scaled = (delta >> 4) * v + (((delta & 15) * v) >> 4);
    ((top + scaled + 8) >> 4).bitcast()
}

#[cfg(feature = "test-oracle")]
/// Returns the body observed for the prepared-row blend.
#[must_use]
pub fn tip_row_blend_fixture_path<T: ReconSample>(
    backend: SimdBackend,
    rows: [[u16; 8]; 2],
    phase: u16,
) -> &'static str {
    let mut path = "unknown";
    splot_core::with_simd!(backend, simd => {
        let [a, b] = rows.map(|row| u16x8::load_array(simd, row));
        let _ = blend_rows_observed::<_, T>(a, b, phase, &mut |route| path = route);
    });
    path
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn neon_blend_rows(neon: Neon, top: [u16; 8], bottom: [u16; 8], v: u16) -> [u16; 8] {
        use core::arch::aarch64::{
            vaddq_u16, vqdmulhq_n_s16, vreinterpretq_s16_u16, vreinterpretq_u16_s16, vrshrq_n_u16,
            vsubq_u16,
        };
        let top = u16x8::load_array(neon, top).into();
        let delta = vreinterpretq_s16_u16(vsubq_u16(u16x8::load_array(neon, bottom).into(), top));
        let scaled = vreinterpretq_u16_s16(vqdmulhq_n_s16(delta, (v << 11) as i16));
        u16x8::<Neon>::simd_from(neon, vrshrq_n_u16::<4>(vaddq_u16(top, scaled))).to_array()
    }
);

#[expect(clippy::inline_always)]
#[inline(always)]
fn sample_lanes<S: Simd, T: ReconSample>(simd: S, line: &[T], col: usize) -> u16x8<S> {
    if let Some(lanes) = T::u16_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        return u16x8::load_array_ref(simd, lanes);
    }
    if let Some(bytes) = T::u8_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        let mut padded = [0u8; 16];
        padded[..8].copy_from_slice(bytes); // splot-copy-ok: zero-extend eight byte samples into a 16-byte SIMD load
        return u8x16::load_array(simd, padded).widen().0;
    }
    u16x8::splat(simd, 0)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn bilinear_12x12_rows<S: Simd, T: ReconSample, const REUSE: bool>(
    (window, ref_stride, output, stride, columns): Block12x12<'_, T>,
    horizontal: impl Fn(&[T], usize) -> u16x8<S>,
    vertical: impl Fn(u16x8<S>, u16x8<S>) -> u16x8<S>,
) {
    let line = |row: usize| &window[row * ref_stride..row * ref_stride + 13];
    let mut top = [horizontal(line(0), 0), horizontal(line(0), 4)];
    for (row, carried) in columns.iter_mut().enumerate() {
        let source = line(row + 1);
        let bottom = [horizontal(source, 0), horizontal(source, 4)];
        let output = &mut output[row * stride..row * stride + 12];
        if REUSE {
            output[..4].copy_from_slice(&carried[4..]); // splot-copy-ok: the left neighbour's last four filtered columns
        } else if let Some(left) = output.first_chunk_mut::<8>() {
            vertical(top[0], bottom[0]).store_array(left);
        }
        let right = vertical(top[1], bottom[1]).to_array();
        if let Some(slot) = output.last_chunk_mut::<8>() {
            *slot = right;
        }
        *carried = right;
        top = bottom;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::full_pel_params;
    use super::*;

    #[test]
    fn blended_rows_match_the_widened_sum_at_both_depths() {
        fn check<S: Simd, T: ReconSample>(simd: S, max_row: u16) {
            let rows = [
                0,
                1,
                15,
                16,
                17,
                max_row / 2,
                max_row - 16,
                max_row - 1,
                max_row,
            ];
            let mut state = 0x9e37_79b9_u32;
            let mut rnd = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % (u32::from(max_row) + 1)) as u16
            };
            let tops: Vec<u16> = rows.into_iter().chain((0..64).map(|_| rnd())).collect();
            for v in 0..16u16 {
                for (i, &top) in tops.iter().enumerate() {
                    let bottom: [u16; 8] = if i < rows.len() {
                        core::array::from_fn(|l| {
                            (rows[l] ^ (rows[(l + usize::from(v)) % rows.len()] & 15)).min(max_row)
                        })
                    } else {
                        core::array::from_fn(|_| rnd())
                    };
                    let blended = bilinear_blend_rows::<_, T>(
                        u16x8::splat(simd, top),
                        u16x8::load_array(simd, bottom),
                        v,
                    );
                    let expected = bottom.map(|b| {
                        ((u32::from(top) * u32::from(16 - v) + u32::from(b) * u32::from(v) + 128)
                            >> 8) as u16
                    });
                    assert_eq!(blended.to_array(), expected);
                }
            }
        }
        splot_core::with_simd!(crate::test_backend(), simd => {
            check::<_, u8>(simd, 16 * 255);
            check::<_, u16>(simd, 16 * 1023);
        });
    }

    #[test]
    fn bilinear_12x12_overlap_matches_block_and_keeps_carry_on_error() {
        let wide: Vec<u16> = (0..48 * 40)
            .map(|i| ((i * 37 + i / 48 * 19) % 1024) as u16)
            .collect();
        let narrow: Vec<u8> = wide.iter().map(|&s| (s >> 2) as u8).collect();
        let view = PlaneSlice::from_contiguous(&wide, 48, 40).unwrap();
        let unit = |x: i32| SubpelPredictParams {
            start_x: (x << 10) + (5 << 6),
            start_y: (8 << 10) + (9 << 6),
            bit_depth: BitDepth::Ten,
            ..full_pel_params(InterpolationFilter::Bilinear, 12, 12, x, 8, 48, 40)
        };
        let mut expected = vec![0; 144];
        subpel_predict_block_into(&view, &unit(16), &mut expected).unwrap();
        let backend = crate::test_backend();
        for poison in [false, true] {
            let (mut out, mut carry) = (vec![0; 11 * 16 + 12], BilinearOverlapCarry::default());
            assert!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(8),
                    &mut out,
                    16,
                    &mut carry
                )
                .unwrap()
            );
            assert!(matches!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(16),
                    &mut out,
                    usize::MAX / 11 + 1,
                    &mut carry
                ),
                Err(ReconError::ArithmeticOverflow { .. })
            ));
            assert!(matches!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(16),
                    &mut out[1..],
                    16,
                    &mut carry
                ),
                Err(ReconError::BufferLengthMismatch { .. })
            ));
            if poison {
                carry.columns = [[u16::MAX; 8]; 12];
            }
            out.fill(0x5a5a);
            assert!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(16),
                    &mut out,
                    16,
                    &mut carry
                )
                .unwrap()
            );
            let block: Vec<u16> = (0..12)
                .flat_map(|r| out[r * 16..][..12].iter().copied())
                .collect();
            assert_eq!(block == expected, !poison);
        }
        check_bilinear_12x12(&wide, &wide.clone(), BitDepth::Ten);
        check_bilinear_12x12(&narrow, &narrow.clone(), BitDepth::Eight);
    }

    fn carried_12x12<'a, T: ReconSample>(
        setup: &[(PlaneSlice<'a, T>, SubpelPredictParams)],
        (view, params): (PlaneSlice<'a, T>, SubpelPredictParams),
        poison: bool,
    ) -> Vec<u16> {
        let (mut carry, mut out) = (BilinearOverlapCarry::default(), vec![0; 11 * 16 + 12]);
        for (v, p) in setup {
            subpel_predict_12x12_bilinear_overlap_into_with(
                crate::test_backend(),
                v,
                p,
                &mut out,
                16,
                &mut carry,
            )
            .unwrap();
        }
        if poison {
            carry.columns = [[u16::MAX; 8]; 12];
        }
        out.fill(0x5a5a);
        assert!(
            subpel_predict_12x12_bilinear_overlap_into_with(
                crate::test_backend(),
                &view,
                &params,
                &mut out,
                16,
                &mut carry
            )
            .unwrap()
        );
        (0..12)
            .flat_map(|r| out[r * 16..][..12].iter().copied())
            .collect()
    }

    fn check_bilinear_12x12<T: ReconSample>(samples: &[T], copy: &[T], bd: BitDepth) {
        let pl = |s, st| PlaneSlice::from_published_strided(s, st, 40, 40, 30).unwrap();
        let (view, copied, restrided) = (pl(samples, 48), pl(copy, 48), pl(samples, 47));
        for (hp, vp) in (0..16).flat_map(|h| (0..16).map(move |v| (h, v))) {
            let at = |x: i32, y: i32, (hp, vp): (i32, i32)| SubpelPredictParams {
                interp: InterpolationFilter::Bilinear,
                w: 12,
                h: 12,
                start_x: ((x - 2) << 10) + (hp << 6),
                start_y: ((y - 2) << 10) + (vp << 6),
                step_x: 1024,
                step_y: 1024,
                first_x: (x - 3).max(0),
                first_y: (y - 3).max(0),
                last_x: x + 11,
                last_y: y + 11,
                bit_depth: bd,
            };
            let u = |x, y| at(x, y, (hp, vp));
            let declined = [
                u(-1, 8),
                SubpelPredictParams {
                    last_x: 16,
                    ..u(7, 8)
                },
                u(30, 8),
                u(7, 20),
            ];
            for p in &declined {
                let (mut out, mut carry) = ([0; 11 * 16 + 12], BilinearOverlapCarry::default());
                assert!(
                    !subpel_predict_12x12_bilinear_overlap_into_with(
                        crate::test_backend(),
                        &view,
                        p,
                        &mut out,
                        16,
                        &mut carry
                    )
                    .unwrap()
                );
            }
            let (left, mut kept, right_edge, last_rows, replaced) = (
                vec![(view, u(7, 8))],
                vec![(view, u(7, 8))],
                vec![(view, u(21, 8))],
                vec![(view, u(7, 19))],
                vec![(view, u(7, 8)), (view, u(23, 8))],
            );
            kept.extend(declined.map(|p| (view, p)));
            for (setup, query, reuse) in [
                (&left, (view, u(15, 8)), true),
                (&kept, (view, u(15, 8)), true),
                (&right_edge, (view, u(29, 8)), true),
                (&last_rows, (view, u(15, 19)), true),
                (&left, (view, u(15, 9)), false),
                (&replaced, (view, u(15, 8)), false),
                (&left, (view, u(11, 8)), false),
                (&left, (view, at(15, 8, ((hp + 1) % 16, vp))), false),
                (&left, (view, at(15, 8, (hp, (vp + 1) % 16))), false),
                (&left, (copied, u(15, 8)), false),
                (&left, (restrided, u(15, 8)), false),
            ] {
                let mut exp = vec![0; 144];
                subpel_predict_block_into(&query.0, &query.1, &mut exp).unwrap();
                assert_eq!(carried_12x12(setup, query, false), exp);
                assert_eq!(carried_12x12(setup, query, true) != exp, reuse);
            }
        }
    }
}
