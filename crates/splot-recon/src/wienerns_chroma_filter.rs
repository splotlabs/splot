// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.3 chroma non-separable Wiener filter SIMD primitives.

use crate::PlaneId;
use crate::intra_dc_math::validate_sample_type;
use crate::loop_restoration::{row_slice, rows_cover};
#[cfg(any(test, feature = "test-oracle"))]
use crate::math::round2_i32;
use crate::sample_range::u16_samples_exceed_with;
use crate::wienerns_filter::LumaSimdSource;
#[cfg(any(test, feature = "test-oracle"))]
use crate::wienerns_filter::validated_source_sample;
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Simd, prelude::*, u16x16};
use splot_core::simd::SimdBackend;

const WIENER_NS_PREC_BITS: u32 = 7;
/// Number of chroma Wiener NS coefficient slots.
pub const WIENER_NS_CHROMA_COEFFS: usize = 18;
/// Number of chroma Wiener NS taps (`WIENER_NS_TAPS_UV`).
pub const WIENER_NS_CHROMA_TAPS: usize = 12;
/// Maximum absolute chroma Wiener NS tap offset.
pub const WIENER_NS_CHROMA_TAP_RADIUS: usize = 2;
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

#[cfg(any(test, feature = "test-oracle"))]
const WIENER_FILTERS_420: [[[u16; 2]; 2]; 2] = [[[1, 1], [1, 1]], [[2, 0], [2, 0]]];

/// Caller-resolved parameters for AV2 § 7.20.3 chroma Wiener NS filtering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct WienerNsChromaFilter<'a> {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub output_stride: usize,
    pub bit_depth: BitDepth,
    pub coeffs: &'a [i16; WIENER_NS_CHROMA_COEFFS],
    pub subsampling_x: u8,
    pub subsampling_y: u8,
    pub luma_start_x: usize,
    pub luma_end_x: usize,
    pub mi_rows: usize,
    pub cfl_ds_filter_index: u8,
}

/// Subset of `WienerNsChromaFilter` governing § 7.20.3 `get_luma_sample`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct WienerNsChromaLumaWindow {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub bit_depth: BitDepth,
    pub subsampling_x: u8,
    pub subsampling_y: u8,
    pub luma_start_x: usize,
    pub luma_end_x: usize,
    pub mi_rows: usize,
    pub cfl_ds_filter_index: u8,
}

impl WienerNsChromaFilter<'_> {
    /// Returns the luma downsampling window geometry matching this chroma filter block.
    #[must_use]
    pub fn luma_window(&self) -> WienerNsChromaLumaWindow {
        WienerNsChromaLumaWindow {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            bit_depth: self.bit_depth,
            subsampling_x: self.subsampling_x,
            subsampling_y: self.subsampling_y,
            luma_start_x: self.luma_start_x,
            luma_end_x: self.luma_end_x,
            mi_rows: self.mi_rows,
            cfl_ds_filter_index: self.cfl_ds_filter_index,
        }
    }

    /// Returns `true` when any cross-component luma tap coefficient is nonzero.
    #[must_use]
    pub fn reads_luma(&self) -> bool {
        self.coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..]
            .iter()
            .any(|&c| c != 0)
    }
}

/// Reusable storage for contiguous padded chroma Wiener NS filtering.
#[derive(Debug, Default)]
pub struct WienerNsChromaScratch {
    luma_ds: Vec<u16>,
    /// The window `luma_ds` holds, `None` until a downsample completes.
    luma_window: Option<WienerNsChromaLumaWindow>,
}

fn overflow(context: &'static str) -> ReconError {
    ReconError::ArithmeticOverflow { context }
}

fn mismatch(expected: usize) -> ReconError {
    ReconError::BufferLengthMismatch {
        expected,
        actual: 0,
    }
}

fn padded_window_shape(
    width: usize,
    height: usize,
    sub_x: u8,
    sub_y: u8,
) -> Result<(usize, usize)> {
    const CTX: &str = "Wiener NS chroma padded window shape";
    let pad = |n: usize, s: u8| {
        n.checked_add(2 * WIENER_NS_CHROMA_TAP_RADIUS)?
            .checked_shl(u32::from(s))
    };
    Ok((
        pad(width, sub_x).ok_or(overflow(CTX))?,
        pad(height, sub_y).ok_or(overflow(CTX))?,
    ))
}

fn validate_padded_window<T>(src: (&[&[T]], usize), (w, h): (usize, usize)) -> Result<()> {
    if !rows_cover(src.0, src.1, h, w) {
        return Err(mismatch(w));
    }
    Ok(())
}

