// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use fearless_simd::{Bytes, Simd, SimdBase, SimdWiden, i16x8, u8x16, u16x8};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{Neon, SimdFrom};

/// Output columns 4..12 of the last block that
/// [`subpel_predict_12x12_bilinear_overlap_into_with`] predicted, with the reference
/// and geometry it read them at. Only that function writes it; the held
/// reference borrow keeps those samples unchanged while the carry lives.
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

/// Predicts an unscaled 12x12 bilinear block whose every tap lies inside both
/// the clip bounds and the plane, so no sample is clamped, writing it at
/// `stride` using caller-selected `backend`; returns `Ok(false)` without writing
/// for any other block.
///
/// # Errors
/// Returns [`ReconError::BufferLengthMismatch`] when `output` cannot hold the
/// strided block, or [`ReconError::ArithmeticOverflow`] when its length
/// overflows.
pub fn subpel_predict_12x12_bilinear_overlap_into_with<'a, T: ReconSample>(
    backend: SimdBackend,
    reference: &ReferencePlaneView<'a, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
    carry: &mut BilinearOverlapCarry<'a, T>,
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
            bilinear_12x12_block::<_, T, true>(simd, block, (h_phase, v_phase));
        } else {
            bilinear_12x12_block::<_, T, false>(simd, block, (h_phase, v_phase));
        }
    });
    carry.source = Some((reference.samples, ref_stride, geometry));
    Ok(true)
}

#[inline]
#[expect(clippy::type_complexity)]
fn prepare_12x12_overlap<'a, 'o, T: ReconSample>(
    reference: &ReferencePlaneView<'a, T>,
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
        || x0 + SIZE as i32 > params.last_x.min(reference.width as i32 - 1)
        || y0 + SIZE as i32 > params.last_y.min(reference.readable_rows as i32 - 1)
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
    let ref_stride = reference.stride;
    let origin = y0 * ref_stride + x0;
    let Some(window) = reference
        .samples
        .get(origin..origin + SIZE * ref_stride + SIZE + 1)
    else {
        return Ok(None);
    };
    let reuse = carry
        .source
        .is_some_and(|(samples, carry_stride, [x, y, h, v])| {
            samples.as_ptr() == reference.samples.as_ptr()
                && carry_stride == ref_stride
                && [x + 8, y, h, v] == geometry
        });
    Ok(Some((window, output, geometry, ref_stride, reuse)))
}

/// A source window and its stride, an output and its stride, and the carry
/// columns.
pub(super) type Block12x12<'s, T> = (&'s [T], usize, &'s mut [u16], usize, &'s mut [[u16; 8]; 12]);

/// Filters a 12x12 bilinear block whose 13x13 source window holds every tap
/// unclamped into the strided output, keeping columns 4..12 in the carry
/// columns. With `REUSE`, carried columns 8..12 become columns 0..4.
#[expect(clippy::inline_always, reason = "measured TIP predictor hot path")]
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

