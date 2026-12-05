// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.3 chroma non-separable Wiener filter sample math.
//!
//! This module implements the scheduler-free chroma branch of the AV2 § 7.20.3
//! non-separable Wiener filter process
//! ([`07-decoding-process.md`](../../../docs/spec/av2/1.0.0/07-decoding-process.md#s-7-20-3)).
//! The caller resolves the § 7.20.2 source-sample process, frame/restoration-unit
//! traversal, frame-vs-unit coefficient selection, source-frame selection, and
//! runtime decode wiring.
//!
//! Feature tracking: `RECON-WIENERNS-CHROMA-FILTER-PRIMITIVE`.

use crate::PlaneId;
use crate::intra_dc_math::validate_sample_type;
use crate::loop_restoration::PaddedRows;
use crate::lr_madd::{LrBackend, LrSimdOp};
#[cfg(test)]
use crate::math::round2_i32;
use crate::wienerns_filter::LumaSimdSource;
#[cfg(test)]
use crate::wienerns_filter::validated_source_sample;
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Simd, SimdIntWiden, i16x8, i16x16, i32x4, i32x8, prelude::*, u16x16};
use splot_core::simd::SimdBackend;

/// AV2 § 3 `WIENER_NS_PREC_BITS`, used by § 7.20.3 for the accumulator scale.
const WIENER_NS_PREC_BITS: u32 = 7;

/// Number of chroma Wiener NS coefficient slots consumed by AV2 § 7.20.3.
pub const WIENER_NS_CHROMA_COEFFS: usize = 18;

/// Number of chroma Wiener NS taps (`WIENER_NS_TAPS_UV`) in AV2 § 7.20.3.
pub const WIENER_NS_CHROMA_TAPS: usize = 12;

/// Maximum absolute § 7.20.3 `Wiener_Ns_Config_Uv` tap offset in either axis.
///
/// Callers that pre-resolve § 7.20.2 source samples may materialize a chroma
/// window extending this many samples beyond the output block, and a luma
/// companion window extending this radius scaled by the per-axis chroma
/// subsampling beyond the luma-scaled block; the `get_luma_sample` downsample
/// neighborhood stays inside that reach.
pub const WIENER_NS_CHROMA_TAP_RADIUS: usize = 2;

/// Chroma-to-chroma Wiener NS taps use coefficient slots `0..6`; AV2 § 7.20.3
/// indexes luma-tap coefficients as raw tap index `i + 6`.
const WIENER_NS_CHROMA_COEFF_SLOTS: usize = 6;

const MI_SIZE: usize = 4;

/// AV2 § 7.20.3 `Wiener_Ns_Config_Uv`: `(dy, dx, coeff_index)`.
pub const WIENER_NS_CONFIG_UV: [(isize, isize, usize); WIENER_NS_CHROMA_TAPS] = [
    (1, 0, 0),
    (-1, 0, 0),
    (0, 1, 1),
    (0, -1, 1),
    (1, 1, 2),
    (-1, -1, 2),
    (-1, 1, 3),
    (1, -1, 3),
    (2, 0, 4),
    (-2, 0, 4),
    (0, 2, 5),
    (0, -2, 5),
];

#[cfg(test)]
const WIENER_FILTERS_420: [[[u16; 2]; 2]; 2] = [[[1, 1], [1, 1]], [[2, 0], [2, 0]]];

/// Caller-resolved parameters for AV2 § 7.20.3 chroma Wiener NS filtering.
///
/// `x` and `y` are the current-plane coordinates of the output block. Chroma
/// source callbacks receive current-plane chroma coordinates; luma source
/// callbacks receive luma-plane coordinates after the spec `get_luma_sample`
/// clipping/downsampling process. `luma_start_x`, `luma_end_x`, and `mi_rows`
/// are the caller-resolved luma frame/source bounds used by that process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WienerNsChromaFilter<'a> {
    /// Output block x coordinate in current-plane samples.
    pub x: usize,
    /// Output block y coordinate in current-plane samples.
    pub y: usize,
    /// Output block width in samples.
    pub width: usize,
    /// Output block height in samples.
    pub height: usize,
    /// Distance in samples between adjacent output rows.
    pub output_stride: usize,
    /// Active decoded bit depth used for source validation and `Clip1`.
    pub bit_depth: BitDepth,
    /// Caller-resolved chroma/luma coefficient slots.
    pub coeffs: &'a [i16; WIENER_NS_CHROMA_COEFFS],
    /// AV2 sequence `SubsamplingX`.
    pub subsampling_x: u8,
    /// AV2 sequence `SubsamplingY`.
    pub subsampling_y: u8,
    /// Caller-resolved luma source lower x bound.
    pub luma_start_x: usize,
    /// Caller-resolved luma source upper x bound.
    pub luma_end_x: usize,
    /// AV2 frame height in 4x4 luma units (`MiRows`).
    pub mi_rows: usize,
    /// AV2 `cfl_ds_filter_index`; value `3` maps to filter index `0`.
    pub cfl_ds_filter_index: u8,
}

impl WienerNsChromaFilter<'_> {
    /// Returns `true` when any cross-component luma tap coefficient is nonzero.
    ///
    /// The filters read luma source samples only in that case.
    #[must_use]
    pub fn reads_luma(&self) -> bool {
        self.coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..]
            .iter()
            .any(|&coeff| coeff != 0)
    }
}

/// § 7.20.2 source windows for padded chroma Wiener NS filtering, as rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WienerNsChromaPaddedSource<'a, T> {
    chroma: PaddedRows<'a, T>,
    luma: PaddedRows<'a, T>,
}

impl<'a, T: ReconSample> WienerNsChromaPaddedSource<'a, T> {
    /// Wraps padded chroma and luma rows for a `width` by `height` chroma
    /// block: padded chroma row `i` starts at column `chroma_col` of
    /// `chroma_rows[i]`, and padded luma row `i` at column `luma_col` of
    /// `luma_rows[i]`.
    ///
    /// The chroma window extends by [`WIENER_NS_CHROMA_TAP_RADIUS`] chroma
    /// samples on every side; the luma window covers the chroma window scaled
    /// by the AV2 chroma subsampling on each axis.
    ///
    /// # Errors
    /// Returns a typed error when the rows cannot cover the required padded
    /// windows, or subsampling is outside the AV2 domain.
    pub fn from_rows(
        (chroma_rows, chroma_col): (&'a [&'a [T]], usize),
        (luma_rows, luma_col): (&'a [&'a [T]], usize),
        width: usize,
        height: usize,
        (subsampling_x, subsampling_y): (u8, u8),
    ) -> Result<Self> {
        if subsampling_x > 1 || subsampling_y > 1 {
            return Err(ReconError::LoopRestorationSourceInvalidSubsampling {
                subsampling_x,
                subsampling_y,
            });
        }
        let chroma = Self::chroma_from_rows(chroma_rows, chroma_col, width, height)?;
        let luma = PaddedRows::table(luma_rows, luma_col);
        validate_padded_window(
            luma,
            padded_window_shape(width, height, subsampling_x, subsampling_y)?,
        )?;
        Ok(Self { luma, ..chroma })
    }

    /// Wraps padded chroma rows with no luma companion: padded row `i`
    /// starts at column `col` of `rows[i]`.
    ///
    /// Filtering accepts this source only when
    /// [`WienerNsChromaFilter::reads_luma`] is `false`, and rejects it
    /// otherwise.
    ///
    /// # Errors
    /// Returns a typed error when the rows cannot cover the padded chroma
    /// window.
    pub fn chroma_from_rows(
        rows: &'a [&'a [T]],
        col: usize,
        width: usize,
        height: usize,
    ) -> Result<Self> {
        let chroma = PaddedRows::table(rows, col);
        validate_padded_window(chroma, padded_window_shape(width, height, 0, 0)?)?;
        Ok(Self {
            chroma,
            luma: PaddedRows::table(&[], 0),
        })
    }
}

/// Reusable storage for contiguous padded chroma Wiener NS filtering.
#[derive(Debug, Default)]
pub struct WienerNsChromaScratch {
    luma_ds: Vec<u16>,
}

/// Padded-window shape for a chroma block scaled by per-axis subsampling:
/// `((width + 2 * radius) << sub_x, (height + 2 * radius) << sub_y)`.
fn padded_window_shape(
    width: usize,
    height: usize,
    sub_x: u8,
    sub_y: u8,
) -> Result<(usize, usize)> {
    const CONTEXT: &str = "Wiener NS chroma padded window shape";
    let padded_width = width
        .checked_add(2 * WIENER_NS_CHROMA_TAP_RADIUS)
        .and_then(|padded| padded.checked_shl(u32::from(sub_x)))
        .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
    let padded_rows = height
        .checked_add(2 * WIENER_NS_CHROMA_TAP_RADIUS)
        .and_then(|padded| padded.checked_shl(u32::from(sub_y)))
        .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
    Ok((padded_width, padded_rows))
}

fn validate_padded_window<T>(
    rows: PaddedRows<'_, T>,
    (padded_width, padded_rows): (usize, usize),
) -> Result<()> {
    if !rows.covers(padded_rows, padded_width) {
        return Err(ReconError::WienerNsFilterOutputTooSmall {
            expected: padded_width,
            actual: 0,
        });
    }
    Ok(())
}

/// Applies AV2 § 7.20.3 chroma non-separable Wiener filtering to a block.
///
/// `chroma_source_sample(x, y)` is called with current-plane chroma coordinates
/// for the center sample and each `Wiener_Ns_Config_Uv` chroma tap.
/// `luma_source_sample(x, y)` is called with luma-plane coordinates selected by
/// the spec `get_luma_sample` process. The caller owns §7.20.2 source-frame
/// selection and any frame-coordinate mapping outside these per-plane
/// coordinates.
///
/// # Errors
///
/// Returns typed [`ReconError`] values for unsupported sample storage, zero block
/// dimensions, output shape errors, invalid subsampling or luma bounds, invalid
/// `cfl_ds_filter_index`, and source samples outside the active bit-depth range.
/// Luma source samples are read and checked only when
/// [`WienerNsChromaFilter::reads_luma`] is true. The caller output is not
/// modified unless all validation and filtering succeeds.
#[cfg(test)]
pub(crate) fn wiener_ns_filter_chroma_block<T, C, L>(
    output: &mut [T],
    params: &WienerNsChromaFilter<'_>,
    mut chroma_source_sample: C,
    mut luma_source_sample: L,
) -> Result<()>
where
    T: ReconSample,
    C: FnMut(isize, isize) -> T,
    L: FnMut(isize, isize) -> T,
{
    validate_sample_type::<T>(params.bit_depth)?;
    let context = validate_chroma_params(output.len(), params)?;

    let max_sample = params.bit_depth.max_sample();
    let mut luma_ds = LumaDsCache::new(params)?;
    let mut filtered = Vec::with_capacity(context.sample_count);
    for r in 0..params.height {
        for c in 0..params.width {
            let x = block_coord(params.x, c, "Wiener NS chroma filter x")?;
            let y = block_coord(params.y, r, "Wiener NS chroma filter y")?;
            filtered.push(filter_chroma_sample(
                params,
                &context,
                x,
                y,
                max_sample,
                &mut chroma_source_sample,
                &mut luma_source_sample,
                &mut luma_ds,
            )?);
        }
    }

    for row_index in 0..params.height {
        let src_start = row_index * params.width;
        let src_end = src_start + params.width;
        let dst_start = row_index * params.output_stride;
        let dst_end = dst_start + params.width;
        output[dst_start..dst_end].copy_from_slice(&filtered[src_start..src_end]); // splot-copy-ok: publish fail-atomic Wiener NS scratch row into caller output
    }

    Ok(())
}