/// Scalar Wiener NS chroma filter for output and guard checks.
///
/// # Errors
/// Returns an error for invalid parameters or source samples.
#[cfg(any(test, feature = "test-oracle"))]
pub fn wiener_ns_filter_chroma_block<T, C, L>(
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

#[cfg(test)]
pub(crate) fn wiener_ns_filter_chroma_block_padded_into<O: ReconSample, T: ReconSample>(
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: Option<(&[&[T]], usize)>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    wiener_ns_filter_chroma_block_padded_into_with(
        crate::test_backend(),
        output,
        params,
        chroma,
        luma,
        scratch,
    )
}

/// Applies chroma Wiener NS filtering from padded `(chroma_rows, col)` and optional luma rows.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn wiener_ns_filter_chroma_block_padded_into_with<O: ReconSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: Option<(&[&[T]], usize)>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    validate_sample_type::<O>(params.bit_depth)?;
    prepare_chroma_padded(backend, output.len(), params, chroma, luma, scratch)?;
    dispatch_chroma_padded_output(
        backend,
        output,
        params,
        chroma,
        &scratch.luma_ds,
        &mut |_| {},
    );
    Ok(())
}

/// Applies chroma Wiener NS filtering from padded `(chroma_rows, col)` and the downsampled luma window that [`wiener_ns_chroma_luma_window_with`] last left in `luma`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage, or when `luma` does not hold this block's luma window.
#[inline]
pub fn wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with<
    O: ReconSample,
    T: ReconSample,
>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: &WienerNsChromaScratch,
) -> Result<()> {
    filter_chroma_prepared(backend, output, params, chroma, luma, &mut |_| {})
}

/// Runs the production chroma filter and records its selected implementation.
///
/// # Errors
/// Returns an error for invalid parameters, rows, luma scratch or output storage.
#[cfg(feature = "test-oracle")]
pub fn wiener_ns_filter_chroma_trace_with<O: ReconSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: &WienerNsChromaScratch,
    observe: &mut impl FnMut(&'static str),
) -> Result<()> {
    filter_chroma_prepared(backend, output, params, chroma, luma, observe)
}

#[inline]
fn filter_chroma_prepared<O: ReconSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: &WienerNsChromaScratch,
    observe: &mut impl FnMut(&'static str),
) -> Result<()> {
    validate_sample_type::<O>(params.bit_depth)?;
    validate_sample_type::<T>(params.bit_depth)?;
    validate_chroma_params(output.len(), params)?;
    let max_sample = params.bit_depth.max_sample();
    let chroma_shape = padded_window_shape(params.width, params.height, 0, 0)?;
    validate_padded_window(chroma, chroma_shape)?;
    validate_padded_samples(backend, chroma, chroma_shape, max_sample)?;
    if params.reads_luma() && luma.luma_window != Some(params.luma_window()) {
        return Err(ReconError::InvalidParameter {
            context: "Wiener NS chroma luma scratch holds another window",
        });
    }
    dispatch_chroma_padded_output(backend, output, params, chroma, &luma.luma_ds, observe);
    Ok(())
}

fn dispatch_chroma_padded_output<O: ReconSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma_ds: &[u16],
    observe: &mut impl FnMut(&'static str),
) {
    if let Some(output) = O::u8_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, chroma, luma_ds, observe);
    } else if let Some(output) = O::u16_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, chroma, luma_ds, observe);
    }
}

const BAND_ROWS: usize = 64;

const BAND_WINDOW_ROWS: usize = BAND_ROWS + 2 * WIENER_NS_CHROMA_TAP_RADIUS;

fn filter_chroma_padded_output<O: ChromaOutputSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma_src: (&[&[T]], usize),
    luma_ds: &[u16],
    observe: &mut impl FnMut(&'static str),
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
            luma_ds
                .get((first + k) * padded_width..)
                .and_then(|row| row.get(..padded_width))
                .unwrap_or_default()
        });
        if T::u16_slice(&[]).is_some() {
            let chroma = band_rows(chroma_src, first, padded_width, T::u16_slice);
            filter_chroma_padded_simd(
                backend,
                output,
                &band,
                &chroma[..rows],
                &luma[..rows],
                max_sample,
                observe,
            );
        } else if T::u8_slice(&[]).is_some() {
            let chroma = band_rows(chroma_src, first, padded_width, T::u8_slice);
            filter_chroma_padded_simd(
                backend,
                output,
                &band,
                &chroma[..rows],
                &luma[..rows],
                max_sample,
                observe,
            );
        }
    }
}

fn band_rows<'a, T, S>(
    (rows, col): (&'a [&'a [T]], usize),
    first: usize,
    width: usize,
    cast: impl Fn(&'a [T]) -> Option<&'a [S]>,
) -> [&'a [S]; BAND_WINDOW_ROWS] {
    core::array::from_fn(|k| {
        row_slice(rows, col, first + k, width)
            .and_then(&cast)
            .unwrap_or_default()
    })
}