/// `Round2(top * (16 - v) + bottom * v, 8)` of two horizontal bilinear rows
/// of `T` samples, in 16-bit lanes. A row of 8-bit samples is at most
/// `16 * 255`, so the sum and its rounding bias stay below `2^16`. A row of
/// 10-bit samples is at most `16 * 1023`: the sum is `16 * top + v * d` for
/// `d = bottom - top`, and `Floor(v * d / 16)` from the two parts of `d`
/// keeps every term inside `i16`; NEON takes that floor in one `sqdmulh`.
#[doc(hidden)]
#[expect(clippy::inline_always, reason = "a lane step of bilinear row loops")]
#[inline(always)]
pub fn bilinear_blend_rows<S: Simd, T: ReconSample>(
    top: u16x8<S>,
    bottom: u16x8<S>,
    v: u16,
) -> u16x8<S> {
    if u8::try_from(T::MAX_VALUE).is_ok() {
        return (top * (16 - v) + bottom * v + 128) >> 8;
    }
    const { assert!(16 * BitDepth::Ten.max_sample() as i32 <= i16::MAX as i32 / 2) };
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = top.simd.level().as_neon() {
        let blended = neon_blend_rows(neon, top.to_array(), bottom.to_array(), v);
        return u16x8::load_array(top.simd, blended);
    }
    let (top, bottom, v) = (
        top.bitcast::<i16x8<S>>(),
        bottom.bitcast::<i16x8<S>>(),
        v as i16,
    );
    let delta = bottom - top;
    let scaled = (delta >> 4) * v + (((delta & 15) * v) >> 4);
    ((top + scaled + 8) >> 4).bitcast()
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    /// [`bilinear_blend_rows`] of 10-bit rows: `sqdmulh` of `d` and `v << 11`
    /// is `Floor(v * d / 16)`, exact and unsaturated for `|d| < 2^14`.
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

/// Eight samples from `col` as `u16` lanes.
#[expect(clippy::inline_always, reason = "measured TIP predictor hot path")]
#[inline(always)]
fn sample_lanes<S: Simd, T: ReconSample>(simd: S, line: &[T], col: usize) -> u16x8<S> {
    if let Some(lanes) = T::u16_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        return u16x8::load_array_ref(simd, lanes);
    }
    if let Some(bytes) = T::u8_slice(line).and_then(|line| line.get(col..)?.first_chunk::<8>()) {
        let bytes: [u8; 16] = core::array::from_fn(|lane| bytes.get(lane).copied().unwrap_or(0));
        return u8x16::load_array(simd, bytes).widen().0;
    }
    u16x8::from_fn(simd, |lane| {
        line.get(col + lane).map_or(0, |sample| sample.to_u16())
    })
}