/// Applies chroma Wiener NS filtering from padded source windows directly into
/// strided `O` storage.
///
/// Both supported source storage types use the same SIMD arithmetic and may
/// write an exact rectangle within a wider strided destination. All output and
/// source geometry and every fallible source transformation are validated
/// before the first destination write.
///
/// # Errors
/// Returns typed parameter, source-range, output-shape, and allocation
/// errors, and rejects a bit depth that `O` cannot represent.
#[cfg(test)]
pub(crate) fn wiener_ns_filter_chroma_block_padded_into<O: ReconSample, T: ReconSample>(
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    source: &WienerNsChromaPaddedSource<'_, T>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    wiener_ns_filter_chroma_block_padded_into_with(
        crate::test_backend(),
        output,
        params,
        source,
        scratch,
    )
}

/// Applies [`wiener_ns_filter_chroma_block_padded_into_with`] using startup-selected
/// `backend`.
///
/// # Errors
/// Returns the same errors as [`wiener_ns_filter_chroma_block_padded_into_with`].
#[inline]
pub fn wiener_ns_filter_chroma_block_padded_into_with<O: ReconSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    source: &WienerNsChromaPaddedSource<'_, T>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    wiener_ns_filter_chroma_padded_with_backend(backend, output, params, source, scratch)
}

fn wiener_ns_filter_chroma_padded_with_backend<L: LrBackend, O: ReconSample, T: ReconSample>(
    backend: L,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    source: &WienerNsChromaPaddedSource<'_, T>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    validate_sample_type::<O>(params.bit_depth)?;
    prepare_chroma_padded(backend, output.len(), params, source, scratch)?;
    if let Some(output) = O::u8_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, source, scratch);
    } else if let Some(output) = O::u16_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, source, scratch);
    }
    Ok(())
}

/// Output rows filtered per call of [`filter_chroma_padded_simd`], so the
/// row tables of one call fit on the stack.
const BAND_ROWS: usize = 64;

const BAND_WINDOW_ROWS: usize = BAND_ROWS + 2 * WIENER_NS_CHROMA_TAP_RADIUS;

fn filter_chroma_padded_output<L: LrBackend, O: ChromaOutputSample, T: ReconSample>(
    backend: L,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    source: &WienerNsChromaPaddedSource<'_, T>,
    scratch: &WienerNsChromaScratch,
) {
    let max_sample = params.bit_depth.max_sample();
    let padded_width = params.width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    for first in (0..params.height).step_by(BAND_ROWS) {
        let band = WienerNsChromaFilter {
            height: (params.height - first).min(BAND_ROWS),
            ..*params
        };
        let rows = band.height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
        let Some(output) = output.get_mut(first * params.output_stride..) else {
            return;
        };
        let luma: [&[u16]; BAND_WINDOW_ROWS] = core::array::from_fn(|k| {
            scratch
                .luma_ds
                .get((first + k) * padded_width..)
                .and_then(|row| row.get(..padded_width))
                .unwrap_or_default()
        });
        if T::u16_slice(&[]).is_some() {
            let chroma = band_rows(source.chroma, first, padded_width, T::u16_slice);
            filter_chroma_padded_simd(
                backend,
                output,
                &band,
                &chroma[..rows],
                &luma[..rows],
                max_sample,
            );
        } else if T::u8_slice(&[]).is_some() {
            let chroma = band_rows(source.chroma, first, padded_width, T::u8_slice);
            filter_chroma_padded_simd(
                backend,
                output,
                &band,
                &chroma[..rows],
                &luma[..rows],
                max_sample,
            );
        }
    }
}

/// Rows `first..` of `rows`, `width` samples each, as `S` samples.
fn band_rows<'a, T, S>(
    rows: PaddedRows<'a, T>,
    first: usize,
    width: usize,
    cast: impl Fn(&'a [T]) -> Option<&'a [S]>,
) -> [&'a [S]; BAND_WINDOW_ROWS] {
    core::array::from_fn(|k| {
        rows.row(first + k, width)
            .and_then(&cast)
            .unwrap_or_default()
    })
}

fn prepare_chroma_padded<L: LrBackend, T: ReconSample>(
    backend: L,
    output_len: usize,
    params: &WienerNsChromaFilter<'_>,
    source: &WienerNsChromaPaddedSource<'_, T>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<ChromaFilterContext> {
    validate_sample_type::<T>(params.bit_depth)?;
    let context = validate_chroma_params(output_len, params)?;
    let reads_luma = params.reads_luma();
    let max_sample = params.bit_depth.max_sample();
    let chroma_shape = padded_window_shape(params.width, params.height, 0, 0)?;
    validate_padded_window(source.chroma, chroma_shape)?;
    validate_luma_samples(
        backend,
        PaddedSource {
            rows: source.chroma,
            width: chroma_shape.0,
        },
        chroma_shape.1,
        max_sample,
    )?;
    if !reads_luma {
        scratch.luma_ds.clear();
        return Ok(context);
    }
    let luma_shape = padded_window_shape(
        params.width,
        params.height,
        params.subsampling_x,
        params.subsampling_y,
    )?;
    validate_padded_window(source.luma, luma_shape)?;
    let luma_rows = PaddedSource {
        rows: source.luma,
        width: luma_shape.0,
    };
    validate_luma_samples(backend, luma_rows, luma_shape.1, max_sample)?;

    let ds_width = params.width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let ds_height = params.height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let ds_len = ds_width
        .checked_mul(ds_height)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma downsample scratch length",
        })?;
    scratch.luma_ds.clear();
    scratch
        .luma_ds
        .try_reserve(ds_len)
        .map_err(|_| ReconError::WorkspaceAllocationFailed {
            plane: PlaneId::U,
            context: "Wiener NS chroma downsample scratch",
        })?;
    scratch.luma_ds.resize(ds_len, 0);
    let radius = WIENER_NS_CHROMA_TAP_RADIUS as isize;
    let scale_x = 1isize << u32::from(params.subsampling_x);
    let scale_y = 1isize << u32::from(params.subsampling_y);
    let luma_origin_x = checked_isize(params.x, "Wiener NS chroma padded luma origin x")?
        .checked_sub(radius)
        .and_then(|value| value.checked_mul(scale_x))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma origin x",
        })?;
    let luma_origin_y = checked_isize(params.y, "Wiener NS chroma padded luma origin y")?
        .checked_sub(radius)
        .and_then(|value| value.checked_mul(scale_y))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma origin y",
        })?;
    downsample_luma_window(
        backend,
        &mut scratch.luma_ds,
        ds_width,
        luma_rows,
        (luma_origin_x, luma_origin_y),
        &context,
    )?;

    Ok(context)
}

trait LumaRowSource<'a, T>: Copy {
    fn width(self) -> usize;
    fn row(self, index: usize) -> Option<&'a [T]>;
}

struct PaddedSource<'a, T> {
    rows: PaddedRows<'a, T>,
    width: usize,
}

impl<T> Clone for PaddedSource<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for PaddedSource<'_, T> {}

impl<'a, T> LumaRowSource<'a, T> for PaddedSource<'a, T> {
    #[inline]
    fn width(self) -> usize {
        self.width
    }

    #[inline]
    fn row(self, index: usize) -> Option<&'a [T]> {
        self.rows.row(index, self.width)
    }
}

struct StridedSource<'a, T> {
    samples: &'a [T],
    stride: usize,
    width: usize,
}

impl<T> Clone for StridedSource<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for StridedSource<'_, T> {}

impl<'a, T> LumaRowSource<'a, T> for StridedSource<'a, T> {
    #[inline]
    fn width(self) -> usize {
        self.width
    }

    #[inline]
    fn row(self, index: usize) -> Option<&'a [T]> {
        self.samples
            .get(index.checked_mul(self.stride)?..)?
            .get(..self.width)
    }
}

fn validate_luma_samples<'a, L: LrBackend, T: ReconSample, R: LumaRowSource<'a, T>>(
    backend: L,
    rows: R,
    height: usize,
    max_sample: u16,
) -> Result<()> {
    let width = rows.width();
    for row in 0..height {
        let values = rows
            .row(row)
            .ok_or(ReconError::WienerNsFilterOutputTooSmall {
                expected: width,
                actual: 0,
            })?;
        if let Some(values) = T::u16_slice(values)
            && backend.u16_samples_exceed(values, max_sample)
            && let Some((col, &value)) = values
                .iter()
                .enumerate()
                .find(|&(_, &value)| value > max_sample)
        {
            return Err(ReconError::WienerNsFilterSourceSampleOutOfRange {
                x: col as isize,
                y: row as isize,
                value,
                max: max_sample,
            });
        }
    }
    Ok(())
}

