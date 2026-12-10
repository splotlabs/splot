// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! DC, palette and prediction-average intra primitives.

use crate::KernelSelection;
use crate::intra_dc_math::IntraLaneSample;
use crate::intra_dc_math::{
    fill_dc_rect_into, predict_intra_dc_rect_value_from_sums, validate_dc_edge,
    validate_sample_type,
};
use crate::wide_kernels::PredictionKernel;
#[cfg(target_arch = "x86_64")]
use crate::wide_kernels::{PaletteFn, WideKernels};
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Bytes as _, Simd, SimdBase, u8x16, u16x8};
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
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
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

    /// Returns `log2(width)`.
    pub const fn log2_width(self) -> u8 {
        self.log2_width
    }

    /// Returns `log2(height)`.
    pub const fn log2_height(self) -> u8 {
        self.log2_height
    }

    /// Returns the block width in samples.
    pub const fn width(self) -> usize {
        1usize << self.log2_width
    }

    /// Returns the block height in samples.
    pub const fn height(self) -> usize {
        1usize << self.log2_height
    }

    /// Returns the number of samples in the rectangular block.
    pub const fn sample_count(self) -> usize {
        1usize << (self.log2_width + self.log2_height)
    }
}

/// Caller-provided edge samples for DC intra prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraDcEdges<'a, T: ReconSample> {
    left: Option<&'a [T]>,
    above: Option<&'a [T]>,
}

impl<'a, T: ReconSample> IntraDcEdges<'a, T> {
    /// Creates an edge set from optional left and above edge samples.
    pub const fn new(left: Option<&'a [T]>, above: Option<&'a [T]>) -> Self {
        Self { left, above }
    }

    /// Creates an edge set with no available neighboring samples.
    pub const fn none() -> Self {
        Self::new(None, None)
    }

    /// Creates an edge set with only left samples available.
    pub const fn left(left: &'a [T]) -> Self {
        Self::new(Some(left), None)
    }

    /// Creates an edge set with only above samples available.
    pub const fn above(above: &'a [T]) -> Self {
        Self::new(None, Some(above))
    }

    /// Creates an edge set with both left and above samples available.
    pub const fn both(left: &'a [T], above: &'a [T]) -> Self {
        Self::new(Some(left), Some(above))
    }

    /// Returns left edge samples when available.
    pub const fn left_samples(self) -> Option<&'a [T]> {
        self.left
    }

    /// Returns above edge samples when available.
    pub const fn above_samples(self) -> Option<&'a [T]> {
        self.above
    }
}

/// Computes the constant sample value for rectangular AV2 §7.13.2.10 DC prediction.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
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
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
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
pub(crate) fn palette_kernel(
    backend: SimdBackend,
    kernels: KernelSelection,
    len: usize,
) -> PredictionKernel {
    PredictionKernel::select(backend, kernels, len.is_multiple_of(64))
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
    let kernel = palette_kernel(backend, kernels, map.len());
    #[cfg(not(target_arch = "x86_64"))]
    let PredictionKernel::Generic(backend) = kernel;
    #[cfg(target_arch = "x86_64")]
    let backend = match kernel {
        PredictionKernel::Generic(backend) => backend,
        PredictionKernel::Wide(wide) => return P::wide_palette(wide)(low, high, map, output),
    };
    splot_core::with_simd!(backend, simd => palette_lanes(simd, low, high, map, output))
}

