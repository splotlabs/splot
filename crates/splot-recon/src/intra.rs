// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! DC, palette and prediction-average intra primitives.

use crate::KernelSelection;
use crate::error::len_err;
use crate::intra_dc_math::IntraLaneSample;
use crate::intra_dc_math::{
    fill_dc_rect_into, predict_intra_dc_rect_value_from_sums, validate_dc_edge,
    validate_sample_type,
};
#[cfg(target_arch = "x86_64")]
use crate::wide_kernels::{PaletteFn, WideKernels};
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Bytes as _, Simd, SimdBase, u8x16, u16x8, u16x16};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{SimdCombine as _, u8x64};
use splot_core::simd::SimdBackend;

const MIN_RECT_BLOCK_LOG2: u8 = 2;
const MAX_RECT_BLOCK_LOG2: u8 = 6;

/// Rectangular transform-block size supported by intra prediction.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IntraRectBlockSize {
    log2_width: u8,
    log2_height: u8,
}

impl IntraRectBlockSize {
    /// Creates a rectangular block size from AV2 transform-size log2 dimensions.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub const fn new(log2_width: u8, log2_height: u8) -> Result<Self> {
        if log2_width < MIN_RECT_BLOCK_LOG2
            || log2_width > MAX_RECT_BLOCK_LOG2
            || log2_height < MIN_RECT_BLOCK_LOG2
            || log2_height > MAX_RECT_BLOCK_LOG2
        {
            return Err(ReconError::InvalidParameter {
                context: "intra block log2 size outside 2..=6",
            });
        }
        Ok(Self {
            log2_width,
            log2_height,
        })
    }

    crate::pub_getters! {
        "Returns `log2(width)`." const fn log2_width(self) -> u8 => self.log2_width;
        "Returns `log2(height)`." const fn log2_height(self) -> u8 => self.log2_height;
        "Returns the block width in samples." const fn width(self) -> usize => 1usize << self.log2_width;
        "Returns the block height in samples." const fn height(self) -> usize => 1usize << self.log2_height;
        "Returns the number of samples in the rectangular block." const fn sample_count(self) -> usize => 1usize << (self.log2_width + self.log2_height);
    }
}

/// Caller-provided edge samples for DC intra prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDcEdges<'a, T: ReconSample> {
    left: Option<&'a [T]>,
    above: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraDcEdges<'a, T> {
    crate::pub_getters! {
        "Creates an edge set from optional left and above edge samples."
        const fn new(left: Option<&'a [T]>, above: Option<&'a [T]>) -> Self => Self { left, above };
        "Creates an edge set with no available neighboring samples."
        const fn none() -> Self => Self::new(None, None);
        "Creates an edge set with only left samples available."
        const fn left(left: &'a [T]) -> Self => Self::new(Some(left), None);
        "Creates an edge set with only above samples available."
        const fn above(above: &'a [T]) -> Self => Self::new(None, Some(above));
        "Creates an edge set with both left and above samples available."
        const fn both(left: &'a [T], above: &'a [T]) -> Self => Self::new(Some(left), Some(above));
        "Returns left edge samples when available."
        const fn left_samples(self) -> Option<&'a [T]> => self.left;
        "Returns above edge samples when available."
        const fn above_samples(self) -> Option<&'a [T]> => self.above;
    }
}

/// Computes the constant sample value for rectangular AV2 §7.13.2.10 DC prediction.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_rect_value<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let left_sum = validate_dc_edge(edges.left, size.height(), bit_depth)?;
    let above_sum = validate_dc_edge(edges.above, size.width(), bit_depth)?;

    predict_intra_dc_rect_value_from_sums(bit_depth, size, left_sum, above_sum)
}

/// Writes rectangular AV2 §7.13.2.10 DC prediction into caller-owned storage.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    fill_dc_rect_into(size, output, stride_samples, || {
        predict_intra_dc_rect_value(bit_depth, size, edges)
    })
}

#[inline]
pub(crate) fn palette_kernel(kernels: KernelSelection, len: usize) -> KernelSelection {
    if len > 128 && len.is_multiple_of(64) {
        kernels
    } else {
        KernelSelection::default()
    }
}