/// Fills a chroma-geometry downsampled-luma window per § 7.20.3
/// `get_luma_sample` starting at luma origin `(luma_origin_x, luma_origin_y)`.
fn downsample_luma_window<'a, L: LrBackend, T: ReconSample, R: LumaRowSource<'a, T>>(
    backend: L,
    output: &mut [u16],
    output_stride: usize,
    source: R,
    (luma_origin_x, luma_origin_y): (isize, isize),
    context: &ChromaFilterContext,
) -> Result<()> {
    if output.is_empty() || output_stride == 0 {
        return Ok(());
    }
    if context.luma_start_x > context.luma_last_x || context.luma_last_y < 0 {
        return Err(ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma range",
        });
    }
    let mode = downsample_mode(
        context.subsampling_x,
        context.subsampling_y,
        context.cfl_ds_filter_index,
    );
    let scale_x = 1isize << u32::from(context.subsampling_x);
    let scale_y = 1isize << u32::from(context.subsampling_y);
    let step = scale_x as usize;
    let rows = output.len() / output_stride;
    let luma_last_x = luma_origin_x
        .checked_add(
            isize::try_from(output_stride.saturating_sub(1))
                .map_err(|_| ReconError::ArithmeticOverflow {
                    context: "Wiener NS chroma padded luma last x",
                })?
                .saturating_mul(scale_x),
        )
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma last x",
        })?;
    let luma_last_y = luma_origin_y
        .checked_add(
            isize::try_from(rows.saturating_sub(1))
                .map_err(|_| ReconError::ArithmeticOverflow {
                    context: "Wiener NS chroma padded luma last y",
                })?
                .saturating_mul(scale_y),
        )
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma last y",
        })?;
    let clipped = if luma_origin_x >= context.luma_start_x
        && luma_last_x <= context.luma_last_x
        && luma_origin_y >= 0
        && luma_last_y <= context.luma_last_y
        && output_stride * step <= source.width()
    {
        None
    } else {
        let start = if context.luma_start_x <= luma_origin_x {
            0
        } else if context.luma_start_x > luma_last_x {
            output_stride
        } else {
            usize::try_from(context.luma_start_x - luma_origin_x)
                .unwrap_or(output_stride)
                .div_ceil(step)
                .min(output_stride)
        };
        let raw_end = if context.luma_last_x >= luma_last_x {
            output_stride
        } else if context.luma_last_x < luma_origin_x {
            0
        } else {
            usize::try_from(context.luma_last_x - luma_origin_x)
                .ok()
                .map_or(0, |last| (last / step + 1).min(output_stride))
        };
        let end = raw_end.min(source.width() / step).max(start);
        Some(ClippedLumaBounds {
            luma_origin_x,
            luma_origin_y,
            luma_start_x: context.luma_start_x,
            luma_last_x: context.luma_last_x,
            luma_last_y: context.luma_last_y,
            start,
            end,
        })
    };
    backend.run(DownsampleLumaOp {
        output,
        output_stride,
        source,
        scale_y,
        clipped,
        mode,
        _sample: core::marker::PhantomData::<T>,
    })
}

const MODE_COPY: u8 = 0;
const MODE_PICK_EVEN: u8 = 1;
const MODE_BLEND_VERTICAL: u8 = 2;
const MODE_BLEND_BOX: u8 = 3;

const fn downsample_mode(subsampling_x: u8, subsampling_y: u8, filter_index: usize) -> u8 {
    match (subsampling_x, subsampling_y, filter_index) {
        (1, 1, 0) => MODE_BLEND_BOX,
        (1, 1, 1) => MODE_BLEND_VERTICAL,
        (1, _, _) => MODE_PICK_EVEN,
        _ => MODE_COPY,
    }
}

const fn mode_step<const MODE: u8>() -> usize {
    if MODE == MODE_COPY { 1 } else { 2 }
}

const fn mode_blends_rows<const MODE: u8>() -> bool {
    MODE == MODE_BLEND_VERTICAL || MODE == MODE_BLEND_BOX
}

const fn mode_blends_rows_val(mode: u8) -> bool {
    mode == MODE_BLEND_VERTICAL || mode == MODE_BLEND_BOX
}

#[derive(Clone, Copy)]
struct ClippedLumaBounds {
    luma_origin_x: isize,
    luma_origin_y: isize,
    luma_start_x: isize,
    luma_last_x: isize,
    luma_last_y: isize,
    start: usize,
    end: usize,
}

struct DownsampleLumaOp<'o, T, R> {
    output: &'o mut [u16],
    output_stride: usize,
    source: R,
    scale_y: isize,
    clipped: Option<ClippedLumaBounds>,
    mode: u8,
    _sample: core::marker::PhantomData<T>,
}

impl<'a, T: ReconSample, R: LumaRowSource<'a, T>> LrSimdOp<Result<()>>
    for DownsampleLumaOp<'_, T, R>
{
    #[expect(
        clippy::inline_always,
        reason = "keep the luma downsample inside the selected SIMD scope"
    )]
    #[inline(always)]
    fn run<S: Simd>(self, simd: S) -> Result<()> {
        match self.mode {
            MODE_COPY => self.run_mode::<S, MODE_COPY>(simd),
            MODE_PICK_EVEN => self.run_mode::<S, MODE_PICK_EVEN>(simd),
            MODE_BLEND_VERTICAL => self.run_mode::<S, MODE_BLEND_VERTICAL>(simd),
            _ => self.run_mode::<S, MODE_BLEND_BOX>(simd),
        }
    }
}

impl<'a, T: ReconSample, R: LumaRowSource<'a, T>> DownsampleLumaOp<'_, T, R> {
    #[expect(
        clippy::inline_always,
        reason = "keep the luma downsample inside the selected SIMD scope"
    )]
    #[inline(always)]
    fn run_mode<S: Simd, const MODE: u8>(self, simd: S) -> Result<()> {
        let source_width = self.source.width();
        let row_slice = |index: usize| {
            self.source
                .row(index)
                .ok_or(ReconError::WienerNsFilterOutputTooSmall {
                    expected: source_width,
                    actual: 0,
                })
        };
        let Some(bounds) = self.clipped else {
            let scale_y = self.scale_y as usize;
            for (r, output) in self.output.chunks_exact_mut(self.output_stride).enumerate() {
                let top = row_slice(scale_y * r)?;
                let bottom = if mode_blends_rows::<MODE>() {
                    row_slice(2 * r + 1)?
                } else {
                    top
                };
                downsample_luma_row::<S, T, MODE>(simd, output, top, bottom)?;
            }
            return Ok(());
        };
        let middle_len = bounds.end.checked_sub(bounds.start).ok_or(
            ReconError::LoopRestorationSourceInvalidBounds {
                field: "Wiener NS chroma clipped luma span",
            },
        )?;
        let step = mode_step::<MODE>();
        let span = bounds.start * step..bounds.end * step;
        for (row, output) in self.output.chunks_exact_mut(self.output_stride).enumerate() {
            let luma_y = bounds
                .luma_origin_y
                .checked_add(
                    isize::try_from(row)
                        .map_err(|_| ReconError::ArithmeticOverflow {
                            context: "Wiener NS chroma padded luma y",
                        })?
                        .saturating_mul(self.scale_y),
                )
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "Wiener NS chroma padded luma y",
                })?
                .clamp(0, bounds.luma_last_y);
            let source_y = usize::try_from(luma_y - bounds.luma_origin_y).map_err(|_| {
                ReconError::ArithmeticOverflow {
                    context: "Wiener NS chroma padded luma source y",
                }
            })?;
            let top_row = row_slice(source_y)?;
            let bottom_row = if mode_blends_rows::<MODE>() {
                row_slice(source_y + 1)?
            } else {
                top_row
            };
            let (head, rest) = output.split_at_mut(bounds.start);
            let (middle, tail) = rest.split_at_mut(middle_len);
            if !head.is_empty() {
                head.fill(clamped_edge_sample::<S, T, MODE>(
                    simd,
                    top_row,
                    bottom_row,
                    bounds.luma_start_x,
                    bounds.luma_origin_x,
                )?);
            }
            if !middle.is_empty() {
                let top =
                    top_row
                        .get(span.clone())
                        .ok_or(ReconError::WienerNsFilterOutputTooSmall {
                            expected: span.end,
                            actual: top_row.len(),
                        })?;
                let bottom = if mode_blends_rows::<MODE>() {
                    bottom_row.get(span.clone()).ok_or(
                        ReconError::WienerNsFilterOutputTooSmall {
                            expected: span.end,
                            actual: bottom_row.len(),
                        },
                    )?
                } else {
                    top
                };
                downsample_luma_row::<S, T, MODE>(simd, middle, top, bottom)?;
            }
            if !tail.is_empty() {
                tail.fill(clamped_edge_sample::<S, T, MODE>(
                    simd,
                    top_row,
                    bottom_row,
                    bounds.luma_last_x,
                    bounds.luma_origin_x,
                )?);
            }
        }
        Ok(())
    }
}

fn clamped_edge_sample<S: Simd, T: ReconSample, const MODE: u8>(
    simd: S,
    top_row: &[T],
    bottom_row: &[T],
    luma_x: isize,
    luma_origin_x: isize,
) -> Result<u16> {
    let source_x = luma_x
        .checked_sub(luma_origin_x)
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma source x",
        })?;
    let need = 1 + usize::from(MODE == MODE_BLEND_BOX);
    let end = source_x
        .checked_add(need)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma padded luma source x",
        })?;
    let top = top_row
        .get(source_x..end)
        .ok_or(ReconError::WienerNsFilterOutputTooSmall {
            expected: end,
            actual: top_row.len(),
        })?;
    let bottom = if mode_blends_rows::<MODE>() {
        bottom_row
            .get(source_x..end)
            .ok_or(ReconError::WienerNsFilterOutputTooSmall {
                expected: end,
                actual: bottom_row.len(),
            })?
    } else {
        top
    };
    let mut out = [0u16; 1];
    downsample_luma_row::<S, T, MODE>(simd, &mut out, top, bottom)?;
    Ok(out[0])
}

#[expect(
    clippy::inline_always,
    reason = "keep the luma row downsample inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_row<S: Simd, T: ReconSample, const MODE: u8>(
    simd: S,
    output: &mut [u16],
    top: &[T],
    bottom: &[T],
) -> Result<()> {
    let expected = if output.len() == 1 {
        1 + usize::from(MODE == MODE_BLEND_BOX)
    } else {
        output.len() * mode_step::<MODE>()
    };
    if top.len() < expected {
        return Err(ReconError::WienerNsFilterOutputTooSmall {
            expected,
            actual: top.len(),
        });
    }
    if mode_blends_rows::<MODE>() && bottom.len() < expected {
        return Err(ReconError::WienerNsFilterOutputTooSmall {
            expected,
            actual: bottom.len(),
        });
    }
    if let (Some(top), Some(bottom)) = (T::u16_slice(top), T::u16_slice(bottom)) {
        downsample_luma_simd::<S, u16, MODE>(simd, output, top, bottom);
        return Ok(());
    }
    if let (Some(top), Some(bottom)) = (T::u8_slice(top), T::u8_slice(bottom)) {
        downsample_luma_simd::<S, u8, MODE>(simd, output, top, bottom);
        return Ok(());
    }
    Err(ReconError::SampleValueUnsupportedStorage {
        sample_type: T::TYPE_NAME,
        value: 0,
        max: T::MAX_VALUE,
    })
}