fn prepare_chroma_padded<T: ReconSample>(
    backend: SimdBackend,
    output_len: usize,
    params: &WienerNsChromaFilter<'_>,
    chroma: (&[&[T]], usize),
    luma: Option<(&[&[T]], usize)>,
    scratch: &mut WienerNsChromaScratch,
) -> Result<ChromaFilterContext> {
    validate_sample_type::<T>(params.bit_depth)?;
    let context = validate_chroma_params(output_len, params)?;
    let reads_luma = params.reads_luma();
    let max_sample = params.bit_depth.max_sample();
    let chroma_shape = padded_window_shape(params.width, params.height, 0, 0)?;
    validate_padded_window(chroma, chroma_shape)?;
    validate_padded_samples(backend, chroma, chroma_shape, max_sample)?;
    if !reads_luma {
        scratch.luma_ds.clear();
        scratch.luma_window = None;
        return Ok(context);
    }
    let luma = luma.unwrap_or((&[], 0));
    prepare_luma_ds(backend, &params.luma_window(), luma, &context, scratch)?;
    Ok(context)
}

/// The § 7.20.3 `get_luma_sample` value at every position of the padded chroma window.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn wiener_ns_chroma_luma_window_with<'s, T: ReconSample>(
    backend: SimdBackend,
    window: &WienerNsChromaLumaWindow,
    luma_rows: &[&[T]],
    scratch: &'s mut WienerNsChromaScratch,
) -> Result<&'s [u16]> {
    validate_sample_type::<T>(window.bit_depth)?;
    let context = luma_context(window)?;
    prepare_luma_ds(backend, window, (luma_rows, 0), &context, scratch)?;
    Ok(&scratch.luma_ds)
}

fn prepare_luma_ds<T: ReconSample>(
    backend: SimdBackend,
    params: &WienerNsChromaLumaWindow,
    luma: (&[&[T]], usize),
    context: &ChromaFilterContext,
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    scratch.luma_window = None;
    let max_sample = params.bit_depth.max_sample();
    let luma_shape = padded_window_shape(
        params.width,
        params.height,
        params.subsampling_x,
        params.subsampling_y,
    )?;
    validate_padded_window(luma, luma_shape)?;
    validate_padded_samples(backend, luma, luma_shape, max_sample)?;

    let ds_width = params.width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let ds_height = params.height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let ds_len = ds_width
        .checked_mul(ds_height)
        .ok_or(overflow("Wiener NS chroma downsample scratch length"))?;
    if scratch.luma_ds.len() < ds_len {
        scratch
            .luma_ds
            .try_reserve(ds_len - scratch.luma_ds.len())
            .map_err(|_| ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::U,
                context: "Wiener NS chroma downsample scratch",
            })?;
        scratch.luma_ds.resize(ds_len, 0);
    } else {
        scratch.luma_ds.truncate(ds_len);
    }
    let radius = WIENER_NS_CHROMA_TAP_RADIUS as isize;
    let origin = |coord: usize, sub: u8, ctx: &'static str| -> Result<isize> {
        checked_isize(coord, ctx)?
            .checked_sub(radius)
            .and_then(|v| v.checked_mul(1isize << u32::from(sub)))
            .ok_or(overflow(ctx))
    };
    let luma_origin_x = origin(
        params.x,
        params.subsampling_x,
        "Wiener NS chroma padded luma origin x",
    )?;
    let luma_origin_y = origin(
        params.y,
        params.subsampling_y,
        "Wiener NS chroma padded luma origin y",
    )?;
    downsample_luma_window(
        backend,
        &mut scratch.luma_ds,
        ds_width,
        (luma, luma_shape.0),
        (luma_origin_x, luma_origin_y),
        context,
    )?;
    scratch.luma_window = Some(*params);
    Ok(())
}

fn validate_padded_samples<T: ReconSample>(
    backend: SimdBackend,
    (rows, col): (&[&[T]], usize),
    (width, height): (usize, usize),
    max_sample: u16,
) -> Result<()> {
    if max_sample >= T::MAX_VALUE {
        return Ok(());
    }
    for row in 0..height {
        let values = row_slice(rows, col, row, width).ok_or(mismatch(width))?;
        if let Some(values) = T::u16_slice(values)
            && u16_samples_exceed_with(backend, values, max_sample)
            && let Some((c, &value)) = values.iter().enumerate().find(|&(_, &v)| v > max_sample)
        {
            return Err(ReconError::SampleOutOfRange {
                plane: PlaneId::U,
                sample_index: row * width + c,
                value,
                max: max_sample,
            });
        }
    }
    Ok(())
}