#[inline]
fn run_palette<P: PaletteSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [P],
) -> u8 {
    let selection = palette_kernel(kernels, map.len());
    #[cfg(target_arch = "x86_64")]
    if let Some(wide) = selection.wide() {
        return P::wide_palette(wide)(low, high, map, output);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = selection;
    splot_core::with_simd!(backend, simd => palette_lanes(simd, low, high, map, output))
}

/// Writes the § 7.11.4 palette prediction `output`i` = colors[map`i`]` using caller-selected `backend` and `kernels`, returning the largest color index.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_palette_into_with<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    colors: &[u16; 8],
    map: &[u8],
    output: &mut [T],
) -> Result<u8> {
    if map.len() != output.len() || !map.len().is_multiple_of(16) {
        return Err(len_err(output.len().next_multiple_of(16), map.len()));
    }
    let byte = |shift: u32| -> [u8; 16] {
        core::array::from_fn(|i| colors.get(i).map_or(0, |&color| (color >> shift) as u8))
    };
    let (low, high) = (byte(0), byte(8));
    if let Some(output) = T::u8_slice_mut(output) {
        return Ok(run_palette(backend, kernels, low, None, map, output));
    }
    if let Some(output) = T::u16_slice_mut(output) {
        return Ok(run_palette(backend, kernels, low, Some(high), map, output));
    }
    Err(ReconError::SampleValueUnsupportedStorage {
        sample_type: T::TYPE_NAME,
        value: 0,
        max: 0,
    })
}

pub(crate) trait PaletteSample: Sized {
    fn store<S: Simd>(simd: S, low: u8x16<S>, high: Option<u8x16<S>>, out: &mut [Self; 16]);
    #[cfg(target_arch = "x86_64")]
    fn store64<S: Simd>(simd: S, low: u8x64<S>, high: Option<u8x64<S>>, out: &mut [Self; 64]);
    #[cfg(target_arch = "x86_64")]
    fn wide_palette(kernels: &WideKernels) -> PaletteFn<Self>;
}

impl PaletteSample for u8 {
    #[inline]
    fn store<S: Simd>(_simd: S, low: u8x16<S>, _high: Option<u8x16<S>>, out: &mut [u8; 16]) {
        low.store_slice(out);
    }

    #[inline]
    #[cfg(target_arch = "x86_64")]
    fn store64<S: Simd>(_simd: S, low: u8x64<S>, _high: Option<u8x64<S>>, out: &mut [u8; 64]) {
        low.store_slice(out);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn wide_palette(kernels: &WideKernels) -> PaletteFn<Self> {
        kernels.palette_u8
    }
}

impl PaletteSample for u16 {
    #[inline]
    fn store<S: Simd>(simd: S, low: u8x16<S>, high: Option<u8x16<S>>, out: &mut [u16; 16]) {
        let high = high.unwrap_or(u8x16::splat(simd, 0));
        let lo: [u16; 8] = simd.zip_low_u8x16(low, high).bitcast::<u16x8<S>>().into();
        let hi: [u16; 8] = simd.zip_high_u8x16(low, high).bitcast::<u16x8<S>>().into();
        out[..8].copy_from_slice(&lo); // splot-copy-ok: publish eight palette lanes
        out[8..].copy_from_slice(&hi); // splot-copy-ok: publish eight palette lanes
    }

    #[inline]
    #[cfg(target_arch = "x86_64")]
    fn store64<S: Simd>(simd: S, low: u8x64<S>, high: Option<u8x64<S>>, out: &mut [u16; 64]) {
        let high = high.unwrap_or(u8x64::splat(simd, 0));
        let (low0, low1) = simd.widen_u8x64(low);
        let (high0, high1) = simd.widen_u8x64(high);
        let (first, second) = out.split_at_mut(32);
        (low0 | (high0 << 8)).store_slice(first);
        (low1 | (high1 << 8)).store_slice(second);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn wide_palette(kernels: &WideKernels) -> PaletteFn<Self> {
        kernels.palette_u16
    }
}

#[inline]
fn palette_lanes<S: Simd, P: PaletteSample>(
    simd: S,
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [P],
) -> u8 {
    let low = u8x16::from_slice(simd, &low);
    let high = high.map(|high| u8x16::from_slice(simd, &high));
    let mut max = u8x16::splat(simd, 0);
    for (indices, out) in map
        .as_chunks::<16>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<16>().0)
    {
        let indices = u8x16::from_slice(simd, indices);
        max = max.max(indices);
        P::store(
            simd,
            simd.swizzle_dyn_u8x16(low, indices),
            high.map(|high| simd.swizzle_dyn_u8x16(high, indices)),
            out,
        );
    }
    simd.reduce_max_u8x16(max)
}

#[cfg(target_arch = "x86_64")]
#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn palette_lanes_wide<S: Simd, P: PaletteSample>(
    simd: S,
    low: [u8; 16],
    high: Option<[u8; 16]>,
    map: &[u8],
    output: &mut [P],
) -> u8 {
    let table = |bytes: [u8; 16]| {
        let quarter = u8x16::from_slice(simd, &bytes);
        let half = quarter.combine(quarter);
        half.combine(half)
    };
    let low = table(low);
    let high = high.map(table);
    let mut max = u8x64::splat(simd, 0);
    for (indices, out) in map
        .as_chunks::<64>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<64>().0)
    {
        let indices = u8x64::load_array_ref(simd, indices);
        max = max.max(indices);
        P::store64(
            simd,
            simd.swizzle_dyn_within_blocks_u8x64(low, indices),
            high.map(|high| simd.swizzle_dyn_within_blocks_u8x64(high, indices)),
            out,
        );
    }
    simd.reduce_max_u8x64(max)
}