#[expect(
    clippy::inline_always,
    reason = "keep the 16-lane luma downsample inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_group<S: Simd, T: LumaSimdSource, const MODE: u8>(
    simd: S,
    top0: &[T; 16],
    top1: &[T; 16],
    bot0: &[T; 16],
    bot1: &[T; 16],
) -> u16x16<S> {
    let a = T::widen16(simd, top0);
    if MODE == MODE_COPY {
        return a;
    }
    let b = T::widen16(simd, top1);
    if MODE == MODE_PICK_EVEN {
        return a.deinterleave(b).0;
    }
    let c = T::widen16(simd, bot0);
    let d = T::widen16(simd, bot1);
    let (even, odd) = (a + c).deinterleave(b + d);
    if MODE == MODE_BLEND_VERTICAL {
        even >> 1
    } else {
        (even + odd) >> 2
    }
}

#[cold]
#[expect(
    clippy::inline_always,
    reason = "keep the short-row luma downsample inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_short<S: Simd, T: LumaSimdSource, const MODE: u8>(
    simd: S,
    output: &mut [u16],
    top: &[T],
    bottom: &[T],
) {
    let len = output.len();
    let max_src = len * mode_step::<MODE>();
    let top_pad: [T; 32] = crate::sample_range::zero_padded_group(&top[..max_src.min(top.len())]);
    let bot_pad: [T; 32] = if mode_blends_rows::<MODE>() {
        crate::sample_range::zero_padded_group(&bottom[..max_src.min(bottom.len())])
    } else {
        [T::default(); 32]
    };
    let (t, _) = top_pad.as_chunks::<16>();
    let (b, _) = bot_pad.as_chunks::<16>();
    let mut lanes = [0u16; 16];
    downsample_luma_group::<S, T, MODE>(simd, &t[0], &t[1], &b[0], &b[1]).store_array(&mut lanes);
    output.copy_from_slice(&lanes[..len]); // splot-copy-ok: publish a short downsampled luma span
}

/// Sixteen outputs per step over full groups and one overlapping final group;
/// shorter spans run one zero-padded 16-lane vector step.
#[expect(
    clippy::inline_always,
    reason = "keep the luma downsample loop inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_simd<S: Simd, T: LumaSimdSource, const MODE: u8>(
    simd: S,
    output: &mut [u16],
    top: &[T],
    bottom: &[T],
) {
    let len = output.len();
    if len == 0 {
        return;
    }
    if len < 16 {
        downsample_luma_short::<S, T, MODE>(simd, output, top, bottom);
        return;
    }
    let step = mode_step::<MODE>();
    let last = len - 16;
    for chunk in 0..len.div_ceil(16) {
        let col = (16 * chunk).min(last);
        let Some(slot) = output
            .get_mut(col..)
            .and_then(<[u16]>::first_chunk_mut::<16>)
        else {
            return;
        };
        let Some(top0) = top.get(col * step..).and_then(<[T]>::first_chunk::<16>) else {
            return;
        };
        let top1 = if MODE == MODE_COPY {
            top0
        } else {
            let Some(t1) = top
                .get(col * step + 16..)
                .and_then(<[T]>::first_chunk::<16>)
            else {
                return;
            };
            t1
        };
        let (bot0, bot1) = if mode_blends_rows::<MODE>() {
            let (Some(b0), Some(b1)) = (
                bottom.get(col * step..).and_then(<[T]>::first_chunk::<16>),
                bottom
                    .get(col * step + 16..)
                    .and_then(<[T]>::first_chunk::<16>),
            ) else {
                return;
            };
            (b0, b1)
        } else {
            (top0, top1)
        };
        downsample_luma_group::<S, T, MODE>(simd, top0, top1, bot0, bot1).store_array(slot);
    }
}

const WIENER_NS_CONFIG_UV_PAIRS: [(isize, isize, usize); WIENER_NS_CHROMA_COEFF_SLOTS] = [
    (1, 0, 0),
    (0, 1, 1),
    (1, 1, 2),
    (-1, 1, 3),
    (2, 0, 4),
    (0, 2, 5),
];

trait ChromaOutputSample: ReconSample {
    fn from_clamped_u16(value: u16) -> Self;

    fn write_lanes<const LANES: usize>(output: &mut [Self], values: [u16; LANES]) {
        for (output, value) in output.iter_mut().zip(values) {
            *output = Self::from_clamped_u16(value);
        }
    }
}

impl ChromaOutputSample for u16 {
    fn from_clamped_u16(value: u16) -> Self {
        value
    }

    fn write_lanes<const LANES: usize>(output: &mut [Self], values: [u16; LANES]) {
        output.copy_from_slice(&values); // splot-copy-ok: publish SIMD chroma Wiener NS samples
    }
}

impl ChromaOutputSample for u8 {
    fn from_clamped_u16(value: u16) -> Self {
        value as u8
    }
}

/// The samples of padded `rows` from the tap at `(dy, dx)` of output sample
/// `(r, c)`.
#[inline]
fn padded_tap<'a, S>(
    rows: &[&'a [S]],
    r: usize,
    c: usize,
    dy: isize,
    dx: isize,
) -> Option<&'a [S]> {
    let radius = WIENER_NS_CHROMA_TAP_RADIUS;
    rows.get(r + radius.wrapping_add_signed(dy))?
        .get(c + radius.wrapping_add_signed(dx)..)
}

struct FilterChromaOp<'a, O, T> {
    output: &'a mut [O],
    params: &'a WienerNsChromaFilter<'a>,
    chroma: &'a [&'a [T]],
    luma_ds: &'a [&'a [u16]],
    max_sample: u16,
}

impl<O: ChromaOutputSample, T: ReconSample + LumaSimdSource> LrSimdOp<()>
    for FilterChromaOp<'_, O, T>
{
    #[inline]
    fn run<S: Simd>(self, simd: S) {
        filter_chroma_rows(
            simd,
            self.output,
            self.params,
            self.chroma,
            self.luma_ds,
            self.max_sample,
        );
    }
}

/// Filters every output row in 16-lane groups, finishing each row's last
/// few samples with the scalar kernel.
fn filter_chroma_padded_simd<
    L: LrBackend,
    O: ChromaOutputSample,
    T: ReconSample + LumaSimdSource,
>(
    backend: L,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    max_sample: u16,
) {
    #[cfg(target_arch = "x86_64")]
    let narrow_done = match backend.avx2_token() {
        Some(token) if (8..16).contains(&params.width) => {
            let luma = luma_ds;
            let vectors = &avx2::pair_vectors(token, params.coeffs);
            if let Some(chroma) = T::u8_table(chroma) {
                filter_chroma_narrow(token, output, params, chroma, luma, vectors, max_sample)
            } else if let Some(chroma) = T::u16_table(chroma) {
                filter_chroma_narrow(token, output, params, chroma, luma, vectors, max_sample)
            } else {
                false
            }
        }
        _ => false,
    };
    #[cfg(not(target_arch = "x86_64"))]
    let narrow_done = false;
    if narrow_done {
        return;
    }
    if params.width >= 16
        && filter_chroma_block(backend, output, params, chroma, luma_ds, max_sample)
    {
        return;
    }
    backend.run(FilterChromaOp {
        output,
        params,
        chroma,
        luma_ds,
        max_sample,
    });
}

#[inline]
fn filter_chroma_rows<S: Simd, O: ChromaOutputSample, T: ReconSample + LumaSimdSource>(
    simd: S,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    max_sample: u16,
) {
    let reads_luma = params.reads_luma();
    if params.width < 16 {
        filter_chroma_lanes8(simd, output, params, chroma, luma_ds, max_sample);
        return;
    }
    for r in 0..params.height {
        let output = &mut output[r * params.output_stride..][..params.width];
        let mut c = 0;
        while c < params.width {
            c = c.min(params.width - 16);
            let load_chroma = |dy: isize, dx: isize| -> i16x16<S> {
                padded_tap(chroma, r, c, dy, dx)
                    .and_then(<[T]>::first_chunk::<16>)
                    .map_or_else(
                        || i16x16::splat(simd, 0),
                        |lanes| T::widen16(simd, lanes).bitcast(),
                    )
            };
            let load_luma = |dy: isize, dx: isize| -> i16x16<S> {
                padded_tap(luma_ds, r, c, dy, dx)
                    .and_then(<[u16]>::first_chunk::<16>)
                    .map_or_else(
                        || i16x16::splat(simd, 0),
                        |lanes| u16x16::load_array_ref(simd, lanes).bitcast(),
                    )
            };
            let center = load_chroma(0, 0);
            let round = i32x4::splat(simd, 1 << (WIENER_NS_PREC_BITS - 1));
            let (c_lo, c_hi) = simd.split_i16x16(center);
            let w_center = i16x8::splat(simd, 1 << WIENER_NS_PREC_BITS);
            let (c0, c1) = c_lo.widening_mul(w_center);
            let (c2, c3) = c_hi.widening_mul(w_center);
            let mut sums = [c0 + round, c1 + round, c2 + round, c3 + round];
            let mut add_term = |a: i16x16<S>, coeff: i16| {
                let w = i16x8::splat(simd, coeff);
                let (a_lo, a_hi) = simd.split_i16x16(a);
                let (p0, p1) = a_lo.widening_mul(w);
                let (p2, p3) = a_hi.widening_mul(w);
                sums[0] += p0;
                sums[1] += p1;
                sums[2] += p2;
                sums[3] += p3;
            };
            let twice_center = center + center;
            for &(dy, dx, coeff_index) in &WIENER_NS_CONFIG_UV_PAIRS {
                let coeff = params.coeffs[coeff_index];
                if coeff != 0 {
                    add_term(
                        load_chroma(dy, dx) + load_chroma(-dy, -dx) - twice_center,
                        coeff,
                    );
                }
            }
            if reads_luma {
                let luma_center = load_luma(0, 0);
                for (j, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                    let coeff = params.coeffs[j + WIENER_NS_CHROMA_COEFF_SLOTS];
                    if coeff != 0 {
                        add_term(load_luma(dy, dx) - luma_center, coeff);
                    }
                }
            }
            let sums = [
                simd.combine_i32x4(sums[0], sums[1]),
                simd.combine_i32x4(sums[2], sums[3]),
            ];
            let (zero, max) = (
                i32x8::splat(simd, 0),
                i32x8::splat(simd, i32::from(max_sample)),
            );
            let [low, high] = sums.map(|sum| (sum >> WIENER_NS_PREC_BITS).clamp(zero, max));
            let values: u16x16<S> = low.narrow(high).bitcast();
            O::write_lanes::<16>(&mut output[c..c + 16], values.into());
            c += 16;
        }
    }
}

