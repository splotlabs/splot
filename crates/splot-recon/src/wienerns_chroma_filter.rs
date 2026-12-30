// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.3 chroma non-separable Wiener filter SIMD primitives.

use crate::PlaneId;
use crate::error::{bounds_err, len_err, ovf, param_err, stride_err};
use crate::intra_dc_math::validate_sample_type;
use crate::loop_restoration::{row_slice, rows_cover};
use crate::sample_range::check_samples_with;
use crate::wienerns_filter::LumaSimdSource;
use crate::{BitDepth, ReconError, ReconSample, Result};
use fearless_simd::{Simd, prelude::*, u16x16};
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
#[path = "wienerns_chroma_filter_avx512.rs"]
pub(crate) mod avx512;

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

/// Caller-resolved parameters for AV2 § 7.20.3 chroma Wiener NS filtering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WienerNsChromaFilter<'a> {
    /// Chroma block and luma downsampling window geometry.
    pub window: WienerNsChromaLumaWindow,
    /// Stride of the output rows in samples.
    pub output_stride: usize,
    /// Chroma Wiener NS coefficients.
    pub coeffs: &'a [i16; WIENER_NS_CHROMA_COEFFS],
}

/// Subset of `WienerNsChromaFilter` governing § 7.20.3 `get_luma_sample`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WienerNsChromaLumaWindow {
    /// Block origin x in chroma-plane samples.
    pub x: usize,
    /// Block origin y in chroma-plane samples.
    pub y: usize,
    /// Block width in samples.
    pub width: usize,
    /// Block height in samples.
    pub height: usize,
    /// Sample bit depth.
    pub bit_depth: BitDepth,
    /// Horizontal chroma subsampling shift.
    pub subsampling_x: u8,
    /// Vertical chroma subsampling shift.
    pub subsampling_y: u8,
    /// First luma column of the source area.
    pub luma_start_x: usize,
    /// Last luma column of the source area (inclusive).
    pub luma_end_x: usize,
    /// Frame height in mi rows.
    pub mi_rows: usize,
    /// CFL downsampled-filter index (0..=3).
    pub cfl_ds_filter_index: u8,
}

impl core::ops::Deref for WienerNsChromaFilter<'_> {
    type Target = WienerNsChromaLumaWindow;
    fn deref(&self) -> &Self::Target {
        &self.window
    }
}

impl WienerNsChromaFilter<'_> {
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
        pad(width, sub_x).ok_or(ovf(CTX))?,
        pad(height, sub_y).ok_or(ovf(CTX))?,
    ))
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
    validate_sample_type::<O>(params.bit_depth)?;
    validate_sample_type::<T>(params.bit_depth)?;
    validate_chroma_params(output.len(), params)?;
    let chroma_shape = padded_window_shape(params.width, params.height, 0, 0)?;
    validate_padded_samples(backend, chroma, chroma_shape, params.bit_depth.max_sample())?;
    if params.reads_luma() && luma.luma_window != Some(params.window) {
        return Err(param_err(
            "Wiener NS chroma luma scratch holds another window",
        ));
    }
    if let Some(output) = O::u8_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, chroma, &luma.luma_ds);
    } else if let Some(output) = O::u16_slice_mut(output) {
        filter_chroma_padded_output(backend, output, params, chroma, &luma.luma_ds);
    }
    Ok(())
}

const BAND_ROWS: usize = 64;

const BAND_WINDOW_ROWS: usize = BAND_ROWS + 2 * WIENER_NS_CHROMA_TAP_RADIUS;

