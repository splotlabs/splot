// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Basic/PAETH intra prediction primitive.

use fearless_simd::{Bytes as _, Select as _, Simd, SimdBase, i16x16, u64x4};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{i16x32, u16x32};
use splot_core::simd::SimdBackend;

use crate::KernelSelection;
use crate::intra_dc_math::{
    IntraLaneSample, validate_intra_edge_samples, validate_output_shape, validate_sample_type,
};
use crate::{BitDepth, IntraRectBlockSize, ReconError, ReconSample, Result};

/// Caller-provided prepared edge samples for AV2 §7.13.2.2 basic prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraPaethEdges<'a, T: ReconSample> {
    left: &'a [T],
    above: &'a [T],
    top_left: T,
}

impl<'a, T: ReconSample> IntraPaethEdges<'a, T> {
    /// Creates a prepared PAETH edge set.
    pub const fn new(left: &'a [T], above: &'a [T], top_left: T) -> Self {
        Self {
            left,
            above,
            top_left,
        }
    }

    /// Returns prepared left edge samples.
    pub const fn left_samples(self) -> &'a [T] {
        self.left
    }

    /// Returns prepared above edge samples.
    pub const fn above_samples(self) -> &'a [T] {
        self.above
    }
}

#[inline]
pub(crate) fn paeth_kernel(kernels: KernelSelection, size: IntraRectBlockSize) -> KernelSelection {
    if size.width() >= 32 {
        kernels
    } else {
        KernelSelection::default()
    }
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn run_paeth<O: IntraLaneSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    size: IntraRectBlockSize,
    left: &[O],
    above: &[O],
    top_left: u16,
    output: &mut [O],
    stride_samples: usize,
) {
    let selection = paeth_kernel(kernels, size);
    #[cfg(target_arch = "x86_64")]
    if let Some(wide) = selection.wide() {
        return O::wide_paeth(wide)(size, (left, above, top_left), output, stride_samples);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = selection;
    splot_core::with_simd!(backend, simd => {
        paeth_rows(
            simd,
            size,
            left,
            above,
            top_left,
            output,
            stride_samples,
        );
    });
}

/// Writes rectangular AV2 §7.13.2.2 basic/PAETH prediction into caller storage using caller-selected `backend` and `kernels`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_paeth_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraPaethEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    macro_rules! dispatch {
        ($slice:ident, $slice_mut:ident, $tl:expr) => {
            if let (Some(left), Some(above), Some(output)) = (
                T::$slice(edges.left),
                T::$slice(edges.above),
                T::$slice_mut(&mut *output),
            ) {
                run_paeth(
                    backend,
                    kernels,
                    size,
                    left,
                    above,
                    $tl,
                    output,
                    stride_samples,
                );
                return Ok(());
            }
        };
    }
    validate_sample_type::<T>(bit_depth)?;
    validate_intra_edge_samples(edges.left, size.height(), bit_depth)?;
    validate_intra_edge_samples(edges.above, size.width(), bit_depth)?;
    validate_intra_edge_samples(core::slice::from_ref(&edges.top_left), 1, bit_depth)?;
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "PAETH intra prediction output buffer length",
    )?;
    let tl = edges.top_left.to_u16();
    dispatch!(u16_slice, u16_slice_mut, tl);
    dispatch!(u8_slice, u8_slice_mut, tl);
    Err(ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth,
    })
}