/// [`filter_chroma_rows`] for a whole block at least 16 samples wide with the
/// architecture's block kernel, where it has one; returns `false`, the rows
/// left to the group kernel, otherwise.
#[inline]
fn filter_chroma_block<L: LrBackend, O: ChromaOutputSample, T: ReconSample + LumaSimdSource>(
    backend: L,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> bool {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        let size = (params.width, params.height);
        let weights = (params.coeffs, params.reads_luma());
        if let (Some(chroma), Some(output)) = (T::u16_table(chroma), O::u16_slice_mut(output)) {
            let output = (output, params.output_stride);
            return neon::filter_block(t, output, size, chroma, luma, weights, max_sample);
        }
        if let (Some(chroma), Some(output)) = (T::u8_table(chroma), O::u8_slice_mut(output)) {
            let output = (output, params.output_stride);
            return neon::filter_block_bytes(t, output, size, chroma, luma, weights, max_sample);
        }
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let size = (params.width, params.height);
        let pairs = (&avx2::pair_vectors(t, params.coeffs), params.reads_luma());
        let target = (output, params.output_stride);
        if let Some(chroma) = T::u8_table(chroma) {
            let planes = (chroma, luma);
            return avx2::filter_block(t, target, size, planes, pairs, max_sample);
        }
        if let Some(chroma) = T::u16_table(chroma) {
            let planes = (chroma, luma);
            return avx2::filter_block(t, target, size, planes, pairs, max_sample);
        }
        return false;
    }
    let _ = (backend, output, params, chroma, luma, max_sample);
    false
}

/// [`filter_chroma_rows`] for a block 8 to 15 samples wide: two rows per
/// vector, the last 8 columns overlapping the first when the width is not 8.
/// Returns `false`, having written nothing, when a window is short.
#[cfg(target_arch = "x86_64")]
fn filter_chroma_narrow<O: ChromaOutputSample, S: avx2::Sample>(
    token: fearless_simd::Avx2,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[S]],
    luma_ds: &[&[u16]],
    vectors: &avx2::PairVectors,
    max_sample: u16,
) -> bool {
    splot_core::in_scope!(token, {
        let reads_luma = params.reads_luma();
        let window = {
            #[inline(always)]
            |r: usize, c: usize| {
                let chroma = avx2::half_window(chroma.get(r..)?, c)?;
                let luma = if reads_luma {
                    avx2::half_window(luma_ds.get(r..)?, c)?
                } else {
                    avx2::NO_HALF_LUMA
                };
                Some((chroma, luma))
            }
        };
        let columns = [0, params.width - 8];
        let rows = params.height;
        let all_present = (0..rows).all(|r| columns.iter().all(|&c| window(r, c).is_some()));
        let output_fits = output.len() >= (rows - 1) * params.output_stride + params.width;
        if !all_present || !output_fits {
            return false;
        }
        for first in (0..rows).step_by(2) {
            let second = (first + 1).min(rows - 1);
            for c in columns {
                let (Some(a), Some(b)) = (window(first, c), window(second, c)) else {
                    return false;
                };
                let values = S::filter8x2(
                    token,
                    [&a.0, &b.0],
                    [&a.1, &b.1],
                    vectors,
                    reads_luma,
                    max_sample,
                );
                let (low, high) = values.split_at(8);
                O::write_lanes::<8>(
                    &mut output[first * params.output_stride + c..][..8],
                    low.try_into().unwrap_or([0; 8]),
                );
                O::write_lanes::<8>(
                    &mut output[second * params.output_stride + c..][..8],
                    high.try_into().unwrap_or([0; 8]),
                );
            }
        }
        true
    })
}

/// [`filter_chroma_rows`] for a block narrower than 16 samples: 8-lane
/// groups, the last one of a row overlapping the one before it, or one group
/// whose lanes past a block narrower than 8 are discarded. A group whose
/// source is not a whole `u16` window reads a zero-padded `u16` copy.
fn filter_chroma_lanes8<S: Simd, O: ChromaOutputSample, T: ReconSample + LumaSimdSource>(
    simd: S,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    max_sample: u16,
) {
    let reads_luma = params.reads_luma();
    let weights = lanes8::weights(simd, params.coeffs);
    let last = params.width.saturating_sub(8);
    let (mut chroma_copy, mut luma_copy) = ([[0; lanes8::REACH]; 5], [[0; lanes8::REACH]; 5]);
    for r in 0..params.height {
        let output = &mut output[r * params.output_stride..][..params.width];
        let mut c = 0;
        while c < params.width {
            c = c.min(last);
            let chroma_rows = chroma.get(r..).unwrap_or_default();
            let chroma = match T::u16_table(chroma_rows).and_then(|rows| lanes8::window(rows, c)) {
                Some(window) => window,
                None => lanes8::padded_window(simd, chroma_rows, c, &mut chroma_copy),
            };
            let luma = if reads_luma {
                let rows = luma_ds.get(r..).unwrap_or_default();
                match lanes8::window(rows, c) {
                    Some(window) => window,
                    None => lanes8::padded_window(simd, rows, c, &mut luma_copy),
                }
            } else {
                chroma
            };
            let values = lanes8::filter8(simd, &chroma, &luma, &weights, reads_luma, max_sample);
            match output.get_mut(c..c + 8) {
                Some(output) => O::write_lanes::<8>(output, values),
                None => {
                    for (slot, value) in output[c..].iter_mut().zip(values) {
                        *slot = O::from_clamped_u16(value);
                    }
                }
            }
            c += 8;
        }
    }
}

/// The scalar oracle of the padded chroma filter.
#[cfg(test)]
fn filter_chroma_padded_u16_scalar<O: ChromaOutputSample, T: ReconSample>(
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    max_sample: u16,
) {
    for r in 0..params.height {
        let output = &mut output[r * params.output_stride..][..params.width];
        for (c, slot) in output.iter_mut().enumerate() {
            *slot = O::from_clamped_u16(filter_chroma_padded_sample(
                params, chroma, luma_ds, r, c, max_sample,
            ));
        }
    }
}

#[cfg(test)]
fn filter_chroma_padded_sample<T: ReconSample>(
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    r: usize,
    c: usize,
    max_sample: u16,
) -> u16 {
    let at = |dy: isize, dx: isize| {
        let radius = WIENER_NS_CHROMA_TAP_RADIUS;
        (
            r + radius.wrapping_add_signed(dy),
            c + radius.wrapping_add_signed(dx),
        )
    };
    let tap = |rows: &[&[T]], dy, dx| {
        let (row, col) = at(dy, dx);
        i32::from(rows[row][col].to_u16())
    };
    let center = tap(chroma, 0, 0);
    let mut sum = center << WIENER_NS_PREC_BITS;
    for &(dy, dx, coeff_index) in &WIENER_NS_CONFIG_UV {
        sum += (tap(chroma, dy, dx) - center) * i32::from(params.coeffs[coeff_index]);
    }
    if params.reads_luma() {
        let luma_tap = |dy, dx| {
            let (row, col) = at(dy, dx);
            i32::from(luma_ds[row][col])
        };
        let luma_center = luma_tap(0, 0);
        for (tap_index, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
            let coeff = i32::from(params.coeffs[tap_index + WIENER_NS_CHROMA_COEFF_SLOTS]);
            if coeff != 0 {
                let tap = luma_tap(dy, dx);
                sum += (tap - luma_center) * coeff;
            }
        }
    }
    round2_i32(sum, WIENER_NS_PREC_BITS).clamp(0, i32::from(max_sample)) as u16
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ChromaFilterContext {
    sample_count: usize,
    luma_start_x: isize,
    luma_last_x: isize,
    luma_last_y: isize,
    subsampling_x: u8,
    subsampling_y: u8,
    cfl_ds_filter_index: usize,
}

fn validate_chroma_params(
    output_len: usize,
    params: &WienerNsChromaFilter<'_>,
) -> Result<ChromaFilterContext> {
    if params.width == 0 {
        return Err(ReconError::ZeroDimension {
            field: "wiener NS chroma filter width",
        });
    }
    if params.height == 0 {
        return Err(ReconError::ZeroDimension {
            field: "wiener NS chroma filter height",
        });
    }
    if params.output_stride < params.width {
        return Err(ReconError::WienerNsFilterOutputStrideTooSmall {
            stride_samples: params.output_stride,
            width: params.width,
        });
    }

    let sample_count =
        params
            .width
            .checked_mul(params.height)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "Wiener NS chroma filter sample count",
            })?;
    let expected = (params.height - 1)
        .checked_mul(params.output_stride)
        .and_then(|prefix| prefix.checked_add(params.width))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma filter output length",
        })?;
    if output_len < expected {
        return Err(ReconError::WienerNsFilterOutputTooSmall {
            expected,
            actual: output_len,
        });
    }
    if params.subsampling_x > 1 || params.subsampling_y > 1 {
        return Err(ReconError::LoopRestorationSourceInvalidSubsampling {
            subsampling_x: params.subsampling_x,
            subsampling_y: params.subsampling_y,
        });
    }
    if params.luma_start_x > params.luma_end_x {
        return Err(ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma x range",
        });
    }
    if params.cfl_ds_filter_index > 3 {
        return Err(ReconError::WienerNsFilterInvalidCflDsFilterIndex {
            index: params.cfl_ds_filter_index,
        });
    }

    let luma_last_x = params
        .luma_end_x
        .checked_sub(usize::from(params.subsampling_x))
        .ok_or(ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma last x",
        })?;
    if params.luma_start_x > luma_last_x {
        return Err(ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma x clip range",
        });
    }
    let luma_rows = params
        .mi_rows
        .checked_mul(MI_SIZE)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma rows",
        })?;
    let luma_last_y = luma_rows
        .checked_sub(1)
        .and_then(|value| value.checked_sub(usize::from(params.subsampling_y)))
        .ok_or(ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma last y",
        })?;

    let mut cfl_ds_filter_index = params.cfl_ds_filter_index;
    if cfl_ds_filter_index == 3 {
        cfl_ds_filter_index = 0;
    }

    Ok(ChromaFilterContext {
        sample_count,
        luma_start_x: checked_isize(params.luma_start_x, "Wiener NS chroma luma start x")?,
        luma_last_x: checked_isize(luma_last_x, "Wiener NS chroma luma last x")?,
        luma_last_y: checked_isize(luma_last_y, "Wiener NS chroma luma last y")?,
        subsampling_x: params.subsampling_x,
        subsampling_y: params.subsampling_y,
        cfl_ds_filter_index: usize::from(cfl_ds_filter_index),
    })
}