fn filter_chroma_padded_output<O: ChromaOutputSample, T: ReconSample>(
    backend: SimdBackend,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma_src: (&[&[T]], usize),
    luma_ds: &[u16],
) {
    let max_sample = params.bit_depth.max_sample();
    let padded_width = params.width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    for first in (0..params.height).step_by(BAND_ROWS) {
        let band = WienerNsChromaFilter {
            window: WienerNsChromaLumaWindow {
                height: (params.height - first).min(BAND_ROWS),
                ..params.window
            },
            ..*params
        };
        let rows = band.height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
        let Some(output) = output.get_mut(first * params.output_stride..) else {
            return;
        };
        let mut luma = [&[][..]; BAND_WINDOW_ROWS];
        for (row, data) in luma[..rows]
            .iter_mut()
            .zip(luma_ds.chunks_exact(padded_width).skip(first))
        {
            *row = data;
        }
        let (source, col) = chroma_src;
        let source = &source[first..][..rows];
        let mut trimmed;
        let chroma = if col == 0 && band.width >= 8 {
            source
        } else {
            trimmed = [&[][..]; BAND_WINDOW_ROWS];
            for (dst, row) in trimmed[..rows].iter_mut().zip(source) {
                *dst = &row[col..][..padded_width];
            }
            &trimmed[..rows]
        };
        if let Some(chroma) = T::rows_u16(chroma) {
            filter_chroma_padded_simd(backend, output, &band, chroma, &luma[..rows], max_sample);
        } else if let Some(chroma) = T::rows_u8(chroma) {
            filter_chroma_padded_simd(backend, output, &band, chroma, &luma[..rows], max_sample);
        }
    }
}

/// The § 7.20.3 `get_luma_sample` value at every position of the padded chroma window.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn wiener_ns_chroma_luma_window_with<'s, T: ReconSample>(
    backend: SimdBackend,
    window: &WienerNsChromaLumaWindow,
    luma_rows: &[&[T]],
    scratch: &'s mut WienerNsChromaScratch,
) -> Result<&'s [u16]> {
    scratch.luma_window = None;
    validate_sample_type::<T>(window.bit_depth)?;
    let shape = padded_window_shape(
        window.width,
        window.height,
        window.subsampling_x,
        window.subsampling_y,
    )?;
    validate_padded_samples(
        backend,
        (luma_rows, 0),
        shape,
        window.bit_depth.max_sample(),
    )?;
    let rows = crate::loop_restoration::SampleRows::of(luma_rows).ok_or(len_err(shape.0, 0))?;
    prepare_luma_ds(backend, window, (rows, shape.0), scratch)?;
    Ok(&scratch.luma_ds)
}