/// Replaces `size` in strided `primary` with `(primary + secondary + 1) >> 1` using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn average_intra_predictions_strided_with<T: ReconSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    primary: &mut [T],
    primary_stride: usize,
    secondary: &[T],
) -> Result<()> {
    let required = crate::intra_dc_math::validate_output_shape(
        size,
        primary.len(),
        primary_stride,
        "intra prediction primary buffer length",
    )?;
    let (width, count) = (size.width(), size.sample_count());
    if secondary.len() != count {
        return Err(len_err(count, secondary.len()));
    }
    if primary_stride == width {
        return average_intra_predictions_with(backend, &mut primary[..count], secondary);
    }
    let primary = &mut primary[..required];
    if let (Some(p), Some(s)) = (T::u8_slice_mut(primary), T::u8_slice(secondary)) {
        splot_core::with_simd!(backend, simd => for_each_strided_16(simd, width, p, primary_stride, s, |_, _, a, b| (a + b + 1) >> 1));
    } else if let (Some(p), Some(s)) = (T::u16_slice_mut(primary), T::u16_slice(secondary)) {
        splot_core::with_simd!(backend, simd => for_each_strided_16(simd, width, p, primary_stride, s, |_, _, a, b| (a + b + 1) >> 1));
    }
    Ok(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn for_each_strided_16<S: Simd, P: IntraLaneSample>(
    simd: S,
    width: usize,
    primary: &mut [P],
    primary_stride: usize,
    secondary: &[P],
    mut f: impl FnMut(usize, usize, u16x16<S>, u16x16<S>) -> u16x16<S>,
) {
    if width >= 16 {
        for (row, (prow, srow)) in primary
            .chunks_mut(primary_stride)
            .zip(secondary.chunks_exact(width))
            .enumerate()
        {
            for (col_idx, (t, s)) in prow[..width]
                .as_chunks_mut::<16>()
                .0
                .iter_mut()
                .zip(srow.as_chunks::<16>().0)
                .enumerate()
            {
                let out = f(row, col_idx * 16, P::load16(simd, t), P::load16(simd, s));
                P::store16(simd, out, t);
            }
        }
        return;
    }
    let mut prows = primary.chunks_mut(primary_stride);
    if width == 8 {
        for (pair_idx, s) in secondary.as_chunks::<16>().0.iter().enumerate() {
            if let (Some(r0), Some(r1)) = (prows.next(), prows.next())
                && let (Some(c0), Some(c1)) = (r0.first_chunk_mut::<8>(), r1.first_chunk_mut::<8>())
            {
                let a = simd.combine_u16x8(P::load8(simd, c0), P::load8(simd, c1));
                let (o0, o1) = simd.split_u16x16(f(pair_idx * 2, 0, a, P::load16(simd, s)));
                P::store8(simd, o0, c0);
                P::store8(simd, o1, c1);
            }
        }
        return;
    }
    let mut packed = [P::from_lane(0); 16];
    for (quad_idx, s) in secondary.as_chunks::<16>().0.iter().enumerate() {
        if let [Some(r0), Some(r1), Some(r2), Some(r3)] =
            [prows.next(), prows.next(), prows.next(), prows.next()]
            && let [Some(c0), Some(c1), Some(c2), Some(c3)] =
                [r0, r1, r2, r3].map(|r| r.first_chunk_mut::<4>())
            && let Some(dst) = packed.as_chunks_mut::<4>().0.first_chunk_mut::<4>()
        {
            *dst = [*c0, *c1, *c2, *c3];
            let out = f(
                quad_idx * 4,
                0,
                P::load16(simd, &packed),
                P::load16(simd, s),
            );
            P::store16(simd, out, &mut packed);
            let src = packed.as_chunks::<4>().0;
            (*c0, *c1, *c2, *c3) = (src[0], src[1], src[2], src[3]);
        }
    }
}

/// Replaces `primary` with the rounded average `(primary + secondary + 1) >> 1` of two predictions of the same length, a multiple of 16, using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn average_intra_predictions_with<T: ReconSample>(
    backend: SimdBackend,
    primary: &mut [T],
    secondary: &[T],
) -> Result<()> {
    if primary.len() != secondary.len() || !primary.len().is_multiple_of(16) {
        return Err(len_err(primary.len(), secondary.len()));
    }
    if let (Some(primary), Some(secondary)) = (T::u8_slice_mut(primary), T::u8_slice(secondary)) {
        splot_core::with_simd!(backend, simd => average_lanes(simd, primary, secondary));
    } else if let (Some(primary), Some(secondary)) =
        (T::u16_slice_mut(primary), T::u16_slice(secondary))
    {
        splot_core::with_simd!(backend, simd => average_lanes(simd, primary, secondary));
    }
    Ok(())
}

#[inline]
fn average_lanes<S: Simd, P: IntraLaneSample>(simd: S, primary: &mut [P], secondary: &[P]) {
    for (a, b) in primary
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(secondary.as_chunks::<16>().0)
    {
        let sum = P::load16(simd, a) + P::load16(simd, b) + 1;
        P::store16(simd, sum >> 1, a);
    }
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "intra_wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDcEdges as DcE;
    use average_intra_predictions_strided_with as avg_strided;
    use average_intra_predictions_with as avg_pred;
    use predict_intra_dc_rect_into as dc_into;
    use predict_intra_dc_rect_value as dc_val;
    use predict_intra_palette_into_with as pal;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn block_sizes_and_dc_predictions_cover_shapes_edges_and_errors() {
        let (be, sel) = (crate::test_backend(), KernelSelection::default());
        let colors = [3u16, 1000, 77, 512, 9, 1023, 0, 600];
        let ncolors = colors.map(|cv| cv >> 2);
        for len in [16usize, 64, 256] {
            for pat in 0..4u8 {
                let map: Vec<u8> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => 5,
                        2 => 5 * u8::from(!i.is_multiple_of(2)),
                        _ => ((i * 5 + i / 7) % 6) as u8,
                    })
                    .collect();
                let (mut w16, mut n8) = (vec![0u16; len], vec![0u8; len]);
                assert_eq!(
                    pal(be, sel, &colors, &map, &mut w16).unwrap(),
                    if pat == 0 { 0 } else { 5 }
                );
                pal(be, sel, &ncolors, &map, &mut n8).unwrap();
                assert!(
                    w16.iter()
                        .zip(&map)
                        .all(|(&v, &i)| v == colors[usize::from(i)])
                );
                assert!(
                    n8.iter()
                        .zip(&map)
                        .all(|(&v, &i)| u16::from(v) == ncolors[usize::from(i)])
                );
                let oth: Vec<u16> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => 1023,
                        2 => 1023 * u16::from(i.is_multiple_of(2)),
                        _ => (i * 31 % 1024) as u16,
                    })
                    .collect();
                let o8: Vec<u8> = oth.iter().map(|&v| (v >> 2) as u8).collect();
                let want: Vec<u16> = w16
                    .iter()
                    .zip(&oth)
                    .map(|(&a, &b)| (a + b + 1) >> 1)
                    .collect();
                let want8: Vec<u8> = n8
                    .iter()
                    .zip(&o8)
                    .map(|(&a, &b)| ((u16::from(a) + u16::from(b) + 1) >> 1) as u8)
                    .collect();
                avg_pred(be, &mut w16, &oth).unwrap();
                avg_pred(be, &mut n8, &o8).unwrap();
                assert_eq!((w16, n8), (want, want8));
            }
        }
        assert!(pal(be, sel, &colors, &[0; 15], &mut [0u16; 15]).is_err());
        assert_eq!(
            (
                rs(2, 2).sample_count(),
                rs(6, 6).sample_count(),
                rs(6, 2).sample_count()
            ),
            (16, 4096, 256)
        );
        assert!(
            [(1, 1), (7, 7), (1, 2), (2, 7)]
                .into_iter()
                .all(|(w, h)| IntraRectBlockSize::new(w, h).is_err())
        );
        let mut out = [99u8; 48];
        dc_into(
            B8,
            rs(2, 3),
            DcE::left(&[1, 2, 3, 4, 5, 6, 7, 8]),
            &mut out,
            6,
        )
        .unwrap();
        assert!(out.chunks_exact(6).all(|r| r == [5, 5, 5, 5, 99, 99]));
        assert_eq!(dc_val::<u8>(B8, rs(2, 2), DcE::none()).unwrap(), 128);
        assert_eq!(dc_val::<u16>(B10, rs(2, 3), DcE::none()).unwrap(), 512);
        assert_eq!(
            dc_val(
                B8,
                rs(2, 2),
                DcE::both(&[10u8, 20, 30, 40], &[50, 60, 70, 80])
            )
            .unwrap(),
            45
        );
        assert_eq!(
            dc_val(B10, rs(2, 3), DcE::above(&[100u16, 101, 102, 103])).unwrap(),
            102
        );
        assert!(dc_val(B8, rs(2, 2), DcE::left(&[1u8; 3])).is_err());
        assert!(dc_val(B10, rs(2, 2), DcE::left(&[1u8; 4])).is_err());
        assert!(dc_val(B8, rs(2, 2), DcE::left(&[256u16, 2, 3, 4])).is_err());
        let mut short = [0u8; 15];
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1; 4]), &mut short, 3).is_err());
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1; 4]), &mut short, 4).is_err());
        assert!(dc_into(B8, rs(2, 2), DcE::left(&[1u8; 4]), &mut [], usize::MAX).is_err());
        for (lw, lh) in [(2, 2), (2, 3), (3, 2), (3, 3), (4, 4), (5, 3), (6, 2)] {
            let (sz, st) = (rs(lw, lh), (1usize << lw) + 5);
            let (w, h, n) = (sz.width(), sz.height(), sz.sample_count());
            for pat in 0..4u8 {
                let mk = |sh: usize| -> Vec<u16> {
                    (0..n)
                        .map(|i| match pat {
                            0 => 0,
                            1 => 1023,
                            2 => 1023 * u16::from((i + sh).is_multiple_of(2)),
                            _ => ((i * 73 + sh * 19) % 1024) as u16,
                        })
                        .collect()
                };
                let (p16, s16) = (mk(0), mk(1));
                let mut g16: Vec<u16> = (0..(h - 1) * st + w)
                    .map(|i| {
                        if i % st < w {
                            p16[i / st * w + i % st]
                        } else {
                            777
                        }
                    })
                    .collect();
                avg_strided(be, sz, &mut g16, st, &s16).unwrap();
                let (p8, s8): (Vec<u8>, Vec<u8>) = (
                    p16.iter().map(|&v| (v >> 2) as u8).collect(),
                    s16.iter().map(|&v| (v >> 2) as u8).collect(),
                );
                let mut g8: Vec<u8> = g16
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        if i % st < w {
                            p8[i / st * w + i % st]
                        } else {
                            99
                        }
                    })
                    .collect();
                avg_strided(be, sz, &mut g8, st, &s8).unwrap();
                assert!((0..h).all(|r| {
                    (0..w).all(|c| {
                        g16[r * st + c] == (p16[r * w + c] + s16[r * w + c] + 1) >> 1
                            && g8[r * st + c]
                                == ((u16::from(p8[r * w + c]) + u16::from(s8[r * w + c]) + 1) >> 1)
                                    as u8
                    }) && (r + 1 == h
                        || (g16[r * st + w..(r + 1) * st].iter().all(|&v| v == 777)
                            && g8[r * st + w..(r + 1) * st].iter().all(|&v| v == 99)))
                }));
            }
        }
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 16], 3, &[0u8; 16]).is_err());
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 20], 6, &[0u8; 16]).is_err());
        assert!(avg_strided(be, rs(2, 2), &mut [0u8; 24], 6, &[0u8; 15]).is_err());
    }
}

#[cfg(test)]
#[path = "intra_public_tests.rs"]
mod public_prediction;