/// Memoized § 7.20.3 `get_luma_sample` values keyed by chroma coordinate.
///
/// Adjacent chroma samples tap the same downsampled-luma positions up to 13
/// times each; the cache resolves each position once. Entries are computed
/// lazily on first read, so which positions reach the luma source — and the
/// first out-of-range read that errors — match uncached filtering exactly.
#[cfg(test)]
struct LumaDsCache {
    values: Vec<Option<u16>>,
    origin_x: isize,
    origin_y: isize,
    width: usize,
}

#[cfg(test)]
impl LumaDsCache {
    fn new(params: &WienerNsChromaFilter<'_>) -> Result<Self> {
        const CONTEXT: &str = "Wiener NS chroma luma cache geometry";
        let width = params
            .width
            .checked_add(2 * WIENER_NS_CHROMA_TAP_RADIUS)
            .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
        let height = params
            .height
            .checked_add(2 * WIENER_NS_CHROMA_TAP_RADIUS)
            .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
        let cells = width
            .checked_mul(height)
            .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
        let radius = WIENER_NS_CHROMA_TAP_RADIUS as isize;
        let origin_x = checked_isize(params.x, CONTEXT)?
            .checked_sub(radius)
            .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
        let origin_y = checked_isize(params.y, CONTEXT)?
            .checked_sub(radius)
            .ok_or(ReconError::ArithmeticOverflow { context: CONTEXT })?;
        Ok(Self {
            values: vec![None; cells],
            origin_x,
            origin_y,
            width,
        })
    }

    fn slot(&mut self, x: isize, y: isize) -> Option<&mut Option<u16>> {
        let col = usize::try_from(x.checked_sub(self.origin_x)?).ok()?;
        let row = usize::try_from(y.checked_sub(self.origin_y)?).ok()?;
        if col >= self.width {
            return None;
        }
        let index = row.checked_mul(self.width)?.checked_add(col)?;
        self.values.get_mut(index)
    }

    fn get_or_compute<T, F>(
        &mut self,
        context: &ChromaFilterContext,
        x: isize,
        y: isize,
        max_sample: u16,
        luma_source_sample: &mut F,
    ) -> Result<u16>
    where
        T: ReconSample,
        F: FnMut(isize, isize) -> T,
    {
        let Some(slot) = self.slot(x, y) else {
            return get_luma_sample(context, x, y, max_sample, luma_source_sample);
        };
        if let Some(value) = *slot {
            return Ok(value);
        }
        let value = get_luma_sample(context, x, y, max_sample, luma_source_sample)?;
        *slot = Some(value);
        Ok(value)
    }
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
fn filter_chroma_sample<T, C, L>(
    params: &WienerNsChromaFilter<'_>,
    context: &ChromaFilterContext,
    x: isize,
    y: isize,
    max_sample: u16,
    chroma_source_sample: &mut C,
    luma_source_sample: &mut L,
    luma_ds: &mut LumaDsCache,
) -> Result<T>
where
    T: ReconSample,
    C: FnMut(isize, isize) -> T,
    L: FnMut(isize, isize) -> T,
{
    let m = validated_source_sample(chroma_source_sample, x, y, max_sample)?;

    let mut s = i32::from(m) << WIENER_NS_PREC_BITS;
    for &(dy, dx, coeff_index) in &WIENER_NS_CONFIG_UV {
        let tap_x = offset_coord(x, dx, "Wiener NS chroma tap x")?;
        let tap_y = offset_coord(y, dy, "Wiener NS chroma tap y")?;
        let tap = validated_source_sample(chroma_source_sample, tap_x, tap_y, max_sample)?;
        let diff = i32::from(tap) - i32::from(m);
        s += diff * i32::from(params.coeffs[coeff_index]);
    }

    if params.reads_luma() {
        let m_luma = luma_ds.get_or_compute(context, x, y, max_sample, luma_source_sample)?;
        for (tap_index, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
            let coeff = params.coeffs[tap_index + WIENER_NS_CHROMA_COEFF_SLOTS];
            if coeff == 0 {
                continue;
            }
            let tap_x = offset_coord(x, dx, "Wiener NS chroma luma tap x")?;
            let tap_y = offset_coord(y, dy, "Wiener NS chroma luma tap y")?;
            let tap_luma =
                luma_ds.get_or_compute(context, tap_x, tap_y, max_sample, luma_source_sample)?;
            let diff = i32::from(tap_luma) - i32::from(m_luma);
            s += diff * i32::from(coeff);
        }
    }

    let value = round2_i32(s, WIENER_NS_PREC_BITS).clamp(0, i32::from(max_sample));
    T::try_from_u16(value as u16)
}

/// The § 7.20.3 `get_luma_sample` value at every position of a `width x
/// height` chroma plane, from the luma plane `luma` with row stride `stride`,
/// with the frame's `subsampling`, `cfl_ds_filter_index`, `LumaEndX` (the
/// frame's last luma column, `LumaStartX = 0`) and `MiRows`.
///
/// # Errors
/// Returns [`ReconError`] for a subsampling above `1`, a filter index above
/// `3`, an empty luma range, or a luma sample outside `luma` or above
/// `max_sample`.
pub fn wiener_ns_chroma_luma_plane(
    (luma, stride): (&[u16], usize),
    (width, height): (usize, usize),
    (subsampling_x, subsampling_y): (u8, u8),
    cfl_ds_filter_index: u8,
    (luma_end_x, mi_rows): (usize, usize),
    max_sample: u16,
) -> Result<Vec<u16>> {
    let invalid = |field| ReconError::LoopRestorationSourceInvalidBounds { field };
    if subsampling_x > 1 || subsampling_y > 1 {
        return Err(ReconError::LoopRestorationSourceInvalidSubsampling {
            subsampling_x,
            subsampling_y,
        });
    }
    if cfl_ds_filter_index > 3 {
        return Err(ReconError::WienerNsFilterInvalidCflDsFilterIndex {
            index: cfl_ds_filter_index,
        });
    }
    let last = |end: Option<usize>, sub: u8, field| {
        end.and_then(|end| end.checked_sub(usize::from(sub)))
            .ok_or(invalid(field))
            .and_then(|value| checked_isize(value, field))
    };
    let mut context = ChromaFilterContext {
        sample_count: 0,
        luma_start_x: 0,
        luma_last_x: last(
            Some(luma_end_x),
            subsampling_x,
            "Wiener NS chroma luma last x",
        )?,
        luma_last_y: last(
            (mi_rows * MI_SIZE).checked_sub(1),
            subsampling_y,
            "Wiener NS chroma luma last y",
        )?,
        subsampling_x,
        subsampling_y,
        cfl_ds_filter_index: usize::from(cfl_ds_filter_index % 3),
    };
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let mode = downsample_mode(subsampling_x, subsampling_y, context.cfl_ds_filter_index);
    let max_x = checked_isize(width - 1, "Wiener NS chroma x")?
        .checked_mul(1isize << u32::from(subsampling_x))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma x",
        })?
        .min(context.luma_last_x);
    let max_y = checked_isize(height - 1, "Wiener NS chroma y")?
        .checked_mul(1isize << u32::from(subsampling_y))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma y",
        })?
        .min(context.luma_last_y);
    context.luma_last_x = max_x;
    context.luma_last_y = max_y;
    let active_cols = (max_x as usize)
        .checked_add(1 + usize::from(mode == MODE_BLEND_BOX))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma width",
        })?;
    let active_rows = (max_y as usize)
        .checked_add(1 + usize::from(mode_blends_rows_val(mode)))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma height",
        })?;
    let needed = (active_rows - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(active_cols))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma luma plane length",
        })?;
    if stride < active_cols || luma.len() < needed {
        return Err(invalid("Wiener NS chroma luma plane"));
    }
    let plane_len = width
        .checked_mul(height)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "Wiener NS chroma plane length",
        })?;
    let mut plane = vec![0; plane_len];
    let rows = StridedSource {
        samples: luma,
        stride,
        width: active_cols,
    };
    let backend = crate::auto_backend().ok_or(ReconError::ArithmeticOverflow {
        context: "Wiener NS chroma SIMD backend",
    })?;
    validate_luma_samples(backend, rows, active_rows, max_sample)?;
    downsample_luma_window(backend, &mut plane, width, rows, (0, 0), &context)?;
    Ok(plane)
}

#[cfg(test)]
fn get_luma_sample<T, F>(
    context: &ChromaFilterContext,
    x: isize,
    y: isize,
    max_sample: u16,
    luma_source_sample: &mut F,
) -> Result<u16>
where
    T: ReconSample,
    F: FnMut(isize, isize) -> T,
{
    let x = scale_coord(x, context.subsampling_x, "Wiener NS chroma luma sample x")?;
    let y = scale_coord(y, context.subsampling_y, "Wiener NS chroma luma sample y")?;
    let x = x.clamp(context.luma_start_x, context.luma_last_x);
    let y = y.clamp(0, context.luma_last_y);

    if context.subsampling_x == 1 && context.subsampling_y == 1 && context.cfl_ds_filter_index <= 1
    {
        let mut sum = 0u16;
        for (dy, row) in WIENER_FILTERS_420[context.cfl_ds_filter_index]
            .iter()
            .enumerate()
        {
            for (dx, &weight) in row.iter().enumerate() {
                let sample_x = offset_coord(x, dx as isize, "Wiener NS chroma luma filter x")?;
                let sample_y = offset_coord(y, dy as isize, "Wiener NS chroma luma filter y")?;
                let value =
                    validated_source_sample(luma_source_sample, sample_x, sample_y, max_sample)?;
                sum = sum
                    .checked_add(weight * value)
                    .ok_or(ReconError::ArithmeticOverflow {
                        context: "Wiener NS chroma luma filter sum",
                    })?;
            }
        }
        Ok(sum >> 2)
    } else {
        validated_source_sample(luma_source_sample, x, y, max_sample)
    }
}