/// Writes the § 7.11.4 palette prediction `output`i` = colors[map`i`]` using caller-selected `backend` and `kernels`, returning the largest color index.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn predict_intra_palette_into_with<T: ReconSample>(
    backend: SimdBackend,
    kernels: KernelSelection,
    colors: &[u16; 8],
    map: &[u8],
    output: &mut [T],
) -> Result<u8> {
    if map.len() != output.len() || !map.len().is_multiple_of(16) {
        return Err(ReconError::BufferLengthMismatch {
            expected: output.len().next_multiple_of(16),
            actual: map.len(),
        });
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

/// Replaces `primary` with the rounded average `(primary + secondary + 1) >> 1` of two predictions of the same length, a multiple of 16, using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn average_intra_predictions_with<T: ReconSample>(
    backend: SimdBackend,
    primary: &mut [T],
    secondary: &[T],
) -> Result<()> {
    if primary.len() != secondary.len() || !primary.len().is_multiple_of(16) {
        return Err(ReconError::BufferLengthMismatch {
            expected: primary.len(),
            actual: secondary.len(),
        });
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

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn palette_and_average_lanes_match_the_scalar_walk() {
        let colors = [3u16, 1000, 77, 512, 9, 1023, 0, 600];
        let narrow_colors = colors.map(|c| c >> 2);
        for len in [16usize, 32, 64, 256, 4096] {
            let map: Vec<u8> = (0..len).map(|i| ((i * 5 + i / 7) % 6) as u8).collect();
            let (mut wide, mut narrow) = (vec![0u16; len], vec![0u8; len]);
            assert_eq!(
                predict_intra_palette_into_with(
                    crate::test_backend(),
                    KernelSelection::default(),
                    &colors,
                    &map,
                    &mut wide
                )
                .unwrap(),
                5
            );
            assert!(
                wide.iter()
                    .zip(&map)
                    .all(|(&v, &i)| v == colors[usize::from(i)])
            );
            predict_intra_palette_into_with(
                crate::test_backend(),
                KernelSelection::default(),
                &narrow_colors,
                &map,
                &mut narrow,
            )
            .unwrap();
            assert!(
                narrow
                    .iter()
                    .zip(&map)
                    .all(|(&v, &i)| u16::from(v) == narrow_colors[usize::from(i)])
            );
            let other: Vec<u16> = (0..len).map(|i| (i * 31 % 1024) as u16).collect();
            let want: Vec<u16> = wide
                .iter()
                .zip(&other)
                .map(|(&a, &b)| (a + b + 1) >> 1)
                .collect();
            average_intra_predictions_with(crate::test_backend(), &mut wide, &other).unwrap();
            assert_eq!(wide, want);
            let other8: Vec<u8> = other.iter().map(|&v| (v >> 2) as u8).collect();
            let want8: Vec<u8> = narrow
                .iter()
                .zip(&other8)
                .map(|(&a, &b)| ((u16::from(a) + u16::from(b) + 1) >> 1) as u8)
                .collect();
            average_intra_predictions_with(crate::test_backend(), &mut narrow, &other8).unwrap();
            assert_eq!(narrow, want8);
        }
        assert!(
            predict_intra_palette_into_with(
                crate::test_backend(),
                KernelSelection::default(),
                &colors,
                &[0; 15],
                &mut [0u16; 15]
            )
            .is_err()
        );
    }

    #[test]
    fn block_sizes_and_dc_predictions_cover_shapes_edges_and_errors() {
        assert_eq!(
            (
                rs(2, 2).log2_width(),
                rs(2, 2).width(),
                rs(2, 2).sample_count()
            ),
            (2, 4, 16)
        );
        assert_eq!((rs(6, 6).width(), rs(6, 6).sample_count()), (64, 4096));
        assert_eq!(
            (
                rs(2, 3).log2_height(),
                rs(2, 3).height(),
                rs(6, 2).sample_count()
            ),
            (3, 8, 256)
        );
        for (lw, lh) in [(1, 1), (7, 7), (1, 2), (2, 7)] {
            assert!(matches!(
                IntraRectBlockSize::new(lw, lh),
                Err(ReconError::InvalidParameter { .. })
            ));
        }

        let mut out8 = [0u8; 64];
        predict_intra_dc_rect_into(
            BitDepth::Eight,
            rs(2, 2),
            IntraDcEdges::none(),
            &mut out8[..16],
            4,
        )
        .unwrap();
        assert_eq!(&out8[..16], &[128u8; 16]);
        assert_eq!(
            predict_intra_dc_rect_value(
                BitDepth::Eight,
                rs(2, 2),
                IntraDcEdges::both(&[10u8, 20, 30, 40], &[50, 60, 70, 80])
            )
            .unwrap(),
            45
        );
        assert_eq!(
            predict_intra_dc_rect_value::<u16>(BitDepth::Ten, rs(2, 3), IntraDcEdges::none())
                .unwrap(),
            512
        );
        assert_eq!(
            predict_intra_dc_rect_value(
                BitDepth::Eight,
                rs(2, 3),
                IntraDcEdges::left(&[1u8, 2, 3, 4, 5, 6, 7, 8])
            )
            .unwrap(),
            5
        );
        assert_eq!(
            predict_intra_dc_rect_value(
                BitDepth::Ten,
                rs(2, 3),
                IntraDcEdges::above(&[100u16, 101, 102, 103])
            )
            .unwrap(),
            102
        );
        assert_eq!(
            predict_intra_dc_rect_value(
                BitDepth::Eight,
                rs(2, 3),
                IntraDcEdges::both(&[1u8, 1, 1, 1, 1, 1, 1, 0], &[0; 4])
            )
            .unwrap(),
            1
        );
        let mut strided = [99u8; 48];
        predict_intra_dc_rect_into(
            BitDepth::Eight,
            rs(2, 3),
            IntraDcEdges::left(&[1u8, 2, 3, 4, 5, 6, 7, 8]),
            &mut strided,
            6,
        )
        .unwrap();
        for r in 0..8 {
            assert_eq!(&strided[r * 6..r * 6 + 6], &[5, 5, 5, 5, 99, 99]);
        }
        predict_intra_dc_rect_into(
            BitDepth::Eight,
            rs(3, 3),
            IntraDcEdges::both(&[0u8, 1, 2, 3, 4, 5, 6, 7], &[8, 9, 10, 11, 12, 13, 14, 15]),
            &mut out8,
            8,
        )
        .unwrap();
        assert_eq!(out8, [8u8; 64]);

        assert!(matches!(
            predict_intra_dc_rect_value(BitDepth::Eight, rs(2, 2), IntraDcEdges::left(&[1u8; 3])),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            predict_intra_dc_rect_value(BitDepth::Eight, rs(2, 3), IntraDcEdges::above(&[1u8; 8])),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            predict_intra_dc_rect_value(BitDepth::Ten, rs(2, 2), IntraDcEdges::left(&[1u8; 4])),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        ));
        assert!(matches!(
            predict_intra_dc_rect_value(
                BitDepth::Eight,
                rs(2, 2),
                IntraDcEdges::left(&[256u16, 2, 3, 4])
            ),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        assert!(matches!(
            predict_intra_dc_rect_value(
                BitDepth::Eight,
                rs(2, 3),
                IntraDcEdges::above(&[1u16, 2, 256, 4])
            ),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        let mut short = [0u8; 15];
        assert!(matches!(
            predict_intra_dc_rect_into(
                BitDepth::Eight,
                rs(2, 2),
                IntraDcEdges::left(&[1; 4]),
                &mut short,
                3
            ),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            predict_intra_dc_rect_into(
                BitDepth::Eight,
                rs(2, 2),
                IntraDcEdges::left(&[1; 4]),
                &mut short,
                4
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            predict_intra_dc_rect_into(
                BitDepth::Eight,
                rs(2, 2),
                IntraDcEdges::left(&[1u8; 4]),
                &mut [],
                usize::MAX
            ),
            Err(ReconError::ArithmeticOverflow {
                context: "intra prediction output buffer length"
            })
        ));
    }
}

#[cfg(test)]
#[path = "intra_public_tests.rs"]
mod public_prediction;