/// Runs the rows of [`bilinear_12x12_block`] in one pass: `horizontal`
/// filters eight columns of one source line and `vertical` blends two such
/// results.
#[expect(clippy::inline_always, reason = "measured TIP predictor hot path")]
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
            let mut random = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % (u32::from(max_row) + 1)) as u16
            };
            let tops: Vec<u16> = rows
                .iter()
                .copied()
                .chain((0..64).map(|_| random()))
                .collect();
            for v in 0..16u16 {
                for (index, &top) in tops.iter().enumerate() {
                    let bottom: [u16; 8] = if index < rows.len() {
                        core::array::from_fn(|lane| {
                            let mixed = rows[(lane + usize::from(v)) % rows.len()] & 15;
                            (rows[lane] ^ mixed).min(max_row)
                        })
                    } else {
                        core::array::from_fn(|_| random())
                    };
                    let blended = bilinear_blend_rows::<_, T>(
                        u16x8::splat(simd, top),
                        u16x8::load_array(simd, bottom),
                        v,
                    );
                    let expected = bottom.map(|bottom| {
                        let sum =
                            u32::from(top) * u32::from(16 - v) + u32::from(bottom) * u32::from(v);
                        ((sum + 128) >> 8) as u16
                    });
                    assert_eq!(blended.to_array(), expected, "v {v} top {top}");
                }
            }
        }
        splot_core::with_simd!(crate::test_backend(), simd => {
            check::<_, u8>(simd, 16 * 255);
            check::<_, u16>(simd, 16 * 1023);
        });
    }

    #[test]
    fn bilinear_12x12_overlap_matches_the_block_prediction() {
        let (ref_w, ref_h) = (48usize, 40usize);
        let wide = (0..ref_w * ref_h)
            .map(|index| ((index * 37 + index / ref_w * 19) % 1024) as u16)
            .collect::<Vec<u16>>();
        let narrow = wide
            .iter()
            .map(|&sample| (sample >> 2) as u8)
            .collect::<Vec<u8>>();
        check_bilinear_12x12(&wide, &wide.clone(), BitDepth::Ten);
        check_bilinear_12x12(&narrow, &narrow.clone(), BitDepth::Eight);
    }

    /// An overflowing stride or a short output fails without changing the
    /// carry, so the next unit still takes the carried columns: unchanged,
    /// they match the block prediction; poisoned, they do not.
    #[test]
    fn bilinear_12x12_overlap_errors_keep_the_carry() {
        let samples = (0..48 * 40)
            .map(|index| (index * 37 % 256) as u16)
            .collect::<Vec<u16>>();
        let view = ReferencePlaneView::new(&samples, 48, 40).unwrap();
        let unit = |x: i32| SubpelPredictParams {
            start_x: (x << SCALE_SUBPEL_BITS) + (5 << 6),
            start_y: (8 << SCALE_SUBPEL_BITS) + (9 << 6),
            ..full_pel_params(InterpolationFilter::Bilinear, 12, 12, x, 8, 48, 40)
        };
        let mut expected = vec![0; 12 * 12];
        subpel_predict_block_into(&view, &unit(16), &mut expected).unwrap();
        let backend = crate::test_backend();
        for poison in [false, true] {
            let (mut output, mut carry) = (vec![0; 11 * 16 + 12], BilinearOverlapCarry::default());
            assert!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(8),
                    &mut output,
                    16,
                    &mut carry,
                )
                .unwrap()
            );
            let overflow = subpel_predict_12x12_bilinear_overlap_into_with(
                backend,
                &view,
                &unit(16),
                &mut output,
                usize::MAX / 11 + 1,
                &mut carry,
            );
            assert!(matches!(
                overflow,
                Err(ReconError::ArithmeticOverflow { .. })
            ));
            let short = subpel_predict_12x12_bilinear_overlap_into_with(
                backend,
                &view,
                &unit(16),
                &mut output[1..],
                16,
                &mut carry,
            );
            assert!(matches!(
                short,
                Err(ReconError::BufferLengthMismatch { .. })
            ));
            if poison {
                carry.columns = [[u16::MAX; 8]; 12];
            }
            output.fill(0x5a5a);
            assert!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    &view,
                    &unit(16),
                    &mut output,
                    16,
                    &mut carry,
                )
                .unwrap()
            );
            let block = (0..12)
                .flat_map(|row| output[row * 16..][..12].iter().copied())
                .collect::<Vec<u16>>();
            assert_eq!(block == expected, !poison);
        }
    }

    /// Predicts `query` into a garbage buffer with a carry that first predicted
    /// `setup`, returning its 12x12 block. `poison` overwrites the carried columns
    /// before `query`, so a block that took them differs from the prediction.
    fn carried_12x12<'a, T: ReconSample>(
        setup: &[(ReferencePlaneView<'a, T>, SubpelPredictParams)],
        (view, params): (ReferencePlaneView<'a, T>, SubpelPredictParams),
        poison: bool,
    ) -> Vec<u16> {
        let stride = 16;
        let mut carry = BilinearOverlapCarry::default();
        let mut output = vec![0; 11 * stride + 12];
        for (view, params) in setup {
            subpel_predict_12x12_bilinear_overlap_into_with(
                crate::test_backend(),
                view,
                params,
                &mut output,
                stride,
                &mut carry,
            )
            .unwrap();
        }
        if poison {
            carry.columns = [[u16::MAX; 8]; 12];
        }
        output.fill(0x5a5a);
        let predicted = subpel_predict_12x12_bilinear_overlap_into_with(
            crate::test_backend(),
            &view,
            &params,
            &mut output,
            stride,
            &mut carry,
        );
        assert!(predicted.unwrap(), "{params:?}");
        (0..12)
            .flat_map(|row| output[row * stride..][..12].iter().copied())
            .collect()
    }

    /// For every phase pair, predicts the 12x12 centres of TIP-like units at
    /// `(x, y)` (bounds `x - 3..=x + 11`) after other units. Each matches the
    /// block prediction whatever the output held before, and takes the carried
    /// columns only when the last predicted unit lies eight samples left in the
    /// same plane, stride, row and phases; declined units keep the carry. A
    /// unit clamped at the left plane edge, a clipped unit and units one sample
    /// past the right plane edge or the last readable row are declined.
    fn check_bilinear_12x12<T: ReconSample>(samples: &[T], copy: &[T], bit_depth: BitDepth) {
        let plane = |samples, stride| {
            ReferencePlaneView::from_published_strided(samples, stride, 40, 40, 30).unwrap()
        };
        let (view, copied, restrided) = (plane(samples, 48), plane(copy, 48), plane(samples, 47));
        let (width, rows) = (view.width as i32, view.readable_rows as i32);
        for (h_phase, v_phase) in (0..16).flat_map(|h| (0..16).map(move |v| (h, v))) {
            let at = |x: i32, y: i32, (h_phase, v_phase): (i32, i32)| SubpelPredictParams {
                interp: InterpolationFilter::Bilinear,
                w: 12,
                h: 12,
                start_x: ((x - 2) << SCALE_SUBPEL_BITS) + (h_phase << 6),
                start_y: ((y - 2) << SCALE_SUBPEL_BITS) + (v_phase << 6),
                step_x: 1 << SCALE_SUBPEL_BITS,
                step_y: 1 << SCALE_SUBPEL_BITS,
                first_x: (x - 3).max(0),
                first_y: (y - 3).max(0),
                last_x: x + 11,
                last_y: y + 11,
                bit_depth,
            };
            let unit = |x, y| at(x, y, (h_phase, v_phase));
            let clipped = SubpelPredictParams {
                last_x: 5 + 11,
                ..unit(7, 8)
            };
            let declined = [
                unit(-1, 8),
                clipped,
                unit(width - 10, 8),
                unit(7, rows - 10),
            ];
            for params in &declined {
                let (mut output, mut carry) = ([0; 11 * 16 + 12], BilinearOverlapCarry::default());
                let predicted = subpel_predict_12x12_bilinear_overlap_into_with(
                    crate::test_backend(),
                    &view,
                    params,
                    &mut output,
                    16,
                    &mut carry,
                );
                assert!(!predicted.unwrap(), "{params:?}");
            }
            let left = vec![(view, unit(7, 8))];
            let mut kept = left.clone();
            kept.extend(declined.map(|params| (view, params)));
            let right_edge = vec![(view, unit(width - 19, 8))];
            let last_rows = vec![(view, unit(7, rows - 11))];
            let replaced = vec![(view, unit(7, 8)), (view, unit(23, 8))];
            let other_h = at(15, 8, ((h_phase + 1) % 16, v_phase));
            let other_v = at(15, 8, (h_phase, (v_phase + 1) % 16));
            let cases = [
                (&left, (view, unit(15, 8)), true),
                (&kept, (view, unit(15, 8)), true),
                (&right_edge, (view, unit(width - 11, 8)), true),
                (&last_rows, (view, unit(15, rows - 11)), true),
                (&left, (view, unit(15, 9)), false),
                (&replaced, (view, unit(15, 8)), false),
                (&left, (view, unit(11, 8)), false),
                (&left, (view, other_h), false),
                (&left, (view, other_v), false),
                (&left, (copied, unit(15, 8)), false),
                (&left, (restrided, unit(15, 8)), false),
            ];
            for (setup, query, reuse) in cases {
                let mut expected = vec![0; 12 * 12];
                subpel_predict_block_into(&query.0, &query.1, &mut expected).unwrap();
                let predicted = carried_12x12(setup, query, false);
                assert_eq!(predicted, expected, "{:?}", query.1);
                let poisoned = carried_12x12(setup, query, true);
                assert_eq!(poisoned != expected, reuse, "{:?}", query.1);
            }
        }
    }
}