#[cfg(test)]
fn block_coord(base: usize, offset: usize, context: &'static str) -> Result<isize> {
    let value = base
        .checked_add(offset)
        .ok_or(ReconError::ArithmeticOverflow { context })?;
    checked_isize(value, context)
}

fn checked_isize(value: usize, context: &'static str) -> Result<isize> {
    isize::try_from(value).map_err(|_| ReconError::ArithmeticOverflow { context })
}

#[cfg(test)]
fn offset_coord(value: isize, offset: isize, context: &'static str) -> Result<isize> {
    value
        .checked_add(offset)
        .ok_or(ReconError::ArithmeticOverflow { context })
}

#[cfg(test)]
fn scale_coord(value: isize, shift: u8, context: &'static str) -> Result<isize> {
    match shift {
        0 => Ok(value),
        1 => value
            .checked_mul(2)
            .ok_or(ReconError::ArithmeticOverflow { context }),
        _ => Err(ReconError::ArithmeticOverflow { context }),
    }
}

#[cfg(test)]
#[path = "wienerns_chroma_filter_tests.rs"]
mod tests;

/// The 8-lane kernel of [`filter_chroma_lanes8`], with only `fearless_simd`
/// operations: each tap term widens into `i32` lanes by its coefficient.
mod lanes8 {
    use fearless_simd::{Simd, SimdIntWiden, i16x8, i32x4, prelude::*, u8x16, u16x8};

    use crate::ReconSample;

    use super::{
        WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
        WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS, WIENER_NS_PREC_BITS,
    };

    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    pub(super) const REACH: usize = 8 + 2 * R;
    const TERMS: usize = WIENER_NS_CHROMA_COEFF_SLOTS + WIENER_NS_CONFIG_UV.len();

    /// The padded rows of one 8-sample group: row `R + dy` from column
    /// `R + dx` holds the taps at offset `(dy, dx)`.
    pub(super) type Window<'a> = [&'a [u16; REACH]; 2 * R + 1];

    /// The [`Window`] from column `c` of `rows`.
    #[inline]
    pub(super) fn window<'a>(rows: &[&'a [u16]], c: usize) -> Option<Window<'a>> {
        let row = |dy: usize| rows.get(dy)?.get(c..)?.first_chunk::<REACH>();
        Some([row(0)?, row(1)?, row(2)?, row(3)?, row(4)?])
    }

    /// The [`Window`] of `rows` from column `c` as [`window`] reads it,
    /// widened into `copy` and zero past the end of each row.
    #[inline]
    pub(super) fn padded_window<'c, S: Simd, T: ReconSample>(
        simd: S,
        rows: &[&[T]],
        c: usize,
        copy: &'c mut [[u16; REACH]; 2 * R + 1],
    ) -> Window<'c> {
        for (dy, row) in copy.iter_mut().enumerate() {
            let source = rows
                .get(dy)
                .and_then(|row| row.get(c..))
                .unwrap_or_default();
            let source = &source[..source.len().min(REACH)];
            *row = [0; REACH];
            if let Some(source) = T::u16_slice(source) {
                row[..source.len()].copy_from_slice(source); // splot-copy-ok: zero-padded window row
            } else if let Some(source) = T::u8_slice(source) {
                let mut bytes = [0u8; 16];
                bytes[..source.len()].copy_from_slice(source); // splot-copy-ok: zero-padded window row
                let (low, high) = simd.widen_u8x16(u8x16::load_array(simd, bytes));
                let wide: [u16; 16] = simd.combine_u16x8(low, high).into();
                row.copy_from_slice(&wide[..REACH]); // splot-copy-ok: zero-padded window row
            }
        }
        copy.each_ref()
    }

    #[inline]
    fn at<'a>(window: &Window<'a>, dy: isize, dx: isize) -> &'a [u16; 8] {
        window[R.wrapping_add_signed(dy)][R.wrapping_add_signed(dx)..]
            .first_chunk::<8>()
            .unwrap_or(&[0; 8])
    }

    /// The coefficient of each chroma tap pair, then of each luma tap.
    #[inline]
    pub(super) fn weights<S: Simd>(
        simd: S,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
    ) -> [i16x8<S>; TERMS] {
        core::array::from_fn(|term| {
            let coeff = match WIENER_NS_CONFIG_UV_PAIRS.get(term) {
                Some(&(_, _, index)) => coeffs[index],
                None => coeffs[term],
            };
            i16x8::splat(simd, coeff)
        })
    }

    /// One 8-sample group of one row.
    #[inline]
    pub(super) fn filter8<S: Simd>(
        simd: S,
        chroma: &Window<'_>,
        luma: &Window<'_>,
        weights: &[i16x8<S>; TERMS],
        reads_luma: bool,
        max_sample: u16,
    ) -> [u16; 8] {
        let load = |window: &Window<'_>, dy: isize, dx: isize| -> i16x8<S> {
            u16x8::load_array_ref(simd, at(window, dy, dx)).bitcast()
        };
        let center = load(chroma, 0, 0);
        let round = i32x4::splat(simd, 1 << (WIENER_NS_PREC_BITS - 1));
        let (low, high) = center.widening_mul(i16x8::splat(simd, 1 << WIENER_NS_PREC_BITS));
        let mut sums = [low + round, high + round];
        let mut add = |term: i16x8<S>, weight: i16x8<S>| {
            let (low, high) = term.widening_mul(weight);
            sums[0] += low;
            sums[1] += high;
        };
        let twice_center = center + center;
        for (&(dy, dx, _), &weight) in WIENER_NS_CONFIG_UV_PAIRS.iter().zip(weights) {
            add(
                load(chroma, dy, dx) + load(chroma, -dy, -dx) - twice_center,
                weight,
            );
        }
        if reads_luma {
            let luma_center = load(luma, 0, 0);
            for (&(dy, dx, _), &weight) in WIENER_NS_CONFIG_UV
                .iter()
                .zip(&weights[WIENER_NS_CHROMA_COEFF_SLOTS..])
            {
                add(load(luma, dy, dx) - luma_center, weight);
            }
        }
        let (zero, max) = (i16x8::splat(simd, 0), i16x8::splat(simd, max_sample as i16));
        let [low, high] = sums.map(|sum| sum >> WIENER_NS_PREC_BITS);
        let values: u16x8<S> = simd
            .saturating_narrow_i32x4(low, high)
            .clamp(zero, max)
            .bitcast();
        values.into()
    }
}