fn prepare_luma_ds(
    backend: SimdBackend,
    params: &WienerNsChromaLumaWindow,
    (rows, source_width): (crate::loop_restoration::SampleRows<'_>, usize),
    scratch: &mut WienerNsChromaScratch,
) -> Result<()> {
    let context = luma_context(params)?;
    let ds_width = params.width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let ds_len = ds_width
        .checked_mul(params.height + 2 * WIENER_NS_CHROMA_TAP_RADIUS)
        .ok_or(ovf("Wiener NS chroma downsample scratch length"))?;
    if scratch.luma_ds.len() < ds_len {
        scratch
            .luma_ds
            .try_reserve(ds_len - scratch.luma_ds.len())
            .map_err(|_| {
                crate::error::alloc_err(PlaneId::U, "Wiener NS chroma downsample scratch")
            })?;
        scratch.luma_ds.resize(ds_len, 0);
    } else {
        scratch.luma_ds.truncate(ds_len);
    }
    let origin = |coord: usize, sub: u8, ctx: &'static str| -> Result<isize> {
        checked_isize(coord, ctx)?
            .checked_sub(WIENER_NS_CHROMA_TAP_RADIUS as isize)
            .and_then(|v| v.checked_mul(1isize << u32::from(sub)))
            .ok_or(ovf(ctx))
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
        (rows, source_width),
        (luma_origin_x, luma_origin_y),
        &context,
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
    if max_sample < T::MAX_VALUE
        && width >= 4
        && let Some(words) = T::rows_u16(rows).and_then(|rows| rows.get(..height))
        && let Some(end) = col.checked_add(width)
        && window_fits(backend, words, col, end, max_sample)
    {
        return Ok(());
    }
    if !rows_cover(rows, col, height, width) {
        return Err(len_err(width, 0));
    }
    if max_sample >= T::MAX_VALUE {
        return Ok(());
    }
    for row in 0..height {
        let values = row_slice(rows, col, row, width).ok_or(len_err(width, 0))?;
        check_samples_with(backend, values, max_sample, PlaneId::U, |i| row * width + i)?;
    }
    Ok(())
}

fn window_fits(backend: SimdBackend, rows: &[&[u16]], col: usize, end: usize, max: u16) -> bool {
    splot_core::with_simd!(backend, simd => {
        use fearless_simd::{u16x8, u16x32};
        macro_rules! short {
            ($n:literal, $words:ident) => {{
                let mut peak = $words::splat(simd, 0);
                for row in rows {
                    let Some(samples) = row.get(col..end) else { return false; };
                    let (Some(first), Some(last)) = (samples.first_chunk::<$n>(), samples.last_chunk::<$n>()) else {
                        return false;
                    };
                    peak = peak.max($words::from_slice(simd, [*first, *last].as_flattened()));
                }
                return peak.simd_gt($words::splat(simd, max)).to_bitmask() == 0;
            }};
        }
        match end - col {
            0..8 => short!(4, u16x8),
            8..16 => short!(8, u16x16),
            16..32 => short!(16, u16x32),
            _ => {}
        }
        let mut left = u16x32::splat(simd, 0);
        let mut right = left;
        for row in rows {
            let Some(samples) = row.get(col..end) else { return false; };
            let Some(tail) = samples.last_chunk::<32>() else { return false; };
            for chunk in samples[..samples.len() - 1].as_chunks::<32>().0 {
                left = left.max(u16x32::load_array_ref(simd, chunk));
            }
            right = right.max(u16x32::load_array_ref(simd, tail));
        }
        left.max(right).simd_gt(u16x32::splat(simd, max)).to_bitmask() == 0
    })
}

fn downsample_luma_window(
    backend: SimdBackend,
    output: &mut [u16],
    output_stride: usize,
    (source, source_width): (crate::loop_restoration::SampleRows<'_>, usize),
    (luma_origin_x, luma_origin_y): (isize, isize),
    context: &ChromaFilterContext,
) -> Result<()> {
    if output.is_empty() || output_stride == 0 {
        return Ok(());
    }
    if context.luma_start_x > context.luma_last_x || context.luma_last_y < 0 {
        return Err(bounds_err("Wiener NS chroma luma range"));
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
            .ok_or(ovf(ctx))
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
        let start = usize::try_from((context.luma_start_x - luma_origin_x).max(0))
            .unwrap_or(output_stride)
            .div_ceil(step)
            .min(output_stride);
        let raw_end = if context.luma_last_x < luma_origin_x {
            0
        } else {
            usize::try_from(context.luma_last_x - luma_origin_x)
                .map_or(output_stride, |last| (last / step + 1).min(output_stride))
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
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4()
        && mode != MODE_COPY
        && output_stride >= 16
        && let crate::loop_restoration::SampleRows::U8(rows) = source
        && if output_stride <= 64
            && let Some(s) = backend.avx512_token()
        {
            avx512::downsample_band(
                s,
                mode,
                output,
                output_stride,
                rows,
                scale_y as usize,
                clipped,
            )
        } else if clipped.is_none() {
            crate::avx512_v4::wienerns_downsample_u8(
                v4,
                mode,
                output,
                output_stride,
                rows,
                scale_y as usize,
            )
        } else {
            false
        }
    {
        return Ok(());
    }
    macro_rules! run_modes {
        ($rows:expr) => {
            splot_core::with_simd!(backend, simd => match mode {
                MODE_COPY => downsample_luma_mode::<_, _, MODE_COPY>(simd, output, output_stride, $rows, source_width, scale_y, clipped),
                MODE_PICK_EVEN => downsample_luma_mode::<_, _, MODE_PICK_EVEN>(simd, output, output_stride, $rows, source_width, scale_y, clipped),
                MODE_BLEND_VERTICAL => downsample_luma_mode::<_, _, MODE_BLEND_VERTICAL>(simd, output, output_stride, $rows, source_width, scale_y, clipped),
                _ => downsample_luma_mode::<_, _, MODE_BLEND_BOX>(simd, output, output_stride, $rows, source_width, scale_y, clipped),
            })
        };
    }
    match source {
        crate::loop_restoration::SampleRows::U8(rows) => run_modes!(rows),
        crate::loop_restoration::SampleRows::U16(rows) => run_modes!(rows),
    }
}

pub(super) const MODE_COPY: u8 = 0;
pub(super) const MODE_PICK_EVEN: u8 = 1;
pub(super) const MODE_BLEND_VERTICAL: u8 = 2;
pub(super) const MODE_BLEND_BOX: u8 = 3;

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
fn downsample_luma_mode<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
    simd: S,
    output: &mut [u16],
    output_stride: usize,
    source: &[&[T]],
    source_width: usize,
    scale_y: isize,
    clipped: Option<ClippedLumaBounds>,
) -> Result<()> {
    let get_row =
        |idx: usize| row_slice(source, 0, idx, source_width).ok_or(len_err(source_width, 0));
    let rows_at = |r: usize| -> Result<(&[T], &[T])> {
        let top = get_row(r)?;
        Ok((
            top,
            if mode_blends_rows::<MODE>() {
                get_row(r + 1)?
            } else {
                top
            },
        ))
    };
    let Some(bounds) = clipped else {
        let scale_y = scale_y as usize;
        for (r, out) in output.chunks_exact_mut(output_stride).enumerate() {
            let (top, bot) = rows_at(scale_y * r)?;
            downsample_luma_row::<S, T, MODE>(simd, out, top, bot)?;
        }
        return Ok(());
    };
    let (first_y, last_y) = bounds.row_range()?;
    for (row, out) in output.chunks_exact_mut(output_stride).enumerate() {
        let source_y = (row * scale_y as usize).clamp(first_y, last_y);
        let (top_row, bot_row) = rows_at(source_y)?;
        downsample_luma_row::<S, T, MODE>(simd, out, top_row, bot_row)?;
        extend_clipped::<_, _, MODE>(simd, out, top_row, bot_row, bounds)?;
    }
    Ok(())
}

impl ClippedLumaBounds {
    #[inline]
    fn row_range(self) -> Result<(usize, usize)> {
        let first_y = 0isize.saturating_sub(self.luma_origin_y).max(0) as usize;
        let last_y = usize::try_from(self.luma_last_y.saturating_sub(self.luma_origin_y))
            .map_err(|_| ovf("Wiener NS chroma padded luma source y"))?;

        Ok((first_y, last_y))
    }
}

#[inline(always)]
fn extend_clipped<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
    simd: S,
    out: &mut [u16],
    top_row: &[T],
    bot_row: &[T],
    bounds: ClippedLumaBounds,
) -> Result<()> {
    let aligned =
        bounds.luma_start_x.abs_diff(bounds.luma_origin_x) == bounds.start * mode_step::<MODE>();
    let edge = |x: isize| -> Result<u16> {
        clamped_edge_sample::<S, T, MODE>(simd, top_row, bot_row, x, bounds.luma_origin_x)
    };
    if bounds.start != 0 {
        let value = if aligned && bounds.start < bounds.end {
            out[bounds.start]
        } else {
            edge(bounds.luma_start_x)?
        };
        out[..bounds.start].fill(value);
    }
    if bounds.end < out.len() {
        out[bounds.end..].fill(edge(bounds.luma_last_x)?);
    }
    Ok(())
}

#[inline(always)]
fn clamped_edge_sample<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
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
        .ok_or(ovf(CTX))?;
    let end = source_x
        .checked_add(1 + usize::from(MODE == MODE_BLEND_BOX))
        .ok_or(ovf(CTX))?;
    let top = top_row.get(source_x..end).ok_or(len_err(0, 0))?;
    let bot = if mode_blends_rows::<MODE>() {
        bottom_row.get(source_x..end).ok_or(len_err(0, 0))?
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
fn downsample_luma_row<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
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
        return Err(len_err(0, 0));
    }
    downsample_luma_simd::<S, T, MODE>(simd, output, top, bottom);
    Ok(())
}

#[expect(
    clippy::inline_always,
    reason = "keep the 16-lane luma downsample inside the selected SIMD scope"
)]
#[inline(always)]
fn downsample_luma_group<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
    simd: S,
    top0: &[T; 16],
    top1: &[T; 16],
    bot0: &[T; 16],
    bot1: &[T; 16],
) -> u16x16<S> {
    #[cfg(target_arch = "aarch64")]
    if MODE != MODE_COPY
        && let Some(values) = neon::downsample_group::<_, T, MODE>(simd, top0, top1, bot0, bot1)
    {
        return values;
    }
    #[cfg(target_arch = "x86_64")]
    if MODE != MODE_COPY
        && let Some(values) = avx2::downsample_group::<_, T, MODE>(simd, top0, top1, bot0, bot1)
    {
        return values;
    }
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
fn downsample_luma_short<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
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
fn downsample_luma_simd<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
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
) {
    if params.width >= 16
        && filter_chroma_block(backend, output, params, chroma, luma_ds, max_sample)
    {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if avx512::fits_narrow(params.width, params.height)
        && let Some(s) = backend.avx512_token()
        && s.vectorize(
            #[inline(always)]
            || avx512::narrow(s, output, params, chroma, luma_ds, max_sample),
        )
    {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token()
        && (8..16).contains(&params.width)
        && params.height > 1
        && filter_chroma_avx2::<_, _, true>(token, output, params, chroma, luma_ds, max_sample)
    {
        return;
    }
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
        return filter_chroma_block_neon(t, output, params, chroma, luma, max_sample);
    }
    #[cfg(target_arch = "x86_64")]
    if params.height >= 2
        && let Some(t) = backend.avx512_token()
    {
        return t.vectorize(
            #[inline(always)]
            || avx512::wide(t, output, params, chroma, luma, max_sample),
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return filter_chroma_avx2::<_, _, false>(t, output, params, chroma, luma, max_sample);
    }
    let _ = (backend, output, params, chroma, luma, max_sample);
    false
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn filter_chroma_block_neon<O: ChromaOutputSample, T: LumaSimdSource>(
    token: fearless_simd::Neon,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> bool {
    let size = (params.width, params.height);
    let weights = (params.coeffs, params.reads_luma());
    if let (Some(chroma), Some(output)) = (T::u16_table(chroma), O::u16_slice_mut(output)) {
        return neon::filter_block(
            token,
            (output, params.output_stride),
            size,
            chroma,
            luma,
            weights,
            max_sample,
        );
    }
    if let (Some(chroma), Some(output)) = (T::u8_table(chroma), O::u8_slice_mut(output)) {
        return neon::filter_block_bytes(
            token,
            (output, params.output_stride),
            size,
            chroma,
            luma,
            weights,
            max_sample,
        );
    }
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn filter_chroma_avx2<O: ChromaOutputSample, T: LumaSimdSource, const NARROW: bool>(
    token: fearless_simd::Avx2,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> bool {
    let Some(vectors) = &avx2::pair_vectors(token, params.coeffs) else {
        return false;
    };
    macro_rules! filter {
        ($chroma:ident) => {
            if NARROW {
                filter_chroma_narrow(token, output, params, $chroma, luma, vectors, max_sample)
            } else {
                avx2::filter_block(
                    token,
                    (output, params.output_stride),
                    (params.width, params.height),
                    ($chroma, luma),
                    vectors,
                    max_sample,
                )
            }
        };
    }
    if let Some(chroma) = T::u8_table(chroma) {
        return filter!(chroma);
    }
    if let Some(chroma) = T::u16_table(chroma) {
        return filter!(chroma);
    }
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
        let reads_luma = vectors.luma_pairs > 0;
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
        let rows = params.height;
        if output.len() < (rows - 1) * params.output_stride + params.width {
            return false;
        }
        let columns = [0, params.width - 8];
        let columns = &columns[..=usize::from(params.width > 8)];
        for &c in columns {
            for first in (0..rows).step_by(2) {
                let second = (first + 1).min(rows - 1);
                let (Some(a), Some(b)) = (window(first, c), window(second, c)) else {
                    return false;
                };
                let values = S::filter8x2(token, [&a.0, &b.0], [&a.1, &b.1], vectors, max_sample);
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
    splot_core::in_scope!(simd, {
        let reads_luma = params.reads_luma();
        let weights = lanes8::weights(simd, params.coeffs);
        let last = params.width.saturating_sub(8);
        let (mut chroma_copy, mut luma_copy) = ([[0; lanes8::REACH]; 5], [[0; lanes8::REACH]; 5]);
        for r in 0..params.height {
            let output = &mut output[r * params.output_stride..][..params.width];
            let slide = params.width <= 8 && r != 0;
            let chroma_rows = &chroma[r..][..5];
            let luma_rows = &luma_ds[r..][..5];
            for col in (0..params.width).step_by(8) {
                let c = col.min(last);
                let chroma = match T::u16_table(chroma_rows).and_then(|rows| five_rows(rows, c)) {
                    Some(window) => window,
                    None => lanes8::padded_window(simd, chroma_rows, c, slide, &mut chroma_copy),
                };
                let luma = if reads_luma {
                    match five_rows(luma_rows, c) {
                        Some(window) => window,
                        None => lanes8::padded_window(simd, luma_rows, c, slide, &mut luma_copy),
                    }
                } else {
                    chroma
                };
                let values =
                    lanes8::filter8(simd, &chroma, &luma, &weights, reads_luma, max_sample);
                if let Some(output) = output.get_mut(c..).and_then(<[O]>::first_chunk_mut::<8>) {
                    O::write_lanes8(simd, output, values);
                } else {
                    let mut lanes = [O::from_clamped_u16(0); 8];
                    O::write_lanes8(simd, &mut lanes, values);
                    let tail = &mut output[c..];
                    tail.copy_from_slice(&lanes[..tail.len()]); // splot-copy-ok: publish narrow chroma Wiener NS block
                }
            }
        }
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ChromaFilterContext {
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
    let context = luma_context(&params.window)?;
    if params.output_stride < params.width {
        return Err(stride_err(0, 0));
    }
    let expected = (params.height - 1)
        .checked_mul(params.output_stride)
        .and_then(|p| p.checked_add(params.width))
        .ok_or(ovf("Wiener NS chroma filter output length"))?;
    if output_len < expected {
        return Err(len_err(0, 0));
    }
    Ok(context)
}

fn luma_context(params: &WienerNsChromaLumaWindow) -> Result<ChromaFilterContext> {
    if params.width == 0 || params.height == 0 {
        return Err(ReconError::ZeroDimension {
            field: if params.width == 0 {
                "wiener NS chroma filter width"
            } else {
                "wiener NS chroma filter height"
            },
        });
    }
    params
        .width
        .checked_mul(params.height)
        .ok_or(ovf("Wiener NS chroma filter sample count"))?;
    if params.subsampling_x > 1 || params.subsampling_y > 1 {
        return Err(param_err("LoopRestorationSourceInvalidSubsampling"));
    }
    if params.luma_start_x > params.luma_end_x {
        return Err(bounds_err("Wiener NS chroma luma x range"));
    }
    if params.cfl_ds_filter_index > 3 {
        return Err(param_err("WienerNsFilterInvalidCflDsFilterIndex"));
    }
    let luma_last_x = params
        .luma_end_x
        .checked_sub(usize::from(params.subsampling_x))
        .filter(|&last| params.luma_start_x <= last)
        .ok_or(bounds_err("Wiener NS chroma luma last x"))?;
    let luma_last_y = params
        .mi_rows
        .checked_mul(MI_SIZE)
        .ok_or(ovf("Wiener NS chroma luma rows"))?
        .checked_sub(1 + usize::from(params.subsampling_y))
        .ok_or(bounds_err("Wiener NS chroma luma last y"))?;
    Ok(ChromaFilterContext {
        luma_start_x: checked_isize(params.luma_start_x, "Wiener NS chroma luma start x")?,
        luma_last_x: checked_isize(luma_last_x, "Wiener NS chroma luma last x")?,
        luma_last_y: checked_isize(luma_last_y, "Wiener NS chroma luma last y")?,
        subsampling_x: params.subsampling_x,
        subsampling_y: params.subsampling_y,
        cfl_ds_filter_index: usize::from(params.cfl_ds_filter_index % 3),
    })
}

fn checked_isize(value: usize, context: &'static str) -> Result<isize> {
    isize::try_from(value).map_err(|_| ovf(context))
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
    use fearless_simd::{Simd, i16x8, i16x16, prelude::*, u16x8};

    use crate::ReconSample;

    use super::{
        WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
        WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS, WIENER_NS_PREC_BITS,
    };

    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    pub(super) const REACH: usize = 8 + 2 * R;
    const TERMS: usize = WIENER_NS_CHROMA_COEFF_SLOTS + WIENER_NS_CONFIG_UV.len();

    pub(super) type Window<'a> = [&'a [u16; REACH]; 2 * R + 1];

    #[inline(always)]
    pub(super) fn padded_window<'c, S: Simd, T: ReconSample>(
        simd: S,
        rows: &[&[T]],
        c: usize,
        slide: bool,
        copy: &'c mut [[u16; REACH]; 2 * R + 1],
    ) -> Window<'c> {
        let fill = {
            #[inline(always)]
            |dy: usize, row: &mut [u16; REACH]| {
                let source = rows
                    .get(dy)
                    .and_then(|row| row.get(c..))
                    .unwrap_or_default();
                if let Some(words) = T::u16_slice(source) {
                    *row = [0; REACH];
                    let len = words.len().min(REACH);
                    row[..len].copy_from_slice(&words[..len]); // splot-copy-ok: zero-padded window
                } else {
                    let mut pad = [T::ZERO_BLOCK[0]; 16];
                    let pixels = source.first_chunk().unwrap_or_else(|| {
                        if let Some(full) = source.first_chunk::<REACH>() {
                            pad[..REACH].copy_from_slice(full); // splot-copy-ok: widen one filter window
                        } else {
                            pad[..source.len()].copy_from_slice(source); // splot-copy-ok: widen an incomplete window
                        }
                        &pad
                    });
                    row.copy_from_slice(&T::lanes(simd, pixels).as_array()[..REACH]); // splot-copy-ok: retain active samples
                }
            }
        };
        if slide {
            copy.copy_within(1.., 0); // splot-copy-ok: advance the five-row filter window
            fill(2 * R, &mut copy[2 * R]);
        } else {
            for (dy, row) in copy.iter_mut().enumerate() {
                fill(dy, row);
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

    #[inline(always)]
    pub(super) fn weights<S: Simd>(
        simd: S,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
    ) -> [i16x16<S>; TERMS / 2] {
        splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |i| i16x16::from_fn(simd, |j| coeffs[2 * i + (j & 1)]),
        )
    }

    #[inline(always)]
    pub(super) fn filter8<S: Simd>(
        simd: S,
        chroma: &Window<'_>,
        luma: &Window<'_>,
        weights: &[i16x16<S>; TERMS / 2],
        reads_luma: bool,
        max_sample: u16,
    ) -> [u16; 8] {
        let load = |window: &Window<'_>, dy: isize, dx: isize| -> i16x8<S> {
            u16x8::load_array_ref(simd, at(window, dy, dx)).bitcast()
        };
        let center = load(chroma, 0, 0);
        let (low, high) = simd.widen_i16x8(center);
        let mut sum = (simd.combine_i32x4(low, high) << WIENER_NS_PREC_BITS)
            + (1 << (WIENER_NS_PREC_BITS - 1));
        let dot = |a, b, weight| {
            let samples = simd.combine_i16x8(simd.zip_low_i16x8(a, b), simd.zip_high_i16x8(a, b));
            simd.pairwise_dot_product_i16x16(samples, weight)
        };
        let delta = |(dy, dx, _): (isize, isize, usize)| {
            load(chroma, dy, dx) + load(chroma, -dy, -dx) - (center + center)
        };
        for (&[a, b], &weight) in WIENER_NS_CONFIG_UV_PAIRS.as_chunks().0.iter().zip(weights) {
            sum += dot(delta(a), delta(b), weight);
        }
        if reads_luma {
            let base = load(luma, 0, 0);
            let delta = |(dy, dx, _)| load(luma, dy, dx) - base;
            let luma_weights = &weights[WIENER_NS_CHROMA_COEFF_SLOTS / 2..];
            for (&[a, b], &weight) in WIENER_NS_CONFIG_UV.as_chunks().0.iter().zip(luma_weights) {
                sum += dot(delta(a), delta(b), weight);
            }
        }
        let (lo, hi) = simd.split_i32x8(sum >> WIENER_NS_PREC_BITS);
        let out: u16x8<S> = simd
            .saturating_narrow_i32x4(lo, hi)
            .clamp(0, max_sample as i16)
            .bitcast();
        out.into()
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, Simd, SimdBase, SimdFrom, i16x8, u8x16, u16x8};

    use super::{
        LumaSimdSource, MODE_BLEND_BOX, MODE_BLEND_VERTICAL, MODE_PICK_EVEN,
        WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
        WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS,
    };

    #[expect(clippy::inline_always, reason = "hot NEON luma downsample group")]
    #[inline(always)]
    pub(super) fn downsample_group<
        S: Simd,
        T: LumaSimdSource + crate::ReconSample,
        const MODE: u8,
    >(
        simd: S,
        top0: &[T; 16],
        top1: &[T; 16],
        bot0: &[T; 16],
        bot1: &[T; 16],
    ) -> Option<fearless_simd::u16x16<S>> {
        let fearless_simd::Level::Neon(t) = simd.level() else {
            return None;
        };
        let chunk = |r| T::u8_slice(r).and_then(<[u8]>::first_chunk::<16>);
        let [lo, hi] =
            downsample_u8::<MODE>(t, chunk(top0)?, chunk(top1)?, chunk(bot0)?, chunk(bot1)?);
        let [lo, hi] = [u16x8::simd_from(t, lo), u16x8::simd_from(t, hi)]
            .map(|v| u16x8::load_array(simd, v.into()));
        Some(simd.combine_u16x8(lo, hi))
    }

    fearless_simd::kernel!(
        #[inline(always)]
        fn downsample_u8<const MODE: u8>(
            t: Neon,
            top0: &[u8; 16],
            top1: &[u8; 16],
            bot0: &[u8; 16],
            bot1: &[u8; 16],
        ) -> [uint16x8_t; 2] {
            let t0: uint8x16_t = u8x16::load_array_ref(t, top0).into();
            let t1: uint8x16_t = u8x16::load_array_ref(t, top1).into();
            if MODE == MODE_PICK_EVEN {
                let even = vuzp1q_u8(t0, t1);
                return [vmovl_u8(vget_low_u8(even)), vmovl_high_u8(even)];
            }
            let b0: uint8x16_t = u8x16::load_array_ref(t, bot0).into();
            let b1: uint8x16_t = u8x16::load_array_ref(t, bot1).into();
            if MODE == MODE_BLEND_VERTICAL {
                let te = vuzp1q_u8(t0, t1);
                let be = vuzp1q_u8(b0, b1);
                return [
                    vshrq_n_u16::<1>(vaddl_u8(vget_low_u8(te), vget_low_u8(be))),
                    vshrq_n_u16::<1>(vaddl_high_u8(te, be)),
                ];
            }
            let _ = MODE_BLEND_BOX;
            [
                vshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t0), b0)),
                vshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t1), b1)),
            ]
        }
    );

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
            u16x8::<Neon>::simd_from(t, low).store_slice(dst_lo);
            u16x8::<Neon>::simd_from(t, high).store_slice(dst_hi);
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

    /// Fold the center subtractions into two unused coefficient lanes.
    /// Each chroma pair subtracts its center twice and each luma tap once.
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
        let (uv, y) = coeffs.split_at(WIENER_NS_CHROMA_COEFF_SLOTS);
        let sum = |taps: &[i16]| taps.iter().copied().map(i32::from).sum::<i32>();
        let (Ok(uv_center), Ok(y_center)) =
            (i16::try_from(128 - 2 * sum(uv)), i16::try_from(-sum(y)))
        else {
            return false;
        };
        let mut lanes = [[0; 8]; 3];
        lanes.as_flattened_mut()[..WIENER_NS_CHROMA_COEFFS].copy_from_slice(coeffs); // splot-copy-ok: pack three weight vectors
        lanes[2][2] = uv_center;
        lanes[2][3] = y_center;
        let weights: [int16x8_t; 3] = lanes.map(|v| i16x8::load_array(t, v).into());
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
                    vmull_laneq_s16::<2>(vget_low_s16(center[0]), weights[2]),
                    vmull_high_laneq_s16::<2>(center[0], weights[2]),
                    vmull_laneq_s16::<2>(vget_low_s16(center[1]), weights[2]),
                    vmull_high_laneq_s16::<2>(center[1], weights[2]),
                ];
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
                            vaddq_s16(p[h], q[h])
                        });
                        mac!(terms, 0, WIENER_NS_CONFIG_UV_PAIRS[$j].2 as i32);
                    })*};
                }
                chroma_pairs!(0 1 2 3 4 5);
                if let Some(luma_rows) = &luma_rows {
                    let Some(luma_group) = group(luma_rows, c) else {
                        return false;
                    };
                    mac!(u16_load16(t, &luma_group, R, R), 2, 3);
                    macro_rules! luma_taps {
                        ($($i:literal)*) => {$({
                            const SLOT: usize = $i + WIENER_NS_CHROMA_COEFF_SLOTS;
                            let (dy, dx, _) = WIENER_NS_CONFIG_UV[$i];
                            let terms = u16_load16(t, &luma_group, tap(dy), tap(dx));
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