fn downsample_luma_window<T: ReconSample>(
    backend: SimdBackend,
    output: &mut [u16],
    output_stride: usize,
    (source, source_width): ((&[&[T]], usize), usize),
    (luma_origin_x, luma_origin_y): (isize, isize),
    context: &ChromaFilterContext,
) -> Result<()> {
    if output.is_empty() || output_stride == 0 {
        return Ok(());
    }
    if context.luma_start_x > context.luma_last_x || context.luma_last_y < 0 {
        return Err(ReconError::InvalidBounds {
            context: "Wiener NS chroma luma range",
        });
    }
    let mode = downsample_mode(
        context.subsampling_x,
        context.subsampling_y,
        context.cfl_ds_filter_index,
    );
    let (scale_x, scale_y) = (
        1isize << u32::from(context.subsampling_x),
        1isize << u32::from(context.subsampling_y),
    );
    let step = scale_x as usize;
    let last_coord = |origin: isize, n: usize, scale: isize, ctx: &'static str| -> Result<isize> {
        origin
            .checked_add(checked_isize(n.saturating_sub(1), ctx)?.saturating_mul(scale))
            .ok_or(overflow(ctx))
    };
    let luma_last_x = last_coord(
        luma_origin_x,
        output_stride,
        scale_x,
        "Wiener NS chroma padded luma last x",
    )?;
    let luma_last_y = last_coord(
        luma_origin_y,
        output.len() / output_stride,
        scale_y,
        "Wiener NS chroma padded luma last y",
    )?;
    let clipped = if luma_origin_x >= context.luma_start_x
        && luma_last_x <= context.luma_last_x
        && luma_origin_y >= 0
        && luma_last_y <= context.luma_last_y
        && output_stride * step <= source_width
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
        Some(ClippedLumaBounds {
            luma_origin_x,
            luma_origin_y,
            luma_start_x: context.luma_start_x,
            luma_last_x: context.luma_last_x,
            luma_last_y: context.luma_last_y,
            start,
            end: raw_end.min(source_width / step).max(start),
        })
    };
    splot_core::with_simd!(backend, simd => match mode {
        MODE_COPY => downsample_luma_mode::<_, T, MODE_COPY>(simd, output, output_stride, source, source_width, scale_y, clipped),
        MODE_PICK_EVEN => downsample_luma_mode::<_, T, MODE_PICK_EVEN>(simd, output, output_stride, source, source_width, scale_y, clipped),
        MODE_BLEND_VERTICAL => downsample_luma_mode::<_, T, MODE_BLEND_VERTICAL>(simd, output, output_stride, source, source_width, scale_y, clipped),
        _ => downsample_luma_mode::<_, T, MODE_BLEND_BOX>(simd, output, output_stride, source, source_width, scale_y, clipped),
    })
}

const MODE_COPY: u8 = 0;
const MODE_PICK_EVEN: u8 = 1;
const MODE_BLEND_VERTICAL: u8 = 2;
const MODE_BLEND_BOX: u8 = 3;

/// Names the luma-window operation selected by the chroma downsampling dispatcher.
#[cfg(feature = "test-oracle")]
pub const fn wiener_ns_chroma_downsample_route(window: &WienerNsChromaLumaWindow) -> &'static str {
    match downsample_mode(
        window.subsampling_x,
        window.subsampling_y,
        window.cfl_ds_filter_index as usize,
    ) {
        MODE_COPY => "copy",
        MODE_PICK_EVEN => "pick-even",
        MODE_BLEND_VERTICAL => "blend-vertical",
        _ => "blend-box",
    }
}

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