#[inline]
fn paeth_rows<S: Simd, O: IntraLaneSample>(
    simd: S,
    size: IntraRectBlockSize,
    left: &[O],
    above: &[O],
    top_left: u16,
    output: &mut [O],
    stride_samples: usize,
) {
    let (width, height) = (size.width(), size.height());
    let top_left = i16x16::splat(simd, top_left as i16);
    let lane = |value: O| value.to_u16() as i16;
    if width < 16 {
        let log2_width = u32::from(size.log2_width());
        let quads = |words: [u64; 4]| u64x4::load_array(simd, words).bitcast::<i16x16<S>>();
        let above = quads(core::array::from_fn(|quad| {
            (0..4).rev().fold(0, |bits, j| {
                bits << 16 | u64::from(above[(4 * quad + j) & (width - 1)].to_u16())
            })
        }));
        let rows = 16 >> log2_width;
        for row in (0..height).step_by(rows) {
            let left = quads(core::array::from_fn(|quad| {
                u64::from(left[row + ((4 * quad) >> log2_width)].to_u16()) * 0x0001_0001_0001_0001
            }));
            let mut values = [O::default(); 16];
            O::store16(
                simd,
                paeth_lanes(above, left, top_left).bitcast(),
                &mut values,
            );
            for (r, samples) in values.chunks_exact(width).enumerate() {
                let start = (row + r) * stride_samples;
                output[start..start + width].copy_from_slice(samples); // splot-copy-ok: publish one PAETH row
            }
        }
        return;
    }
    for (row, &left) in left.iter().take(height).enumerate() {
        let left = i16x16::splat(simd, lane(left));
        let target = &mut output[row * stride_samples..row * stride_samples + width];
        for (target, above) in target
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(above.as_chunks::<16>().0)
        {
            let above = O::load16(simd, above).bitcast::<i16x16<S>>();
            O::store16(simd, paeth_lanes(above, left, top_left).bitcast(), target);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn paeth_rows_wide<S: Simd, O: IntraLaneSample>(
    simd: S,
    size: IntraRectBlockSize,
    (left, above, top_left): (&[O], &[O], u16),
    output: &mut [O],
    stride_samples: usize,
) {
    let (width, height) = (size.width(), size.height());
    debug_assert!(width <= 64);
    let top_left = i16x32::splat(simd, top_left as i16);
    let mut columns = [(top_left, top_left, top_left); 2];
    for (column, above) in columns.iter_mut().zip(above.as_chunks::<32>().0) {
        let above = above.map(ReconSample::to_u16);
        let above = u16x32::load_array_ref(simd, &above).bitcast::<i16x32<S>>();
        *column = (above, (above - top_left).abs(), above - top_left - top_left);
    }
    for (row, &left) in left.iter().take(height).enumerate() {
        let left = i16x32::splat(simd, left.to_u16() as i16);
        let p_top = (left - top_left).abs();
        let target = &mut output[row * stride_samples..row * stride_samples + width];
        for (target, &(above, p_left, base)) in
            target.as_chunks_mut::<32>().0.iter_mut().zip(&columns)
        {
            let p_top_left = (base + left).abs();
            let take_left = p_left.simd_le(p_top) & p_left.simd_le(p_top_left);
            let take_top = p_top.simd_le(p_top_left);
            let value = take_left.select(left, take_top.select(above, top_left));
            let (low, high) = simd.split_u16x32(value.bitcast());
            O::store32(simd, low, high, target);
        }
    }
}

#[inline]
fn paeth_lanes<S: Simd>(above: i16x16<S>, left: i16x16<S>, top_left: i16x16<S>) -> i16x16<S> {
    let p_left = (above - top_left).abs();
    let p_top = (left - top_left).abs();
    let p_top_left = (above + left - top_left - top_left).abs();
    let take_left = p_left.simd_le(p_top) & p_left.simd_le(p_top_left);
    let take_top = p_top.simd_le(p_top_left);
    take_left.select(left, take_top.select(above, top_left))
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "intra_basic_wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};

    pub(super) fn predict_paeth_sample<T: ReconSample>(lt: T, ab: T, tl: T) -> T {
        let [lv, av, tlv] = [lt, ab, tl].map(|sv| i32::from(sv.to_u16()));
        let base = av + lv - tlv;
        let (pl, pt, ptl) = (base.abs_diff(lv), base.abs_diff(av), base.abs_diff(tlv));
        if pl <= pt && pl <= ptl {
            lt
        } else if pt <= ptl {
            ab
        } else {
            tl
        }
    }

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    fn run<T: ReconSample>(
        bd: BitDepth,
        sz: IntraRectBlockSize,
        (lt, ab, tl): (&[T], &[T], T),
        out: &mut [T],
        st: usize,
    ) -> Result<()> {
        predict_intra_paeth_rect_into_with(
            crate::test_backend(),
            KernelSelection::default(),
            bd,
            sz,
            IntraPaethEdges::new(lt, ab, tl),
            out,
            st,
        )
    }

    fn fill(lt: [u8; 8], ab: [u8; 4], tl: u8, exp: u8) {
        let mut out = [99u8; 48];
        run(B8, rs(2, 3), (&lt, &ab, tl), &mut out, 6).unwrap();
        assert!(
            out.chunks_exact(6)
                .all(|row| row == [exp, exp, exp, exp, 99, 99])
        );
    }

    #[test]
    fn paeth_prediction_selects_left_candidate() {
        fill([30; 8], [12; 4], 10, 30);
    }
    #[test]
    fn paeth_prediction_selects_above_candidate() {
        fill([12; 8], [30; 4], 10, 30);
    }
    #[test]
    fn paeth_prediction_selects_top_left_candidate() {
        fill([0; 8], [20; 4], 10, 10);
    }
    #[test]
    fn paeth_prediction_tie_order_is_left_then_above() {
        assert_eq!(
            (
                predict_paeth_sample(10u8, 25, 20),
                predict_paeth_sample(25u8, 10, 20)
            ),
            (10, 10)
        );
    }
    #[test]
    fn paeth_prediction_validates_edge_lengths_by_dimension() {
        let mut out = [0u8; 32];
        assert!(run(B8, rs(2, 3), (&[1; 4], &[1; 4], 1), &mut out, 4).is_err());
        assert!(run(B8, rs(2, 3), (&[1; 8], &[1; 8], 1), &mut out, 4).is_err());
    }
    #[test]
    fn paeth_prediction_validates_edge_samples_against_bit_depth() {
        let mut out = [7u16; 32];
        assert!(
            run(B8, rs(2, 3), (&[1; 8], &[1, 2, 256, 4], 1), &mut out, 4).is_err()
                && out == [7; 32]
        );
        assert!(run(B8, rs(2, 3), (&[1; 8], &[1; 4], 256), &mut out, 4).is_err());
    }
    #[test]
    fn paeth_prediction_validates_sample_type_against_bit_depth() {
        assert!(matches!(
            run(B10, rs(2, 3), (&[1u8; 8], &[1; 4], 1), &mut [0; 32], 4),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
    }
    #[test]
    fn paeth_prediction_validates_output_stride_and_length() {
        let mut out = [0u8; 31];
        assert!(matches!(
            run(B8, rs(2, 3), (&[1; 8], &[1; 4], 1), &mut out, 3),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            run(B8, rs(2, 3), (&[1; 8], &[1; 4], 1), &mut out, 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
    #[test]
    fn paeth_prediction_rejects_overflowing_output_shape() {
        assert!(matches!(
            run(B8, rs(2, 3), (&[1u8; 8], &[1; 4], 1), &mut [], usize::MAX),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn paeth_lanes_match_the_per_sample_choice() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for bd in [B8, B10] {
            let max = bd.max_sample();
            for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 4), (5, 4), (6, 6)] {
                let (sz, st) = (rs(lw, lh), (1usize << lw) + 3);
                for pat in 0..4u8 {
                    let mut mk = |len: usize, sh: usize| -> Vec<u16> {
                        (0..len)
                            .map(|i| match pat {
                                0 => 0,
                                1 => max,
                                2 => max * u16::from((i + sh) % 2 == 1),
                                _ => {
                                    state ^= state << 13;
                                    state ^= state >> 7;
                                    state ^= state << 17;
                                    (state % (u64::from(max) + 1)) as u16
                                }
                            })
                            .collect()
                    };
                    let (lt, ab, tl) = (mk(sz.height(), 0), mk(sz.width(), 1), mk(1, 0)[0]);
                    let mut w16 = vec![7u16; st * sz.height()];
                    run(bd, sz, (&lt, &ab, tl), &mut w16, st).unwrap();
                    for (i, &got) in w16.iter().enumerate() {
                        let (row, col) = (i / st, i % st);
                        assert_eq!(
                            got,
                            if col < sz.width() {
                                predict_paeth_sample(lt[row], ab[col], tl)
                            } else {
                                7
                            }
                        );
                    }
                    if bd == B8 {
                        let nar = |vs: &[u16]| vs.iter().map(|&sv| sv as u8).collect::<Vec<_>>();
                        let (l8, a8, mut o8) = (nar(&lt), nar(&ab), vec![7u8; w16.len()]);
                        run(bd, sz, (&l8, &a8, tl as u8), &mut o8, st).unwrap();
                        assert_eq!(o8, nar(&w16));
                    }
                }
            }
        }
    }
}