/// The AArch64 kernel of a whole block at least 16 samples wide: rows outer,
/// 16-column groups inner, the last group of a row overlapping the one
/// before it. The 18 coefficients stay in three registers; each chroma pair
/// is `p + q - 2m` and each luma tap `l - lm` times a weight lane (one
/// `smlal` per four outputs). Validated samples of at most 10 bits keep
/// both differences in `i16` lanes; `sqrshrun` by 7 is `Round2` and the clip
/// to `0`, `umin` the clip to the maximum sample.
#[cfg(target_arch = "aarch64")]
mod neon {
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, SimdBase, SimdFrom, i16x8, u8x16, u16x8};

    use super::{
        WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
        WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS,
    };

    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    const ROWS: usize = 2 * R + 1;
    const REACH: usize = 16 + 2 * R;

    /// One plane's padded rows.
    type Plane<'a> = &'a [&'a [u16]];

    fearless_simd::kernel!(
        /// Filters the `width` x `height` block into `output`, reading
        /// `luma` only when `reads_luma`; returns `false` when a window or
        /// the output is short.
        #[inline]
        pub(super) fn filter_block(
            t: Neon,
            output: (&mut [u16], usize),
            size: (usize, usize),
            chroma: Plane<'_>,
            luma: Plane<'_>,
            weights: (&[i16; WIENER_NS_CHROMA_COEFFS], bool),
            max_sample: u16,
        ) -> bool {
            let (coeffs, reads_luma) = weights;
            if reads_luma {
                rows::<true>(t, output, size, chroma, luma, coeffs, max_sample)
            } else {
                rows::<false>(t, output, size, chroma, luma, coeffs, max_sample)
            }
        }
    );

    /// The `ROWS` rows of `plane` from row `r`, each `width + 2 * R` long.
    #[inline]
    #[target_feature(enable = "neon")]
    fn window<'a, S>(plane: &[&'a [S]], r: usize, width: usize) -> Option<[&'a [S]; ROWS]> {
        let mut rows = [&[][..]; ROWS];
        for (k, row) in rows.iter_mut().enumerate() {
            *row = plane.get(r + k)?.get(..width + 2 * R)?;
        }
        Some(rows)
    }

    /// The `REACH` columns from `c` of each of `rows`.
    #[inline]
    fn group<'a, S>(rows: &[&'a [S]; ROWS], c: usize) -> Option<[&'a [S; REACH]; ROWS]> {
        let first = rows[0].get(c..)?.first_chunk::<REACH>()?;
        let mut group = [first; ROWS];
        for (slot, row) in group.iter_mut().zip(rows) {
            *slot = row.get(c..)?.first_chunk::<REACH>()?;
        }
        Some(group)
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn rows<const LUMA: bool>(
        t: Neon,
        (output, output_stride): (&mut [u16], usize),
        (width, height): (usize, usize),
        chroma: Plane<'_>,
        luma: Plane<'_>,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
        max_sample: u16,
    ) -> bool {
        if width < 16 {
            return false;
        }
        let mut lanes = [0; 24];
        lanes[..WIENER_NS_CHROMA_COEFFS].copy_from_slice(coeffs); // splot-copy-ok: the coefficients into three weight vectors
        let weights: [int16x8_t; 3] = core::array::from_fn(|k| {
            let at = 8 * k;
            match lanes.get(at..).and_then(<[i16]>::first_chunk::<8>) {
                Some(lanes) => i16x8::load_array_ref(t, lanes).into(),
                None => vdupq_n_s16(0),
            }
        });
        let max = vdupq_n_u16(max_sample);
        let tap = |offset: isize| R.wrapping_add_signed(offset);
        for r in 0..height {
            let start = r * output_stride;
            let (Some(target), Some(chroma_rows)) = (
                output.get_mut(start..start + width),
                window(chroma, r, width),
            ) else {
                return false;
            };
            let luma_rows = if LUMA {
                match window(luma, r, width) {
                    Some(rows) => rows,
                    None => return false,
                }
            } else {
                chroma_rows
            };
            let mut c = 0;
            while c < width {
                c = c.min(width - 16);
                let (Some(chroma_group), Some(luma_group)) =
                    (group(&chroma_rows, c), group(&luma_rows, c))
                else {
                    return false;
                };
                let load = |group: &[&[u16; REACH]; ROWS], row: usize, col: usize| -> int16x8_t {
                    match group
                        .get(row)
                        .and_then(|row| row.get(col..))
                        .and_then(<[u16]>::first_chunk::<8>)
                    {
                        Some(lanes) => {
                            vreinterpretq_s16_u16(u16x8::load_array_ref(t, lanes).into())
                        }
                        None => vdupq_n_s16(0),
                    }
                };
                let center = [load(&chroma_group, R, R), load(&chroma_group, R, R + 8)];
                let mut acc = [
                    vshll_n_s16::<7>(vget_low_s16(center[0])),
                    vshll_high_n_s16::<7>(center[0]),
                    vshll_n_s16::<7>(vget_low_s16(center[1])),
                    vshll_high_n_s16::<7>(center[1]),
                ];
                let twice = center.map(|center| vaddq_s16(center, center));
                macro_rules! mac {
                    ($terms:expr, $vector:expr, $lane:expr) => {{
                        const L: i32 = $lane;
                        let w = weights[$vector];
                        let [s0, s1] = $terms;
                        acc[0] = vmlal_laneq_s16::<L>(acc[0], vget_low_s16(s0), w);
                        acc[1] = vmlal_high_laneq_s16::<L>(acc[1], s0, w);
                        acc[2] = vmlal_laneq_s16::<L>(acc[2], vget_low_s16(s1), w);
                        acc[3] = vmlal_high_laneq_s16::<L>(acc[3], s1, w);
                    }};
                }
                macro_rules! chroma_pairs {
                    ($($j:literal)*) => {$({
                        let (dy, dx, _) = WIENER_NS_CONFIG_UV_PAIRS[$j];
                        let (p, q) = ((tap(dy), tap(dx)), (tap(-dy), tap(-dx)));
                        let terms: [int16x8_t; 2] = core::array::from_fn(|h| {
                            let sum = vaddq_s16(
                                load(&chroma_group, p.0, p.1 + 8 * h),
                                load(&chroma_group, q.0, q.1 + 8 * h),
                            );
                            vsubq_s16(sum, twice[h])
                        });
                        mac!(terms, 0, WIENER_NS_CONFIG_UV_PAIRS[$j].2 as i32);
                    })*};
                }
                chroma_pairs!(0 1 2 3 4 5);
                if LUMA {
                    let luma_center = [load(&luma_group, R, R), load(&luma_group, R, R + 8)];
                    macro_rules! luma_taps {
                        ($($i:literal)*) => {$({
                            const SLOT: usize = $i + WIENER_NS_CHROMA_COEFF_SLOTS;
                            let (dy, dx, _) = WIENER_NS_CONFIG_UV[$i];
                            let terms: [int16x8_t; 2] = core::array::from_fn(|h| {
                                vsubq_s16(
                                    load(&luma_group, tap(dy), tap(dx) + 8 * h),
                                    luma_center[h],
                                )
                            });
                            mac!(terms, SLOT / 8, (SLOT % 8) as i32);
                        })*};
                    }
                    luma_taps!(0 1 2 3 4 5 6 7 8 9 10 11);
                }
                let narrow =
                    |a, b| vminq_u16(vqrshrun_high_n_s32::<7>(vqrshrun_n_s32::<7>(a), b), max);
                let Some(slot) = target.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<16>)
                else {
                    return false;
                };
                let (low, high) = slot.split_at_mut(8);
                let (Some(low), Some(high)) =
                    (low.first_chunk_mut::<8>(), high.first_chunk_mut::<8>())
                else {
                    return false;
                };
                u16x8::<Neon>::simd_from(t, narrow(acc[0], acc[1])).store_array(low);
                u16x8::<Neon>::simd_from(t, narrow(acc[2], acc[3])).store_array(high);
                c += 16;
            }
        }
        true
    }

    fearless_simd::kernel!(
        /// [`filter_block`] over `u8` chroma into `u8` output.
        #[inline]
        pub(super) fn filter_block_bytes(
            t: Neon,
            output: (&mut [u8], usize),
            size: (usize, usize),
            chroma: &[&[u8]],
            luma: Plane<'_>,
            weights: (&[i16; WIENER_NS_CHROMA_COEFFS], bool),
            max_sample: u16,
        ) -> bool {
            let (coeffs, reads_luma) = weights;
            if reads_luma {
                byte_rows::<true>(t, output, size, chroma, luma, coeffs, max_sample)
            } else {
                byte_rows::<false>(t, output, size, chroma, luma, coeffs, max_sample)
            }
        }
    );

    /// [`rows`] over `u8` chroma: each tap one 16-byte load widened to two
    /// `i16` vectors, each group narrowed to bytes.
    #[inline]
    #[target_feature(enable = "neon")]
    fn byte_rows<const LUMA: bool>(
        t: Neon,
        (output, output_stride): (&mut [u8], usize),
        (width, height): (usize, usize),
        chroma: &[&[u8]],
        luma: Plane<'_>,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
        max_sample: u16,
    ) -> bool {
        if width < 16 {
            return false;
        }
        let mut lanes = [0; 24];
        lanes[..WIENER_NS_CHROMA_COEFFS].copy_from_slice(coeffs); // splot-copy-ok: the coefficients into three weight vectors
        let weights: [int16x8_t; 3] = core::array::from_fn(|k| {
            match lanes.get(8 * k..).and_then(<[i16]>::first_chunk::<8>) {
                Some(lanes) => i16x8::load_array_ref(t, lanes).into(),
                None => vdupq_n_s16(0),
            }
        });
        let max = vdupq_n_u16(max_sample);
        let tap = |offset: isize| R.wrapping_add_signed(offset);
        let bytes = |group: &[&[u8; REACH]; ROWS], row: usize, col: usize| -> [int16x8_t; 2] {
            match group
                .get(row)
                .and_then(|row| row.get(col..))
                .and_then(<[u8]>::first_chunk::<16>)
            {
                Some(lanes) => {
                    let lanes: uint8x16_t = u8x16::load_array_ref(t, lanes).into();
                    [
                        vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(lanes))),
                        vreinterpretq_s16_u16(vmovl_high_u8(lanes)),
                    ]
                }
                None => [vdupq_n_s16(0); 2],
            }
        };
        let words = |group: &[&[u16; REACH]; ROWS], row: usize, col: usize| -> int16x8_t {
            match group
                .get(row)
                .and_then(|row| row.get(col..))
                .and_then(<[u16]>::first_chunk::<8>)
            {
                Some(lanes) => vreinterpretq_s16_u16(u16x8::load_array_ref(t, lanes).into()),
                None => vdupq_n_s16(0),
            }
        };
        for r in 0..height {
            let start = r * output_stride;
            let (Some(target), Some(chroma_rows)) = (
                output.get_mut(start..start + width),
                window(chroma, r, width),
            ) else {
                return false;
            };
            let luma_rows = if LUMA {
                match window(luma, r, width) {
                    Some(rows) => Some(rows),
                    None => return false,
                }
            } else {
                None
            };
            let mut c = 0;
            while c < width {
                c = c.min(width - 16);
                let Some(chroma_group) = group(&chroma_rows, c) else {
                    return false;
                };
                let center = bytes(&chroma_group, R, R);
                let mut acc = [
                    vshll_n_s16::<7>(vget_low_s16(center[0])),
                    vshll_high_n_s16::<7>(center[0]),
                    vshll_n_s16::<7>(vget_low_s16(center[1])),
                    vshll_high_n_s16::<7>(center[1]),
                ];
                let twice = center.map(|center| vaddq_s16(center, center));
                macro_rules! mac {
                    ($terms:expr, $vector:expr, $lane:expr) => {{
                        const L: i32 = $lane;
                        let w = weights[$vector];
                        let [s0, s1] = $terms;
                        acc[0] = vmlal_laneq_s16::<L>(acc[0], vget_low_s16(s0), w);
                        acc[1] = vmlal_high_laneq_s16::<L>(acc[1], s0, w);
                        acc[2] = vmlal_laneq_s16::<L>(acc[2], vget_low_s16(s1), w);
                        acc[3] = vmlal_high_laneq_s16::<L>(acc[3], s1, w);
                    }};
                }
                macro_rules! chroma_pairs {
                    ($($j:literal)*) => {$({
                        let (dy, dx, _) = WIENER_NS_CONFIG_UV_PAIRS[$j];
                        let p = bytes(&chroma_group, tap(dy), tap(dx));
                        let q = bytes(&chroma_group, tap(-dy), tap(-dx));
                        let terms: [int16x8_t; 2] = core::array::from_fn(|h| {
                            vsubq_s16(vaddq_s16(p[h], q[h]), twice[h])
                        });
                        mac!(terms, 0, WIENER_NS_CONFIG_UV_PAIRS[$j].2 as i32);
                    })*};
                }
                chroma_pairs!(0 1 2 3 4 5);
                if let Some(luma_rows) = &luma_rows {
                    let Some(luma_group) = group(luma_rows, c) else {
                        return false;
                    };
                    let luma_center = [words(&luma_group, R, R), words(&luma_group, R, R + 8)];
                    macro_rules! luma_taps {
                        ($($i:literal)*) => {$({
                            const SLOT: usize = $i + WIENER_NS_CHROMA_COEFF_SLOTS;
                            let (dy, dx, _) = WIENER_NS_CONFIG_UV[$i];
                            let terms: [int16x8_t; 2] = core::array::from_fn(|h| {
                                vsubq_s16(
                                    words(&luma_group, tap(dy), tap(dx) + 8 * h),
                                    luma_center[h],
                                )
                            });
                            mac!(terms, SLOT / 8, (SLOT % 8) as i32);
                        })*};
                    }
                    luma_taps!(0 1 2 3 4 5 6 7 8 9 10 11);
                }
                let narrow =
                    |a, b| vminq_u16(vqrshrun_high_n_s32::<7>(vqrshrun_n_s32::<7>(a), b), max);
                let Some(slot) = target.get_mut(c..).and_then(<[u8]>::first_chunk_mut::<16>) else {
                    return false;
                };
                let values =
                    vmovn_high_u16(vmovn_u16(narrow(acc[0], acc[1])), narrow(acc[2], acc[3]));
                u8x16::<Neon>::simd_from(t, values).store_array(slot);
                c += 16;
            }
        }
        true
    }
}

#[cfg(target_arch = "x86_64")]
#[path = "wienerns_chroma_filter_avx2.rs"]
mod avx2;