#[expect(
    clippy::inline_always,
    reason = "keep the luma downsample inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_mode<S: Simd, T: ReconSample, const MODE: u8>(
    simd: S,
    output: &mut [u16],
    output_stride: usize,
    source: (&[&[T]], usize),
    source_width: usize,
    scale_y: isize,
    clipped: Option<ClippedLumaBounds>,
) -> Result<()> {
    let get_row =
        |idx: usize| row_slice(source.0, source.1, idx, source_width).ok_or(mismatch(source_width));
    let Some(bounds) = clipped else {
        let scale_y = scale_y as usize;
        for (r, out) in output.chunks_exact_mut(output_stride).enumerate() {
            let top = get_row(scale_y * r)?;
            let bot = if mode_blends_rows::<MODE>() {
                get_row(2 * r + 1)?
            } else {
                top
            };
            downsample_luma_row::<S, T, MODE>(simd, out, top, bot)?;
        }
        return Ok(());
    };
    let middle_len = bounds
        .end
        .checked_sub(bounds.start)
        .ok_or(ReconError::InvalidBounds {
            context: "Wiener NS chroma clipped luma span",
        })?;
    let step = mode_step::<MODE>();
    let span = bounds.start * step..bounds.end * step;
    for (row, out) in output.chunks_exact_mut(output_stride).enumerate() {
        let luma_y = bounds
            .luma_origin_y
            .checked_add(
                checked_isize(row, "Wiener NS chroma padded luma y")?.saturating_mul(scale_y),
            )
            .ok_or(overflow("Wiener NS chroma padded luma y"))?
            .clamp(0, bounds.luma_last_y);
        let source_y = usize::try_from(luma_y - bounds.luma_origin_y)
            .map_err(|_| overflow("Wiener NS chroma padded luma source y"))?;
        let top_row = get_row(source_y)?;
        let bot_row = if mode_blends_rows::<MODE>() {
            get_row(source_y + 1)?
        } else {
            top_row
        };
        let (head, rest) = out.split_at_mut(bounds.start);
        let (middle, tail) = rest.split_at_mut(middle_len);
        if !head.is_empty() {
            head.fill(clamped_edge_sample::<S, T, MODE>(
                simd,
                top_row,
                bot_row,
                bounds.luma_start_x,
                bounds.luma_origin_x,
            )?);
        }
        if !middle.is_empty() {
            let top = top_row.get(span.clone()).ok_or(mismatch(0))?;
            let bot = if mode_blends_rows::<MODE>() {
                bot_row.get(span.clone()).ok_or(mismatch(0))?
            } else {
                top
            };
            downsample_luma_row::<S, T, MODE>(simd, middle, top, bot)?;
        }
        if !tail.is_empty() {
            tail.fill(clamped_edge_sample::<S, T, MODE>(
                simd,
                top_row,
                bot_row,
                bounds.luma_last_x,
                bounds.luma_origin_x,
            )?);
        }
    }
    Ok(())
}

fn clamped_edge_sample<S: Simd, T: ReconSample, const MODE: u8>(
    simd: S,
    top_row: &[T],
    bottom_row: &[T],
    luma_x: isize,
    luma_origin_x: isize,
) -> Result<u16> {
    const CTX: &str = "Wiener NS chroma padded luma source x";
    let source_x = luma_x
        .checked_sub(luma_origin_x)
        .and_then(|o| usize::try_from(o).ok())
        .ok_or(overflow(CTX))?;
    let end = source_x
        .checked_add(1 + usize::from(MODE == MODE_BLEND_BOX))
        .ok_or(overflow(CTX))?;
    let top = top_row.get(source_x..end).ok_or(mismatch(0))?;
    let bot = if mode_blends_rows::<MODE>() {
        bottom_row.get(source_x..end).ok_or(mismatch(0))?
    } else {
        top
    };
    let mut out = [0u16; 1];
    downsample_luma_row::<S, T, MODE>(simd, &mut out, top, bot)?;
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
    if top.len() < expected || (mode_blends_rows::<MODE>() && bottom.len() < expected) {
        return Err(mismatch(0));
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

    fn write_lanes8<S: Simd>(simd: S, output: &mut [Self; 8], values: [u16; 8]);

    #[cfg(target_arch = "x86_64")]
    fn write_lanes16<S: Simd>(simd: S, output: &mut [Self; 16], values: [u16; 16]);
}

impl ChromaOutputSample for u16 {
    #[inline]
    fn from_clamped_u16(value: u16) -> Self {
        value
    }

    #[inline]
    fn write_lanes8<S: Simd>(_simd: S, output: &mut [Self; 8], values: [u16; 8]) {
        *output = values;
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn write_lanes16<S: Simd>(_simd: S, output: &mut [Self; 16], values: [u16; 16]) {
        *output = values;
    }
}

impl ChromaOutputSample for u8 {
    #[inline]
    fn from_clamped_u16(value: u16) -> Self {
        value as u8
    }

    #[inline]
    fn write_lanes8<S: Simd>(simd: S, output: &mut [Self; 8], values: [u16; 8]) {
        let lanes = fearless_simd::u16x8::from_slice(simd, &values);
        let bytes: [u8; 16] = simd.relaxed_narrow_u16x8(lanes, lanes).into();
        output.copy_from_slice(&bytes[..8]); // splot-copy-ok: publish SIMD chroma Wiener NS samples
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn write_lanes16<S: Simd>(simd: S, output: &mut [Self; 16], values: [u16; 16]) {
        <u8 as crate::wienerns_filter::LumaSimdOutput>::store16(simd, values, output);
    }
}

fn filter_chroma_padded_simd<O: ChromaOutputSample, T: ReconSample + LumaSimdSource>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma_ds: &[&[u16]],
    max_sample: u16,
    observe: &mut impl FnMut(&'static str),
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token()
        && (8..16).contains(&params.width)
    {
        let vectors = &avx2::pair_vectors(token, params.coeffs);
        let done = if let Some(chroma) = T::u8_table(chroma) {
            filter_chroma_narrow(token, output, params, chroma, luma_ds, vectors, max_sample)
        } else if let Some(chroma) = T::u16_table(chroma) {
            filter_chroma_narrow(token, output, params, chroma, luma_ds, vectors, max_sample)
        } else {
            false
        };
        if done {
            observe("avx2.narrow");
            return;
        }
    }
    if params.width >= 16
        && filter_chroma_block(backend, output, params, chroma, luma_ds, max_sample)
    {
        observe("arch.block");
        return;
    }
    observe("fearless.lanes8");
    splot_core::with_simd!(backend, simd => {
        filter_chroma_lanes8(simd, output, params, chroma, luma_ds, max_sample);
    });
}

#[inline]
fn filter_chroma_block<O: ChromaOutputSample, T: ReconSample + LumaSimdSource>(
    backend: SimdBackend,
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
                if let Some(slot) = output
                    .get_mut(first * params.output_stride + c..)
                    .and_then(<[O]>::first_chunk_mut::<8>)
                {
                    O::write_lanes8(token, slot, low.try_into().unwrap_or([0; 8]));
                }
                if let Some(slot) = output
                    .get_mut(second * params.output_stride + c..)
                    .and_then(<[O]>::first_chunk_mut::<8>)
                {
                    O::write_lanes8(token, slot, high.try_into().unwrap_or([0; 8]));
                }
            }
        }
        true
    })
}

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
            if let Some(output) = output.get_mut(c..).and_then(<[O]>::first_chunk_mut::<8>) {
                O::write_lanes8(simd, output, values);
            } else {
                let mut lanes = [O::from_clamped_u16(0); 8];
                O::write_lanes8(simd, &mut lanes, values);
                let tail = &mut output[c..];
                let count = tail.len().min(8);
                tail[..count].copy_from_slice(&lanes[..count]); // splot-copy-ok: publish narrow chroma Wiener NS block
            }
            c += 8;
        }
    }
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
    let context = luma_context(&params.luma_window())?;
    if params.output_stride < params.width {
        return Err(ReconError::StrideTooSmall {
            stride_samples: 0,
            storage_width: 0,
        });
    }
    let expected = (params.height - 1)
        .checked_mul(params.output_stride)
        .and_then(|p| p.checked_add(params.width))
        .ok_or(overflow("Wiener NS chroma filter output length"))?;
    if output_len < expected {
        return Err(mismatch(0));
    }
    Ok(context)
}

fn luma_context(params: &WienerNsChromaLumaWindow) -> Result<ChromaFilterContext> {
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
    let sample_count = params
        .width
        .checked_mul(params.height)
        .ok_or(overflow("Wiener NS chroma filter sample count"))?;
    if params.subsampling_x > 1 || params.subsampling_y > 1 {
        return Err(ReconError::InvalidParameter {
            context: "LoopRestorationSourceInvalidSubsampling",
        });
    }
    if params.luma_start_x > params.luma_end_x {
        return Err(ReconError::InvalidBounds {
            context: "Wiener NS chroma luma x range",
        });
    }
    if params.cfl_ds_filter_index > 3 {
        return Err(ReconError::InvalidParameter {
            context: "WienerNsFilterInvalidCflDsFilterIndex",
        });
    }
    let luma_last_x = params
        .luma_end_x
        .checked_sub(usize::from(params.subsampling_x))
        .ok_or(ReconError::InvalidBounds {
            context: "Wiener NS chroma luma last x",
        })?;
    if params.luma_start_x > luma_last_x {
        return Err(ReconError::InvalidBounds {
            context: "Wiener NS chroma luma x clip range",
        });
    }
    let luma_last_y = params
        .mi_rows
        .checked_mul(MI_SIZE)
        .ok_or(overflow("Wiener NS chroma luma rows"))?
        .checked_sub(1 + usize::from(params.subsampling_y))
        .ok_or(ReconError::InvalidBounds {
            context: "Wiener NS chroma luma last y",
        })?;
    let cfl_ds_filter_index = if params.cfl_ds_filter_index == 3 {
        0
    } else {
        params.cfl_ds_filter_index
    };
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

/// Scalar luma sampling for checking a padded chroma window.
///
/// # Errors
/// Returns an error for invalid parameters or source samples.
#[cfg(feature = "test-oracle")]
pub fn wiener_ns_chroma_luma_window_scalar<T, F>(
    params: &WienerNsChromaLumaWindow,
    mut source: F,
) -> Result<Vec<u16>>
where
    T: ReconSample,
    F: FnMut(isize, isize) -> T,
{
    const CONTEXT: &str = "Wiener NS scalar luma window";
    const REACH: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let context = luma_context(params)?;
    let max = params.bit_depth.max_sample();
    let width = params
        .width
        .checked_add(2 * REACH)
        .ok_or(overflow(CONTEXT))?;
    let height = params
        .height
        .checked_add(2 * REACH)
        .ok_or(overflow(CONTEXT))?;
    let mut result = Vec::new();
    for y in 0..height {
        let y = block_coord(params.y, y, CONTEXT)? - REACH as isize;
        for x in 0..width {
            let x = block_coord(params.x, x, CONTEXT)? - REACH as isize;
            result.push(get_luma_sample(&context, x, y, max, &mut source)?);
        }
    }
    Ok(result)
}

#[cfg(any(test, feature = "test-oracle"))]
struct LumaDsCache {
    values: Vec<Option<u16>>,
    origin_x: isize,
    origin_y: isize,
    width: usize,
}

#[cfg(any(test, feature = "test-oracle"))]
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

#[cfg(any(test, feature = "test-oracle"))]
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

#[cfg(any(test, feature = "test-oracle"))]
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

#[cfg(any(test, feature = "test-oracle"))]
fn block_coord(base: usize, offset: usize, context: &'static str) -> Result<isize> {
    let value = base
        .checked_add(offset)
        .ok_or(ReconError::ArithmeticOverflow { context })?;
    checked_isize(value, context)
}

fn checked_isize(value: usize, context: &'static str) -> Result<isize> {
    isize::try_from(value).map_err(|_| ReconError::ArithmeticOverflow { context })
}

#[cfg(any(test, feature = "test-oracle"))]
fn offset_coord(value: isize, offset: isize, context: &'static str) -> Result<isize> {
    value
        .checked_add(offset)
        .ok_or(ReconError::ArithmeticOverflow { context })
}

#[cfg(any(test, feature = "test-oracle"))]
fn scale_coord(value: isize, shift: u8, context: &'static str) -> Result<isize> {
    match shift {
        0 => Ok(value),
        1 => value
            .checked_mul(2)
            .ok_or(ReconError::ArithmeticOverflow { context }),
        _ => Err(ReconError::ArithmeticOverflow { context }),
    }
}

#[inline]
pub(super) fn five_rows<'a, S, const N: usize>(
    rows: &[&'a [S]],
    c: usize,
) -> Option<[&'a [S; N]; 2 * WIENER_NS_CHROMA_TAP_RADIUS + 1]> {
    let row = |dy: usize| rows.get(dy)?.get(c..)?.first_chunk::<N>();
    Some([row(0)?, row(1)?, row(2)?, row(3)?, row(4)?])
}

#[cfg(test)]
#[path = "wienerns_chroma_filter_tests.rs"]
mod tests;

mod lanes8 {
    use fearless_simd::{Simd, SimdIntWiden, i16x8, i32x4, prelude::*, u8x16, u16x8};

    use crate::ReconSample;

    use super::{
        WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
        WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS, WIENER_NS_PREC_BITS, five_rows,
    };

    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    pub(super) const REACH: usize = 8 + 2 * R;
    const TERMS: usize = WIENER_NS_CHROMA_COEFF_SLOTS + WIENER_NS_CONFIG_UV.len();

    pub(super) type Window<'a> = [&'a [u16; REACH]; 2 * R + 1];

    #[inline]
    pub(super) fn window<'a>(rows: &[&'a [u16]], c: usize) -> Option<Window<'a>> {
        five_rows(rows, c)
    }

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

    type Plane<'a> = &'a [&'a [u16]];

    fearless_simd::kernel!(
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
                filter_rows::<u16, true>(t, output, size, chroma, luma, coeffs, max_sample)
            } else {
                filter_rows::<u16, false>(t, output, size, chroma, luma, coeffs, max_sample)
            }
        }
    );

    fearless_simd::kernel!(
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
                filter_rows::<u8, true>(t, output, size, chroma, luma, coeffs, max_sample)
            } else {
                filter_rows::<u8, false>(t, output, size, chroma, luma, coeffs, max_sample)
            }
        }
    );

    #[inline]
    #[target_feature(enable = "neon")]
    fn window<'a, S>(plane: &[&'a [S]], r: usize, width: usize) -> Option<[&'a [S]; ROWS]> {
        let mut rows = [&[][..]; ROWS];
        for (k, row) in rows.iter_mut().enumerate() {
            *row = plane.get(r + k)?.get(..width + 2 * R)?;
        }
        Some(rows)
    }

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
    fn load_u16_8(t: Neon, group: &[&[u16; REACH]; ROWS], row: usize, col: usize) -> int16x8_t {
        match group
            .get(row)
            .and_then(|row| row.get(col..))
            .and_then(<[u16]>::first_chunk::<8>)
        {
            Some(lanes) => vreinterpretq_s16_u16(u16x8::load_array_ref(t, lanes).into()),
            None => vdupq_n_s16(0),
        }
    }

    trait NeonChromaSample: Copy {
        fn load16(
            t: Neon,
            group: &[&[Self; REACH]; ROWS],
            row: usize,
            col: usize,
        ) -> [int16x8_t; 2];
        fn store16(
            t: Neon,
            target: &mut [Self],
            c: usize,
            low: uint16x8_t,
            high: uint16x8_t,
        ) -> bool;
    }

    fearless_simd::kernel!(
        #[inline]
        fn u16_load16(
            t: Neon,
            group: &[&[u16; REACH]; ROWS],
            row: usize,
            col: usize,
        ) -> [int16x8_t; 2] {
            [
                load_u16_8(t, group, row, col),
                load_u16_8(t, group, row, col + 8),
            ]
        }
    );
    fearless_simd::kernel!(
        #[inline]
        fn u8_load16(
            t: Neon,
            group: &[&[u8; REACH]; ROWS],
            row: usize,
            col: usize,
        ) -> [int16x8_t; 2] {
            match group
                .get(row)
                .and_then(|r| r.get(col..))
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
        }
    );
    fearless_simd::kernel!(
        #[inline]
        fn u8_store16(
            t: Neon,
            target: &mut [u8],
            c: usize,
            low: uint16x8_t,
            high: uint16x8_t,
        ) -> bool {
            let Some(slot) = target.get_mut(c..).and_then(<[u8]>::first_chunk_mut::<16>) else {
                return false;
            };
            u8x16::<Neon>::simd_from(t, vmovn_high_u16(vmovn_u16(low), high)).store_array(slot);
            true
        }
    );

    fearless_simd::kernel!(
        #[inline]
        fn u16_store16(
            t: Neon,
            target: &mut [u16],
            c: usize,
            low: uint16x8_t,
            high: uint16x8_t,
        ) -> bool {
            let Some(slot) = target.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<16>) else {
                return false;
            };
            let (dst_lo, dst_hi) = slot.split_at_mut(8);
            let (Some(dst_lo), Some(dst_hi)) =
                (dst_lo.first_chunk_mut::<8>(), dst_hi.first_chunk_mut::<8>())
            else {
                return false;
            };
            u16x8::<Neon>::simd_from(t, low).store_array(dst_lo);
            u16x8::<Neon>::simd_from(t, high).store_array(dst_hi);
            true
        }
    );

    impl NeonChromaSample for u16 {
        #[inline]
        fn load16(
            t: Neon,
            group: &[&[u16; REACH]; ROWS],
            row: usize,
            col: usize,
        ) -> [int16x8_t; 2] {
            u16_load16(t, group, row, col)
        }
        #[inline]
        fn store16(
            t: Neon,
            target: &mut [u16],
            c: usize,
            low: uint16x8_t,
            high: uint16x8_t,
        ) -> bool {
            u16_store16(t, target, c, low, high)
        }
    }

    impl NeonChromaSample for u8 {
        #[inline]
        fn load16(t: Neon, group: &[&[u8; REACH]; ROWS], row: usize, col: usize) -> [int16x8_t; 2] {
            u8_load16(t, group, row, col)
        }
        #[inline]
        fn store16(
            t: Neon,
            target: &mut [u8],
            c: usize,
            low: uint16x8_t,
            high: uint16x8_t,
        ) -> bool {
            u8_store16(t, target, c, low, high)
        }
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn filter_rows<S: NeonChromaSample, const LUMA: bool>(
        t: Neon,
        (output, output_stride): (&mut [S], usize),
        (width, height): (usize, usize),
        chroma: &[&[S]],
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
                let center = S::load16(t, &chroma_group, R, R);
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
                        let p = S::load16(t, &chroma_group, tap(dy), tap(dx));
                        let q = S::load16(t, &chroma_group, tap(-dy), tap(-dx));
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
                    let luma_center = [
                        load_u16_8(t, &luma_group, R, R),
                        load_u16_8(t, &luma_group, R, R + 8),
                    ];
                    macro_rules! luma_taps {
                        ($($i:literal)*) => {$({
                            const SLOT: usize = $i + WIENER_NS_CHROMA_COEFF_SLOTS;
                            let (dy, dx, _) = WIENER_NS_CONFIG_UV[$i];
                            let terms: [int16x8_t; 2] = core::array::from_fn(|h| {
                                vsubq_s16(
                                    load_u16_8(t, &luma_group, tap(dy), tap(dx) + 8 * h),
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
                if !S::store16(t, target, c, narrow(acc[0], acc[1]), narrow(acc[2], acc[3])) {
                    return false;
                }
                c += 16;
            }
        }
        true
    }
}

#[cfg(target_arch = "x86_64")]
#[path = "wienerns_chroma_filter_avx2.rs"]
mod avx2;
