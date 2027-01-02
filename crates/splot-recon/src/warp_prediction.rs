// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.19 block-warp and § 7.13.3.20 extended-warp prediction kernels.

use std::sync::LazyLock;

use fearless_simd::{
    i16x8, i16x16, i32x4, i32x8, i64x2, prelude::*, u8x16, u8x32, u16x8, u16x16, u64x2,
};
use splot_core::simd::SimdBackend;
use splot_core::tables::warp_filter::{EXT_WARPED_FILTERS, WARPED_FILTERS};

use crate::PlaneSlice;
use crate::error::{Result, bounds_err, len_err, ovf, param_err, stride_err};
use crate::format::{BitDepth, ReconSample};
use crate::intra_dc_math::resolve_divisor_32;
use crate::math::round2;
use crate::math::{round2_i32, round2_signed, round2_signed_i32};

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
pub(crate) mod eight_bit;
mod ext_unit;
#[cfg(target_arch = "x86_64")]
mod fixed;

/// AV2 § 7.13.3.19 block-warp predictor side length in samples.
pub const WARPED_BLOCK_SIZE: usize = 8;

const WARPEDMODEL_PREC_BITS: u32 = 16;
const REF_SCALE_SHIFT: u32 = 14;
const SCALE_SUBPEL_BITS: u32 = 10;
const WARPEDDIFF_PREC_BITS: u32 = 10;
const WARP_PARAM_REDUCE_BITS: u32 = 6;
const WARPEDPIXEL_PREC_SHIFTS: i32 = 1 << 6;
const WARP_FILTER_CENTER: i32 = 3 * WARPEDPIXEL_PREC_SHIFTS;
const INTER_ROUND0: u32 = 3;
const INTER_ROUND1_NON_COMPOUND: u32 = 11;
const INTER_ROUND1_COMPOUND: u32 = 7;
const WARP_INTERMEDIATE_ROWS: usize = 15;
const WARP_FILTER_TAPS: usize = 8;
const WARP_PARAM_CLIP_LOW: i32 = -32_768;
const WARP_PARAM_CLIP_HIGH: i32 = 32_767 - (1 << (WARP_PARAM_REDUCE_BITS - 1));
const WARP_SHEAR_LIMIT: i32 = 3i32 << WARPEDMODEL_PREC_BITS;

type Intermediate = [[i16; WARPED_BLOCK_SIZE]; WARP_INTERMEDIATE_ROWS];

/// AV2 `Default_Warp_Params`6` identity affine model (§ 7.12.2.11 / § 7.13.3.19).
pub const IDENTITY_WARP_PARAMS: [i32; 6] = [
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
];

/// AV2 § 7.13.3.19 block-warp prediction parameters for one 8x8 section.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WarpPredictBlockParams {
    /// Affine model `warpParams`0..6` at `WARPEDMODEL_PREC_BITS` precision.
    pub warp_params: [i32; 6],
    /// Top-left x coordinate in the current plane.
    pub block_x: i32,
    /// Top-left y coordinate in the current plane.
    pub block_y: i32,
    /// Horizontal chroma subsampling (`0` for luma).
    pub subsampling_x: u8,
    /// Vertical chroma subsampling (`0` for luma).
    pub subsampling_y: u8,
    /// Horizontal reference-to-current scale in `REF_SCALE_SHIFT` precision.
    pub reference_scale_x: i32,
    /// Vertical reference-to-current scale in `REF_SCALE_SHIFT` precision.
    pub reference_scale_y: i32,
    /// Inclusive left reference-sampling bound (`firstX`).
    pub first_x: i32,
    /// Inclusive top reference-sampling bound (`firstY`).
    pub first_y: i32,
    /// Inclusive right reference-sampling bound (`lastX`).
    pub last_x: i32,
    /// Inclusive bottom reference-sampling bound (`lastY`).
    pub last_y: i32,
    /// Active bit depth for final `Clip1`.
    pub bit_depth: BitDepth,
}

impl WarpPredictBlockParams {
    const fn bounds(&self) -> [i32; 4] {
        [self.first_x, self.first_y, self.last_x, self.last_y]
    }

    const fn at(&self, block_x: i32, block_y: i32) -> Self {
        Self {
            block_x,
            block_y,
            ..*self
        }
    }
}

/// Validated affine-warp setup reusable across the 8x8 sections of one block.
#[derive(Clone, Copy, Debug)]
pub struct PreparedWarpPrediction<'p> {
    params: &'p WarpPredictBlockParams,
    shear: WarpShear,
}

impl<'p> PreparedWarpPrediction<'p> {
    /// Validates warp parameters and derives the § 7.13.3.21 shear.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn new(params: &'p WarpPredictBlockParams) -> Result<Self> {
        validate_params(params)?;
        Ok(Self {
            params,
            shear: setup_shear(params.warp_params)?,
        })
    }

    /// Binds a [`WarpShear`] of `params.warp_params` to the block parameters of one plane.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn with_shear(params: &'p WarpPredictBlockParams, shear: WarpShear) -> Result<Self> {
        validate_params(params)?;
        Ok(Self { params, shear })
    }

    /// Writes one 8x8 section using the prepared affine-warp setup and `backend`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn predict_block_into_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        reference: &PlaneSlice<'_, T>,
        block_x: i32,
        block_y: i32,
        is_compound: bool,
        output: &mut [i32; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE],
    ) -> Result<()> {
        let params = self.params.at(block_x, block_y);
        let round1 = if is_compound {
            INTER_ROUND1_COMPOUND
        } else {
            INTER_ROUND1_NON_COMPOUND
        };
        let rows = output.as_chunks_mut::<WARPED_BLOCK_SIZE>().0;
        let tables = warp_tables();
        splot_core::with_simd!(backend, simd => {
            warp_predict_section(
                backend,
                simd,
                reference,
                (&params, &self.shear),
                (round1, tables),
                |row, rounded| {
                    rounded.store_array(&mut rows[row]);
                    Ok(())
                },
            )
        })
    }

    fn check_block_pos(x: usize, y: usize, width: usize, height: usize) -> Result<()> {
        let fits = |s: usize, n: usize| s.checked_add(n).is_some_and(|e| i32::try_from(e).is_ok());
        if !fits(x, width) || !fits(y, height) {
            return Err(ovf("warp block position"));
        }
        Ok(())
    }

    /// Predicts a compound `width` x `height` block into packed `output` (`width * height` samples) using `backend`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn predict_compound_into_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        reference: &PlaneSlice<'_, T>,
        [x, y, width, height]: [usize; 4],
        output: &mut [i32],
    ) -> Result<()> {
        Self::check_block_pos(x, y, width, height)?;
        let needed = width
            .checked_mul(height)
            .filter(|&len| len <= output.len())
            .ok_or(len_err(width.saturating_mul(height), output.len()))?;
        let output = &mut output[..needed];
        let tables = warp_tables();
        splot_core::with_simd!(backend, simd => {
            for local_y in (0..height).step_by(WARPED_BLOCK_SIZE) {
                let section_h = (height - local_y).min(WARPED_BLOCK_SIZE);
                for local_x in (0..width).step_by(WARPED_BLOCK_SIZE) {
                    let section_w = (width - local_x).min(WARPED_BLOCK_SIZE);
                    let params = self.params.at((x + local_x) as i32, (y + local_y) as i32);
                    warp_predict_section(
                        backend,
                        simd,
                        reference,
                        (&params, &self.shear),
                        (INTER_ROUND1_COMPOUND, tables),
                        |row, rounded| {
                            if row < section_h {
                                let dst = &mut output[(local_y + row) * width + local_x..][..section_w];
                                if let Ok(full) = <&mut [i32; WARPED_BLOCK_SIZE]>::try_from(&mut *dst) {
                                    rounded.store_array(full);
                                } else {
                                    dst.copy_from_slice(&rounded.as_array()[..section_w]); // splot-copy-ok: partial compound warp section tail
                                }
                            }
                            Ok(())
                        },
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Predicts a non-compound `width` x `height` block into strided `output` using `backend`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn predict_clipped_into_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        reference: &PlaneSlice<'_, T>,
        [x, y, width, height]: [usize; 4],
        output: &mut [T],
        stride: usize,
    ) -> Result<()> {
        crate::intra_dc_math::validate_sample_type::<T>(self.params.bit_depth)?;
        Self::check_block_pos(x, y, width, height)?;
        if stride < width {
            return Err(stride_err(stride, width));
        }
        let span = height
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(stride))
            .and_then(|start| start.checked_add(width))
            .filter(|&span| span <= output.len())
            .ok_or(len_err(height.saturating_mul(stride), output.len()))?;
        let output = &mut output[..span];
        splot_core::with_simd!(backend, simd => self.clipped_sections(backend, simd, reference, [x, y, width, height], (output, stride)))
    }

    #[inline(never)]
    fn clipped_sections<S: Simd, T: ReconSample>(
        &self,
        backend: SimdBackend,
        simd: S,
        reference: &PlaneSlice<'_, T>,
        block: [usize; 4],
        (output, stride): (&mut [T], usize),
    ) -> Result<()> {
        let [x, y, width, height] = block;
        splot_core::in_scope!(simd, {
            if self.translation_two_tap_into(simd, reference, block, output, stride)? {
                return Ok(());
            }
            let sections = width.div_ceil(WARPED_BLOCK_SIZE);
            let mut tables = None;
            for local_y in (0..height.div_ceil(WARPED_BLOCK_SIZE)).map(|s| s * WARPED_BLOCK_SIZE) {
                let section_h = (height - local_y).min(WARPED_BLOCK_SIZE);
                let row = self.params.at(x as i32, (y + local_y) as i32);
                let written = match output.get_mut(local_y * stride..) {
                    Some(target) if section_h == WARPED_BLOCK_SIZE => {
                        let count = width / WARPED_BLOCK_SIZE;
                        eight_bit::put_row(
                            backend,
                            reference,
                            &row,
                            &self.shear,
                            count,
                            target,
                            stride,
                        )
                    }
                    _ => 0,
                };
                if written.count_ones() as usize == sections {
                    continue;
                }
                let t = *tables.get_or_insert_with(warp_tables);
                for section in (0..sections).filter(|&s| s >= 64 || written >> s & 1 == 0) {
                    let (at, dst) = (
                        [section * WARPED_BLOCK_SIZE, local_y],
                        (&mut *output, stride),
                    );
                    self.clipped_section(backend, simd, reference, (block, at), t, dst)?;
                }
            }
            Ok(())
        })
    }

    #[cold]
    #[inline(never)]
    fn clipped_section<S: Simd, T: ReconSample>(
        &self,
        backend: SimdBackend,
        simd: S,
        reference: &PlaneSlice<'_, T>,
        ([x, y, width, height], [local_x, local_y]): ([usize; 4], [usize; 2]),
        tables: WarpTables<'_>,
        (output, stride): (&mut [T], usize),
    ) -> Result<()> {
        let params = self.params.at((x + local_x) as i32, (y + local_y) as i32);
        let section_w = (width - local_x).min(WARPED_BLOCK_SIZE);
        let section_h = (height - local_y).min(WARPED_BLOCK_SIZE);
        let max_sample = self.params.bit_depth.max_sample() as i16;
        splot_core::in_scope!(simd, {
            warp_predict_section(
                backend,
                simd,
                reference,
                (&params, &self.shear),
                (INTER_ROUND1_NON_COMPOUND, tables),
                |row, rounded| {
                    splot_core::in_scope!(simd, {
                        if row < section_h {
                            let start = (local_y + row) * stride + local_x;
                            let (low, high) = rounded.split();
                            store_clipped_row(
                                simd,
                                &mut output[start..start + section_w],
                                low.saturating_narrow(high),
                                max_sample,
                            );
                        }
                        Ok(())
                    })
                },
            )
        })
    }

    #[inline]
    fn translation_two_tap_into<S: Simd, T: ReconSample>(
        &self,
        simd: S,
        reference: &PlaneSlice<'_, T>,
        [x, y, width, height]: [usize; 4],
        output: &mut [T],
        stride: usize,
    ) -> Result<bool> {
        let max_sample = self.params.bit_depth.max_sample() as i16;
        if self.params.warp_params[2..]
            .iter()
            .zip(&IDENTITY_WARP_PARAMS[2..])
            .fold(0, |diff, (&a, &b)| diff | (a ^ b))
            != 0
            || !width.is_multiple_of(WARPED_BLOCK_SIZE)
        {
            return Ok(false);
        }
        let projected = project_section_center(&self.params.at(x as i32, y as i32))?;
        let (Some(high), Some(vertical_high)) =
            (two_tap_phase(projected.sx4), two_tap_phase(projected.sy4))
        else {
            return Ok(false);
        };
        let first_tap = TWO_TAP_FIRST as i64 - 7;
        let first_col = i64::from(projected.x4_int) + first_tap;
        let first_row = i64::from(projected.y4_int) + first_tap;
        let params = self.params;
        let last_col = i64::from(params.last_x).min(reference.width() as i64 - 1);
        let last_row = i64::from(params.last_y).min(reference.height() as i64 - 1);
        if first_col < i64::from(params.first_x)
            || first_row < i64::from(params.first_y)
            || first_col + width as i64 > last_col
            || first_row + height as i64 > last_row
        {
            return Ok(false);
        }
        let (first_col, first_row) = (first_col as usize, first_row as usize);
        let lanes = |source: &[T], col| warp_source_lanes(simd, source, col);
        let wide = |source: &[T], col| {
            let [lo, hi] = warp_span(simd, source, col);
            lo.combine(hi)
        };
        let mut col = 0;
        while col + 16 <= width {
            two_tap_strip(
                simd,
                reference,
                wide,
                [first_col + col, first_row, height, high],
                vertical_high,
                &mut output[col..],
                stride,
                max_sample,
            );
            col += 16;
        }
        if col < width {
            two_tap_strip(
                simd,
                reference,
                lanes,
                [first_col + col, first_row, height, high],
                vertical_high,
                &mut output[col..],
                stride,
                max_sample,
            );
        }
        Ok(true)
    }
}

#[inline(always)]
fn two_tap_strip<S, T, V, const N: usize>(
    simd: S,
    reference: &PlaneSlice<'_, T>,
    load: impl Fn(&[T], usize) -> V,
    [first_col, first_row, height, high]: [usize; 4],
    vertical_high: usize,
    output: &mut [T],
    stride: usize,
    max_sample: i16,
) where
    S: Simd,
    T: ReconSample,
    V: SimdInt<S, Element = i16, Array = [i16; N]>,
{
    let horizontal = |row| {
        let source = reference.row(row);
        two_tap_horizontal(|col| load(source, col), first_col, high)
    };
    let mut top = horizontal(first_row);
    for row in 0..height {
        let bottom = horizontal(first_row + row + 1);
        let rounded = two_tap_vertical(top, bottom, vertical_high, INTER_ROUND1_NON_COMPOUND);
        let at = row * stride;
        store_clipped_row(simd, &mut output[at..at + N], rounded, max_sample);
        top = bottom;
    }
}

#[inline(always)]
fn store_clipped_row<S, T, V, const N: usize>(
    simd: S,
    target: &mut [T],
    rounded: V,
    max_sample: i16,
) where
    S: Simd,
    T: ReconSample,
    V: SimdInt<S, Element = i16, Array = [i16; N]>,
{
    let clipped = rounded.clamp(0, max_sample);
    if let Some(target) = T::u16_slice_mut(target).and_then(<[u16]>::first_chunk_mut::<N>) {
        *target = clipped.to_array().map(|lane| lane as u16);
        return;
    }
    let rows = clipped.as_slice().as_chunks::<WARPED_BLOCK_SIZE>().0;
    for (target, lanes) in target.chunks_mut(WARPED_BLOCK_SIZE).zip(rows) {
        let lanes = i16x8::load_array_ref(simd, lanes).bitcast::<u16x8<S>>();
        if let Some(target) = T::u16_slice_mut(target) {
            match target.first_chunk_mut() {
                Some(target) => lanes.store_array(target),
                None => store_lanes(target, &lanes.to_array()),
            }
        } else if let Some(target) = T::u8_slice_mut(target) {
            let bytes = lanes.narrow(lanes).bitcast::<u64x2<S>>()[0].to_le_bytes();
            match target.first_chunk_mut() {
                Some(target) => *target = bytes,
                None => store_lanes(target, &bytes),
            }
        }
    }
}

#[cold]
#[inline(never)]
fn store_lanes<E: Copy>(target: &mut [E], lanes: &[E]) {
    target.copy_from_slice(&lanes[..target.len()]); // splot-copy-ok: partial store of a vector row clipped at the frame edge
}

const EXT_WARP_TAPS: usize = 6;
const EXT_WARP_ROUND_BITS: u32 = 10;
const MAX_REFERENCE_SCALE: i32 = 2 << REF_SCALE_SHIFT;
const MAX_EXT_WARP_INTERMEDIATE_ROWS: usize = 64;

/// Output destination for [`ext_warp_predict_block_with`].
pub enum ExtWarpOutput<'a, T: ReconSample> {
    /// Clipped non-compound samples written into a strided plane buffer.
    Clipped {
        /// Destination sample slice starting at block `(0, 0)`.
        output: &'a mut [T],
        /// Destination row stride in samples.
        stride: usize,
    },
    /// Unclipped compound intermediates written into a packed `width * height` slice.
    Compound(&'a mut [i32]),
}

#[derive(Clone, Copy)]
enum WarpRef<'a> {
    U8(&'a PlaneSlice<'a, u8>),
    U16(&'a PlaneSlice<'a, u16>),
}

impl<'a> WarpRef<'a> {
    fn of<T: ReconSample>(r: &'a PlaneSlice<'a, T>) -> Result<Self> {
        r.as_u8()
            .map(Self::U8)
            .or_else(|| r.as_u16().map(Self::U16))
            .ok_or(param_err("extended-warp reference"))
    }

    fn width(self) -> usize {
        match self {
            Self::U8(r) => r.width(),
            Self::U16(r) => r.width(),
        }
    }
}

enum WarpTarget<'a> {
    ClippedU8(&'a mut [u8], usize),
    ClippedU16(&'a mut [u16], usize),
    Compound(&'a mut [i32]),
}

impl<'a> WarpTarget<'a> {
    fn of<T: ReconSample>(
        target: &'a mut ExtWarpOutput<'_, T>,
        bit_depth: BitDepth,
    ) -> Result<Self> {
        match target {
            ExtWarpOutput::Clipped { output, stride } => {
                crate::intra_dc_math::validate_sample_type::<T>(bit_depth)?;
                let bad = param_err("extended-warp output");
                if T::MAX_VALUE <= 255 {
                    Ok(Self::ClippedU8(
                        T::u8_slice_mut(output).ok_or(bad)?,
                        *stride,
                    ))
                } else {
                    Ok(Self::ClippedU16(
                        T::u16_slice_mut(output).ok_or(bad)?,
                        *stride,
                    ))
                }
            }
            ExtWarpOutput::Compound(samples) => Ok(Self::Compound(samples)),
        }
    }
}

/// AV2 § 7.13.3.20 extended block warp over all 4x4 units of a `width` x `height` block, for every plane in `planes` that shares `params`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn ext_warp_predict_block_with<T: ReconSample>(
    backend: SimdBackend,
    planes: &mut [(&PlaneSlice<'_, T>, ExtWarpOutput<'_, T>)],
    params: &WarpPredictBlockParams,
    size: [usize; 2],
    bounds: impl Fn(usize, usize) -> [i32; 4],
) -> Result<()> {
    match planes {
        [] => ext_warp_predict_block_raw(backend, &mut [], params, size, &bounds),
        [(r0, t0)] => {
            let mut raw = [(WarpRef::of(r0)?, WarpTarget::of(t0, params.bit_depth)?)];
            ext_warp_predict_block_raw(backend, &mut raw, params, size, &bounds)
        }
        [(r0, t0), (r1, t1)] => {
            let mut raw = [
                (WarpRef::of(r0)?, WarpTarget::of(t0, params.bit_depth)?),
                (WarpRef::of(r1)?, WarpTarget::of(t1, params.bit_depth)?),
            ];
            ext_warp_predict_block_raw(backend, &mut raw, params, size, &bounds)
        }
        many => {
            let mut raw: Vec<_> = many
                .iter_mut()
                .map(|(r, t)| Ok((WarpRef::of(r)?, WarpTarget::of(t, params.bit_depth)?)))
                .collect::<Result<_>>()?;
            ext_warp_predict_block_raw(backend, &mut raw, params, size, &bounds)
        }
    }
}

fn ext_warp_predict_block_raw(
    backend: SimdBackend,
    planes: &mut [(WarpRef<'_>, WarpTarget<'_>)],
    params: &WarpPredictBlockParams,
    [width, height]: [usize; 2],
    bounds: &dyn Fn(usize, usize) -> [i32; 4],
) -> Result<()> {
    validate_params(params)?;
    if !width.is_multiple_of(4) || !height.is_multiple_of(4) {
        return Err(param_err("extended-warp block size"));
    }
    for (_, target) in &*planes {
        let (stride, actual) = match target {
            WarpTarget::ClippedU8(output, stride) => (*stride, output.len()),
            WarpTarget::ClippedU16(output, stride) => (*stride, output.len()),
            WarpTarget::Compound(samples) => (width, samples.len()),
        };
        if stride < width {
            return Err(stride_err(stride, width));
        }
        if width > 0 && height > 0 {
            let needed = (height - 1)
                .checked_mul(stride)
                .and_then(|rows| rows.checked_add(width))
                .ok_or(ovf("extended-warp output span"))?;
            if needed > actual {
                return Err(len_err(needed, actual));
            }
        }
    }
    let max_sample = params.bit_depth.max_sample() as i16;
    let (columns, rows) = (width / 4, height / 4);
    splot_core::with_simd!(backend, simd => {
        for top in (0..rows).step_by(2) {
            for left in (0..columns).step_by(2) {
                let [first_x, first_y, last_x, last_y] = bounds(left * 4, top * 4);
                if first_x > last_x || first_y > last_y {
                    return Err(bounds_err("WarpReferenceBounds"));
                }
                let bounded = WarpPredictBlockParams { first_x, first_y, last_x, last_y, ..*params };
                for i4 in top..(top + 2).min(rows) {
                    for j4 in left..(left + 2).min(columns) {
                        let unit = ext_warp_unit(&bounded, i4, j4)?;
                        for (reference, target) in &mut *planes {
                            let (round1, stride) = match target {
                                WarpTarget::ClippedU8(_, stride) | WarpTarget::ClippedU16(_, stride) => (INTER_ROUND1_NON_COMPOUND, *stride),
                                WarpTarget::Compound(_) => (INTER_ROUND1_COMPOUND, width),
                            };
                            let [rows01, rows23] =
                                ext_warp_predict_unit_simd(simd, *reference, &bounded, unit, round1)?;
                            let at = 4 * (i4 * stride + j4);
                            let clip = || {
                                [rows01, rows23].map(|pair| {
                                    let (first, second) = pair.split();
                                    let rows = first.saturating_narrow(second);
                                    rows.clamp(0, max_sample).bitcast::<u16x8<_>>()
                                })
                            };
                            match target {
                                WarpTarget::ClippedU8(output, _) => {
                                    let [top, bottom] = clip();
                                    let rows = top.narrow(bottom).to_array();
                                    put_unit(output, at, stride, rows.as_chunks().0)?;
                                }
                                WarpTarget::ClippedU16(output, _) => {
                                    let [top, bottom] = clip();
                                    let rows = top.combine(bottom).to_array();
                                    put_unit(output, at, stride, rows.as_chunks().0)?;
                                }
                                WarpTarget::Compound(samples) => {
                                    let rows = [rows01.to_array(), rows23.to_array()];
                                    let rows = rows.as_flattened().as_chunks().0;
                                    put_unit(samples, at, stride, rows)?;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })
}

#[inline(always)]
fn put_unit<E: Copy>(output: &mut [E], at: usize, stride: usize, rows: &[[E; 4]]) -> Result<()> {
    let actual = output.len();
    let rest = output.get_mut(at..).unwrap_or_default();
    for (row, lanes) in rows.iter().enumerate() {
        let start = row * stride;
        *rest
            .get_mut(start..)
            .and_then(<[E]>::first_chunk_mut::<4>)
            .ok_or(len_err(at + start + 4, actual))? = *lanes;
    }
    Ok(())
}

/// The projected centre of a 4x4 unit in the plane, with the filter steps of a scaled reference.
type ExtWarpUnit = ([i64; 2], Option<[i64; 2]>);

#[inline]
fn ext_warp_unit(params: &WarpPredictBlockParams, i4: usize, j4: usize) -> Result<ExtWarpUnit> {
    let (sub_x, sub_y) = (
        u32::from(params.subsampling_x),
        u32::from(params.subsampling_y),
    );
    let src_x = checked_ext_warp_source(params.block_x, j4, sub_x, "extended-warp source x")?;
    let src_y = checked_ext_warp_source(params.block_y, i4, sub_y, "extended-warp source y")?;
    let (dst_x, dst_y) =
        project_pair(&params.warp_params, src_x, src_y, "extended-warp projected")?;
    let centre = [dst_x >> sub_x, dst_y >> sub_y];
    let scales = [params.reference_scale_x, params.reference_scale_y];
    if scales == [1 << REF_SCALE_SHIFT; 2] {
        return Ok((centre, None));
    }
    let scale_coord = |coord: i64, scale: i32| -> Result<i64> {
        let scaled = coord
            .checked_sub(2 << WARPEDMODEL_PREC_BITS)
            .and_then(|v| v.checked_mul(i64::from(scale)))
            .ok_or(ovf("scaled extended-warp projection"))?;
        Ok(round2_signed(scaled, REF_SCALE_SHIFT))
    };
    let steps = scales.map(|scale| {
        i64::from(round2_signed_i32(
            scale,
            REF_SCALE_SHIFT - SCALE_SUBPEL_BITS,
        )) << (WARPEDMODEL_PREC_BITS - SCALE_SUBPEL_BITS)
    });
    let centre = [
        scale_coord(centre[0], scales[0])?,
        scale_coord(centre[1], scales[1])?,
    ];
    Ok((centre, Some(steps)))
}

#[inline]
fn ext_warp_predict_unit_simd<S: Simd>(
    simd: S,
    reference: WarpRef<'_>,
    params: &WarpPredictBlockParams,
    ([x4, y4], steps): ExtWarpUnit,
    round1: u32,
) -> Result<[i32x8<S>; 2]> {
    if let Some(steps) = steps {
        let out = ext_warp_predict_scaled(simd, reference, params, [x4, y4], steps, round1)?;
        let halves = out.as_chunks::<8>().0;
        return Ok([
            i32x8::load_array_ref(simd, &halves[0]),
            i32x8::load_array_ref(simd, &halves[1]),
        ]);
    }
    let to_i32 = |v: i64, ctx| i32::try_from(v).map_err(|_| ovf(ctx));
    let ix4 = to_i32(x4 >> WARPEDMODEL_PREC_BITS, "extended-warp projected x")?;
    let iy4 = to_i32(y4 >> WARPEDMODEL_PREC_BITS, "extended-warp projected y")?;
    let phase_x = ext_warp_phase(round2_i32((x4 & 0xffff) as i32, EXT_WARP_ROUND_BITS))?;
    let phase_y = ext_warp_phase(round2_i32((y4 & 0xffff) as i32, EXT_WARP_ROUND_BITS))?;
    let intermediate = match reference {
        WarpRef::U8(r) => ext_warp_first_pass(simd, r, params, [ix4, iy4], phase_x),
        WarpRef::U16(r) => ext_warp_first_pass(simd, r, params, [ix4, iy4], phase_x),
    };
    Ok(ext_unit::vertical(simd, &intermediate, phase_y, round1))
}

fn ext_warp_phase(offs: i32) -> Result<usize> {
    usize::try_from(offs)
        .ok()
        .filter(|&offs| offs < EXT_WARPED_FILTERS.len())
        .ok_or(param_err("WarpFilterOffsetOutOfRange"))
}

#[expect(
    clippy::inline_always,
    reason = "the interior unit must inline into the plane loop"
)]
#[inline(always)]
fn ext_warp_first_pass<S: Simd, T: ReconSample>(
    simd: S,
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    [ix4, iy4]: [i32; 2],
    phase_x: usize,
) -> [i16x8<S>; 5] {
    let (x, y, zero) = (i64::from(ix4), i64::from(iy4), i16x8::splat(simd, 0));
    if x - 4 >= i64::from(params.first_x.max(0))
        && x + 4 <= i64::from(params.last_x)
        && x + 5 <= reference.width() as i64
        && y - 4 >= i64::from(params.first_y.max(0))
        && y + 4 <= i64::from(params.last_y)
        && y + 4 < reference.readable_rows() as i64
        && let Some((samples, stride)) = reference.rows_from((iy4 - 4) as usize)
        && let Some(window) = samples.get((ix4 - 4) as usize..)
        && let Some(window) = window.get(..8 * stride + 9)
    {
        return ext_unit::horizontal(
            simd,
            phase_x,
            #[inline(always)]
            |k| {
                let row = window.get(k * stride..).and_then(<[T]>::first_chunk::<9>);
                let lanes = |col| row.map_or(zero, |row| warp_source_lanes(simd, row, col));
                [lanes(0), lanes(1)]
            },
        );
    }
    ext_warp_clamped(simd, reference, params, [ix4, iy4], phase_x)
}

#[inline(never)]
fn ext_warp_clamped<S: Simd, T: ReconSample>(
    simd: S,
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    [ix4, iy4]: [i32; 2],
    phase_x: usize,
) -> [i16x8<S>; 5] {
    splot_core::in_scope!(simd, {
        let bounds = [params.first_x, params.last_x];
        let cols = clamped_columns(simd, reference.width(), ix4 - 4, bounds);
        ext_unit::horizontal(simd, phase_x, |k| {
            let row = (iy4 + k as i32 - 4).clamp(params.first_y, params.last_y) as usize;
            let (first, rest) = clamped_span(simd, reference.row(row), cols);
            [first, first.slide::<1>(rest)]
        })
    })
}

const _: () = {
    let mut index = 0;
    while index < EXT_WARPED_FILTERS.len() * EXT_WARP_TAPS {
        let tap = EXT_WARPED_FILTERS[index / EXT_WARP_TAPS][index % EXT_WARP_TAPS];
        assert!(tap == tap as i16 as i32);
        index += 1;
    }
};

#[inline(never)]
fn ext_warp_predict_scaled<S: Simd>(
    simd: S,
    reference: WarpRef<'_>,
    params: &WarpPredictBlockParams,
    [x4, y4]: [i64; 2],
    [step_x, step_y]: [i64; 2],
    round1: u32,
) -> Result<[i32; 16]> {
    let phase = |s: i64| -> Result<&'static [i32; EXT_WARP_TAPS]> {
        let off = i32::try_from(round2(s, EXT_WARP_ROUND_BITS))
            .map_err(|_| ovf("scaled extended-warp filter offset"))?;
        Ok(&EXT_WARPED_FILTERS[ext_warp_phase(off)?])
    };
    let (ix4, iy4) = (x4 >> WARPEDMODEL_PREC_BITS, y4 >> WARPEDMODEL_PREC_BITS);
    let intermediate_height =
        usize::try_from(((y4 + step_y * 3) >> WARPEDMODEL_PREC_BITS) - iy4 + EXT_WARP_TAPS as i64)
            .ok()
            .filter(|&r| r <= MAX_EXT_WARP_INTERMEDIATE_ROWS)
            .ok_or(ovf("scaled extended-warp intermediate height"))?;
    let first_col =
        i32::try_from(ix4 - 2).map_err(|_| ovf("scaled extended-warp source column"))?;
    let (mut offsets, mut horiz_taps, mut rows, mut vert_taps) = (
        [0usize; 4],
        [[0i16; 8]; 4],
        [0usize; 4],
        [&EXT_WARPED_FILTERS[0]; 4],
    );
    for l in 0..4 {
        let (sx, sy) = (x4 + step_x * l as i64, y4 + step_y * l as i64);
        offsets[l] = usize::try_from((sx >> WARPEDMODEL_PREC_BITS) - ix4)
            .ok()
            .filter(|o| o + EXT_WARP_TAPS <= 16)
            .ok_or(ovf("scaled extended-warp source span"))?;
        for (slot, &tap) in horiz_taps[l].iter_mut().zip(phase(sx & 0xffff)?) {
            *slot = tap as i16;
        }
        rows[l] = usize::try_from((sy >> WARPEDMODEL_PREC_BITS) - iy4)
            .ok()
            .filter(|r| r + EXT_WARP_TAPS <= intermediate_height)
            .ok_or(ovf("scaled extended-warp intermediate row"))?;
        vert_taps[l] = phase(sy & 0xffff)?;
    }
    Ok(splot_core::in_scope!(simd, {
        let columns = clamped_columns(
            simd,
            reference.width(),
            first_col,
            [params.first_x, params.last_x],
        );
        let fold =
            |a: i32x4<S>, b: i32x4<S>| simd.unzip_low_i32x4(a, b) + simd.unzip_high_i32x4(a, b);
        let mut intermediate = [[0i32; 4]; MAX_EXT_WARP_INTERMEDIATE_ROWS];
        for (k, row_out) in intermediate
            .iter_mut()
            .enumerate()
            .take(intermediate_height)
        {
            let row = (iy4 + k as i64 - 2)
                .clamp(i64::from(params.first_y), i64::from(params.last_y))
                as usize;
            let (low, high) = match reference {
                WarpRef::U8(r) => clamped_span(simd, r.row(row), columns),
                WarpRef::U16(r) => clamped_span(simd, r.row(row), columns),
            };
            let line = [low.to_array(), high.to_array(), [0; 8]];
            let dot = |l: usize| {
                let lanes = line.as_flattened()[offsets[l]..]
                    .first_chunk::<8>()
                    .copied()
                    .unwrap_or_default();
                simd.pairwise_dot_product_i16x8(
                    i16x8::load_array(simd, lanes),
                    i16x8::load_array(simd, horiz_taps[l]),
                )
            };
            *row_out = ((fold(fold(dot(0), dot(1)), fold(dot(2), dot(3)))
                + (1 << (INTER_ROUND0 - 1)))
                >> INTER_ROUND0)
                .to_array();
        }
        let mut out = [0i32; 16];
        for (k, out) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let sums = intermediate[rows[k]..]
                .iter()
                .zip(vert_taps[k])
                .fold(i32x4::splat(simd, 0), |s, (r, &t)| {
                    s + i32x4::load_array(simd, *r) * t
                });
            *out = ((sums + (1i32 << (round1 - 1))) >> round1).to_array();
        }
        out
    }))
}

/// Writes one AV2 § 7.13.3.19 block-warp prediction into `output` using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn warp_predict_block_into_with<T: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    is_compound: bool,
    output: &mut [i32; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE],
) -> Result<()> {
    PreparedWarpPrediction::new(params)?.predict_block_into_with(
        backend,
        reference,
        params.block_x,
        params.block_y,
        is_compound,
        output,
    )
}

#[inline]
fn warp_predict_section<S: Simd, T: ReconSample>(
    backend: SimdBackend,
    simd: S,
    reference: &PlaneSlice<'_, T>,
    (params, shear): (&WarpPredictBlockParams, &WarpShear),
    (round1, tables): (u32, WarpTables<'_>),
    store: impl FnMut(usize, i32x8<S>) -> Result<()>,
) -> Result<()> {
    let projected = project_section_center(params)?;
    let origin = interior_warp_source_origin(reference, params, &projected);
    let skip_full_8tap =
        shear.alpha == 0 && shear.beta == 0 && two_tap_phase(projected.sx4).is_some();
    let (ps, rt) = ((params, shear), (round1, tables));
    if !skip_full_8tap
        && let Some(rows) = eight_bit::section(backend, reference, ps, &projected, origin, rt)
    {
        let mut store = store;
        for (row, values) in rows.into_iter().enumerate() {
            store(row, i32x8::load_array(simd, values))?;
        }
        return Ok(());
    }
    let vertical_two_tap = (shear.gamma == 0 && shear.delta == 0)
        .then(|| two_tap_phase(projected.sy4))
        .flatten();
    let row_range = if vertical_two_tap.is_some() {
        TWO_TAP_FIRST..TWO_TAP_FIRST + WARPED_BLOCK_SIZE + 1
    } else {
        0..WARP_INTERMEDIATE_ROWS
    };
    let mut intermediate = [[0i16; WARPED_BLOCK_SIZE]; WARP_INTERMEDIATE_ROWS];
    let direct = if let Some((first_col, first_row)) = origin {
        let stride = reference.stride_samples();
        Some((reference.samples(), stride, first_row * stride + first_col))
    } else if let Some((col, row)) = projected
        .x4_int
        .checked_sub(7)
        .zip(projected.y4_int.checked_sub(7))
    {
        reference.direct_padded_border_window(col, row, 15, 15, 16, params.bounds())
    } else {
        None
    };
    let taps = tables.0;
    let ctx = (shear, &projected, taps);
    if let Some((samples, stride, base)) = direct {
        #[cfg(target_arch = "x86_64")]
        if shear.beta == 0
            && shear.delta == 0
            && !skip_full_8tap
            && vertical_two_tap.is_none()
            && let Some(words) = T::u16_slice(samples)
            && let Some(wide) = backend.avx512_token()
        {
            let ft = (taps, tables.2.as_flattened());
            let rows = fixed::section(wide, &words[base..], stride, &projected, shear, round1, ft);
            let mut store = store;
            for (row, values) in rows.into_iter().enumerate() {
                store(row, i32x8::load_array(simd, values))?;
            }
            return Ok(());
        }
        splot_core::in_scope!(simd, {
            if shear.alpha == 0
                && shear.beta == 0
                && let Some(high) = two_tap_phase(projected.sx4)
            {
                for row in row_range {
                    let line = &samples[base + row * stride..];
                    let load = {
                        #[inline(always)]
                        |col| warp_source_lanes(simd, line, col)
                    };
                    intermediate[row] = two_tap_horizontal(load, TWO_TAP_FIRST, high).into();
                }
            } else if shear.alpha != 0 && shear.beta == 0 {
                let weights = column_weights(
                    simd,
                    splot_core::simd::lanes_from_fn(
                        #[inline(always)]
                        |col| warp_taps(simd, taps, projected.sx4 + shear.alpha * (col as i32 - 4)),
                    ),
                );
                for row in row_range {
                    let [lo, hi] = warp_span(simd, &samples[base + row * stride..], 0);
                    let sum = tap_sum(sliding_windows(lo, hi), &weights);
                    intermediate[row] = round_intermediate(sum).to_array();
                }
            } else {
                for row in row_range {
                    let sx = projected.sx4 + shear.beta * (row as i32 - 7);
                    let span = warp_span(simd, &samples[base + row * stride..], 0);
                    intermediate[row] = horizontal_row(simd, taps, span, sx, shear.alpha).into();
                }
            }
        });
    } else if let Ok(wref) = WarpRef::of(reference) {
        build_intermediate(
            simd,
            wref,
            params.bounds(),
            ctx,
            row_range,
            &mut intermediate,
        );
    }
    if let Some(high) = vertical_two_tap {
        return two_tap_output(simd, high, &intermediate, round1, store);
    }
    build_output(simd, ctx, &intermediate, round1, store)
}

const TWO_TAP_FIRST: usize = 3;

#[inline(always)]
fn two_tap_phase(phase: i32) -> Option<usize> {
    let rounded = phase + (1 << (WARPEDDIFF_PREC_BITS - 1));
    (rounded & ((WARPEDPIXEL_PREC_SHIFTS - 1) << WARPEDDIFF_PREC_BITS) == 0)
        .then_some((rounded >> WARPEDMODEL_PREC_BITS) as usize)
}

#[inline(always)]
fn two_tap_horizontal<S: Simd, V: SimdInt<S, Element = i16>>(
    load: impl Fn(usize) -> V,
    start: usize,
    high: usize,
) -> V {
    let (main, side) = (load(start + high), load(start + 1 - high));
    (main << (7 - INTER_ROUND0)) + ((side - main + (1 << (INTER_ROUND0 - 1))) >> INTER_ROUND0)
}

#[inline]
fn two_tap_output<S: Simd>(
    simd: S,
    high: usize,
    intermediate: &Intermediate,
    round1: u32,
    mut store: impl FnMut(usize, i32x8<S>) -> Result<()>,
) -> Result<()> {
    for row in 0..WARPED_BLOCK_SIZE {
        let top = i16x8::load_array_ref(simd, &intermediate[row + TWO_TAP_FIRST]);
        let bottom = i16x8::load_array_ref(simd, &intermediate[row + TWO_TAP_FIRST + 1]);
        let rounded = two_tap_vertical(top, bottom, high, round1);
        store(row, rounded.combine(rounded).widen().0)?;
    }
    Ok(())
}

#[inline(always)]
fn two_tap_vertical<S: Simd, V: SimdInt<S, Element = i16>>(
    top: V,
    bottom: V,
    high: usize,
    round1: u32,
) -> V {
    let (main, side) = if high == 0 {
        (top, bottom)
    } else {
        (bottom, top)
    };
    (main + ((side - main + (1 << (round1 - 1))) >> 7)) >> (round1 - 7)
}

fn interior_warp_source_origin<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    projected: &ProjectedCenter,
) -> Option<(usize, usize)> {
    let (first_col, last_col) = (
        projected.x4_int.checked_sub(7)?,
        projected.x4_int.checked_add(7)?,
    );
    let (first_row, last_row) = (
        projected.y4_int.checked_sub(7)?,
        projected.y4_int.checked_add(7)?,
    );
    let origin = (
        usize::try_from(first_col).ok()?,
        usize::try_from(first_row).ok()?,
    );
    (first_col >= params.first_x
        && last_col <= params.last_x
        && first_row >= params.first_y
        && last_row <= params.last_y
        && (last_col as usize) + 1 < reference.width()
        && (last_row as usize) < reference.readable_rows())
    .then_some(origin)
}

fn validate_params(params: &WarpPredictBlockParams) -> Result<()> {
    if params.subsampling_x > 1 || params.subsampling_y > 1 {
        return Err(param_err("WarpSubsamplingUnsupported"));
    }
    if [params.reference_scale_x, params.reference_scale_y]
        .iter()
        .any(|s| !(1..=MAX_REFERENCE_SCALE).contains(s))
    {
        return Err(ovf("block-warp reference scale"));
    }
    if params.first_x < 0
        || params.first_y < 0
        || params.first_x > params.last_x
        || params.first_y > params.last_y
    {
        return Err(bounds_err("WarpReferenceBoundsInvalid"));
    }
    Ok(())
}

fn checked_ext_warp_source(
    block: i32,
    unit: usize,
    subsampling: u32,
    context: &'static str,
) -> Result<i32> {
    let unit = i32::try_from(unit).map_err(|_| ovf(context))?;
    unit.checked_mul(4)
        .and_then(|v| v.checked_add(2))
        .and_then(|v| block.checked_add(v))
        .and_then(|v| v.checked_mul(1i32 << subsampling))
        .ok_or(ovf(context))
}

/// The § 7.13.3.21 shear of one warp model, shared by every plane predicted with it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WarpShear {
    alpha: i32,
    beta: i32,
    gamma: i32,
    delta: i32,
}

impl WarpShear {
    /// Returns `None` when setup-shear rejects `warp_params`, the § 7.13.3.15 `skipPred` fallback to the extended block warp.
    #[must_use]
    pub fn new(warp_params: [i32; 6]) -> Option<Self> {
        setup_shear(warp_params).ok()
    }
}

fn setup_shear(w: [i32; 6]) -> Result<WarpShear> {
    let reduce = |v: i64| {
        let c = v.clamp(
            i64::from(WARP_PARAM_CLIP_LOW),
            i64::from(WARP_PARAM_CLIP_HIGH),
        ) as i32;
        round2_signed_i32(c, WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS
    };
    let alpha0 = w[2]
        .checked_sub(1 << WARPEDMODEL_PREC_BITS)
        .ok_or(ovf("block-warp alpha setup"))?;
    let (div_shift, div_factor) = resolve_signed_divisor(w[2])?;
    let v_prod = warp_product(
        w[4],
        1 << WARPEDMODEL_PREC_BITS,
        div_factor,
        "block-warp gamma setup",
    )?;
    let w_prod = warp_product(w[3], w[4], div_factor, "block-warp delta setup")?;
    let delta_in = i64::from(w[5])
        .checked_sub(round2_signed(w_prod, div_shift))
        .and_then(|v| v.checked_sub(1 << WARPEDMODEL_PREC_BITS))
        .ok_or(ovf("block-warp delta setup"))?;
    let shear = WarpShear {
        alpha: reduce(i64::from(alpha0)),
        beta: reduce(i64::from(w[3])),
        gamma: reduce(round2_signed(v_prod, div_shift)),
        delta: reduce(delta_in),
    };
    if 4 * shear.alpha.abs() + 7 * shear.beta.abs() >= WARP_SHEAR_LIMIT
        || 4 * shear.gamma.abs() + 4 * shear.delta.abs() >= WARP_SHEAR_LIMIT
    {
        return Err(param_err("WarpInvalidShear"));
    }
    Ok(shear)
}

fn resolve_signed_divisor(d: i32) -> Result<(u32, i32)> {
    if d == 0 {
        return Err(ovf("block-warp divisor resolution"));
    }
    let (shift, factor) = resolve_divisor_32(d.unsigned_abs())?;
    Ok((
        u32::from(shift),
        if d < 0 {
            -i32::from(factor)
        } else {
            i32::from(factor)
        },
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProjectedCenter {
    x4_int: i32,
    y4_int: i32,
    sx4: i32,
    sy4: i32,
}

#[inline(always)]
fn project_section_center(params: &WarpPredictBlockParams) -> Result<ProjectedCenter> {
    let shift_src = |coord: i32, sub: u8, ctx| {
        coord
            .checked_add(4)
            .and_then(|v| v.checked_mul(1i32 << sub))
            .ok_or(ovf(ctx))
    };
    let src_x = shift_src(params.block_x, params.subsampling_x, "block-warp source x")?;
    let src_y = shift_src(params.block_y, params.subsampling_y, "block-warp source y")?;
    let (dst_x, dst_y) = project_pair(&params.warp_params, src_x, src_y, "block-warp projected")?;
    let (x4, y4) = (dst_x >> params.subsampling_x, dst_y >> params.subsampling_y);
    let to_i32 = |v: i64, ctx| i32::try_from(v).map_err(|_| ovf(ctx));
    Ok(ProjectedCenter {
        x4_int: to_i32(x4 >> WARPEDMODEL_PREC_BITS, "block-warp projected x")?,
        y4_int: to_i32(y4 >> WARPEDMODEL_PREC_BITS, "block-warp projected y")?,
        sx4: (x4 & 0xffff) as i32,
        sy4: (y4 & 0xffff) as i32,
    })
}

#[inline(always)]
fn clamped_columns<S: Simd>(
    simd: S,
    width: usize,
    first_col: i32,
    [first_x, last_x]: [i32; 2],
) -> (usize, u8x32<S>) {
    let view_last = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
    let (low, high) = (first_x.min(view_last), last_x.min(view_last));
    let start = first_col
        .clamp(low, high)
        .min(i32::try_from(width.saturating_sub(16)).unwrap_or(i32::MAX));
    let lanes = (i16x16::load_array(simd, core::array::from_fn(|l| l as i16))
        + first_col.saturating_sub(start).clamp(-16, 16) as i16)
        .clamp((low - start).max(0) as i16, (high - start).min(15) as i16);
    (
        start as usize,
        (lanes * 0x0202 + 0x0100).bitcast::<u8x32<S>>(),
    )
}

#[inline(always)]
fn clamped_span<S: Simd, T: ReconSample>(
    simd: S,
    source: &[T],
    (start, bytes): (usize, u8x32<S>),
) -> (i16x8<S>, i16x8<S>) {
    let [lo, hi] = if source.len() >= 16 {
        warp_span(simd, source, start)
    } else {
        let mut padded = [T::default(); 16];
        padded[..source.len()].copy_from_slice(source); // splot-copy-ok: zero-pad a plane row narrower than one warp span
        warp_span(simd, &padded, 0)
    };
    lo.combine(hi).swizzle_dyn(bytes).split()
}

#[inline(never)]
fn build_intermediate<S: Simd>(
    simd: S,
    reference: WarpRef<'_>,
    [first_x, first_y, last_x, last_y]: [i32; 4],
    (shear, projected, taps): (&WarpShear, &ProjectedCenter, &WarpedTaps),
    row_range: core::ops::Range<usize>,
    intermediate: &mut Intermediate,
) {
    splot_core::in_scope!(simd, {
        let first_col = projected.x4_int.saturating_sub(7);
        let columns = clamped_columns(simd, reference.width(), first_col, [first_x, last_x]);
        let mut spans = [[i16x8::splat(simd, 0); 2]; WARP_INTERMEDIATE_ROWS];
        macro_rules! fill_spans {
            ($r:expr) => {
                for idx in row_range.clone() {
                    let row = (projected.y4_int + idx as i32 - 7).clamp(first_y, last_y) as usize;
                    let (a, b) = clamped_span(simd, $r.row(row), columns);
                    spans[idx] = [a, b];
                }
            };
        }
        match reference {
            WarpRef::U8(r) => fill_spans!(r),
            WarpRef::U16(r) => fill_spans!(r),
        }
        for idx in row_range {
            let sx = projected.sx4 + shear.beta * (idx as i32 - 7);
            intermediate[idx] = horizontal_row(simd, taps, spans[idx], sx, shear.alpha).into();
        }
    });
}

#[inline(always)]
fn horizontal_row<S: Simd>(
    simd: S,
    taps: &WarpedTaps,
    [lo, hi]: [i16x8<S>; 2],
    sx: i32,
    alpha: i32,
) -> i16x8<S> {
    let sum = if alpha == 0 {
        tap_sum(sliding_windows(lo, hi), &uniform_weights(simd, taps, sx))
    } else {
        sheared_sum(simd, taps, [lo, hi], sx, alpha)
    };
    round_intermediate(sum)
}

#[inline(always)]
fn sheared_sum<S: Simd>(
    simd: S,
    taps: &WarpedTaps,
    [lo, hi]: [i16x8<S>; 2],
    sx: i32,
    alpha: i32,
) -> i32x8<S> {
    #[cfg(not(target_arch = "x86_64"))]
    {
        let windows = sliding_windows(lo, hi);
        let column = |col: usize| {
            let taps = warp_taps(simd, taps, sx + alpha * (col as i32 - 4)).widen();
            let window = windows[col].widen();
            window.0 * taps.0 + window.1 * taps.1
        };
        let pairwise = |a: i32x4<S>, b: i32x4<S>| a.unzip_low(b) + a.unzip_high(b);
        let quads: [i32x4<S>; 4] =
            core::array::from_fn(|pair| pairwise(column(2 * pair), column(2 * pair + 1)));
        pairwise(quads[0], quads[1]).combine(pairwise(quads[2], quads[3]))
    }
    #[cfg(target_arch = "x86_64")]
    {
        let taps = |col: usize| warp_taps(simd, taps, sx + alpha * (col as i32 - 4));
        let near = lo.combine(lo.slide::<4>(hi));
        let far = hi.combine(hi.slide::<4>(hi));
        let quad = |col, windows: i16x16<S>| {
            windows.pairwise_dot_product(taps(col).combine(taps(col + 4)))
        };
        column_dot_products(
            simd,
            [
                quad(0, near),
                quad(1, near.slide_within_blocks::<1>(far)),
                quad(2, near.slide_within_blocks::<2>(far)),
                quad(3, near.slide_within_blocks::<3>(far)),
            ],
        )
    }
}

#[inline(always)]
fn round_intermediate<S: Simd>(sum: i32x8<S>) -> i16x8<S> {
    let (low, high) = ((sum + (1i32 << (INTER_ROUND0 - 1))) >> INTER_ROUND0).split();
    #[cfg(target_arch = "x86_64")]
    return low.saturating_narrow(high);
    #[cfg(not(target_arch = "x86_64"))]
    low.narrow(high)
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn column_dot_products<S: Simd>(simd: S, quads: [i32x8<S>; WARPED_BLOCK_SIZE / 2]) -> i32x8<S> {
    let pairs = [
        hadd_blocks(simd, quads[0], quads[1]),
        hadd_blocks(simd, quads[2], quads[3]),
    ];
    hadd_blocks(simd, pairs[0], pairs[1])
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn hadd_blocks<S: Simd>(simd: S, a: i32x8<S>, b: i32x8<S>) -> i32x8<S> {
    if let Some(avx2) = simd.level().as_avx2() {
        return avx2_hadd_blocks(avx2, a.into(), b.into()).simd_into(simd);
    }
    let pairwise = |a: i32x4<S>, b: i32x4<S>| a.unzip_low(b) + a.unzip_high(b);
    let ((a0, a1), (b0, b1)) = (a.split(), b.split());
    pairwise(a0, b0).combine(pairwise(a1, b1))
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel! {
    #[inline(always)]
    fn avx2_hadd_blocks(
        _avx2: Avx2,
        a: core::arch::x86_64::__m256i,
        b: core::arch::x86_64::__m256i,
    ) -> core::arch::x86_64::__m256i {
        core::arch::x86_64::_mm256_hadd_epi32(a, b)
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn transpose_warp_taps<S: Simd>(
    rows: [i16x8<S>; WARPED_BLOCK_SIZE],
) -> [i16x8<S>; WARP_FILTER_TAPS] {
    let words =
        |a: i16x8<S>, b: i16x8<S>| a.bitcast::<i32x4<S>>().interleave(b.bitcast::<i32x4<S>>());
    let quads =
        |a: i32x4<S>, b: i32x4<S>| a.bitcast::<i64x2<S>>().interleave(b.bitcast::<i64x2<S>>());
    let o: [(i16x8<S>, i16x8<S>); 4] =
        core::array::from_fn(|k| rows[2 * k].interleave(rows[2 * k + 1]));
    let p = [
        words(o[0].0, o[1].0),
        words(o[0].1, o[1].1),
        words(o[2].0, o[3].0),
        words(o[2].1, o[3].1),
    ];
    let (q0, q1, q2, q3) = (
        quads(p[0].0, p[2].0),
        quads(p[0].1, p[2].1),
        quads(p[1].0, p[3].0),
        quads(p[1].1, p[3].1),
    );
    [q0.0, q0.1, q1.0, q1.1, q2.0, q2.1, q3.0, q3.1].map(Bytes::bitcast)
}

#[inline]
fn build_output<S: Simd>(
    simd: S,
    (shear, projected, taps): (&WarpShear, &ProjectedCenter, &WarpedTaps),
    intermediate: &Intermediate,
    round1: u32,
    mut store: impl FnMut(usize, i32x8<S>) -> Result<()>,
) -> Result<()> {
    #[cfg(target_arch = "aarch64")]
    if shear.gamma == 0
        && shear.delta != 0
        && let Some(neon) = simd.level().as_neon()
    {
        for row in 0..WARPED_BLOCK_SIZE {
            let row_taps = &taps[filter_index(projected.sy4 + shear.delta * (row as i32 - 4))];
            let sum = i32x8::load_array(
                simd,
                neon_warp::uniform_rows(neon, intermediate, row, row_taps),
            );
            store(row, (sum + (1i32 << (round1 - 1))) >> round1)?;
        }
        return Ok(());
    }
    let weights = |offset| {
        splot_core::in_scope!(simd, {
            if shear.gamma == 0 {
                uniform_weights(simd, taps, projected.sy4 + offset)
            } else {
                column_weights(
                    simd,
                    core::array::from_fn(|col| {
                        warp_taps(
                            simd,
                            taps,
                            projected.sy4 + shear.gamma * (col as i32 - 4) + offset,
                        )
                    }),
                )
            }
        })
    };
    let invariant = (shear.delta == 0).then(|| weights(0));
    for row in 0..WARPED_BLOCK_SIZE {
        let sum = match &invariant {
            Some(fixed) => rows_sum(simd, intermediate, row, fixed),
            None => rows_sum(
                simd,
                intermediate,
                row,
                &weights(shear.delta * (row as i32 - 4)),
            ),
        };
        store(row, (sum + (1i32 << (round1 - 1))) >> round1)?;
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
type TapWeights<S> = [i16x16<S>; WARP_FILTER_TAPS / 2];
#[cfg(not(target_arch = "x86_64"))]
type TapWeights<S> = [i16x8<S>; WARP_FILTER_TAPS];

#[inline(always)]
fn column_weights<S: Simd>(simd: S, columns: [i16x8<S>; WARPED_BLOCK_SIZE]) -> TapWeights<S> {
    #[cfg(target_arch = "x86_64")]
    return paired_column_taps(simd, columns);
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = simd;
        transpose_warp_taps(columns)
    }
}

#[inline(always)]
fn uniform_weights<S: Simd>(simd: S, warped_taps: &WarpedTaps, phase: i32) -> TapWeights<S> {
    #[cfg(target_arch = "x86_64")]
    return tap_pairs(simd, warp_taps(simd, warped_taps, phase));
    #[cfg(not(target_arch = "x86_64"))]
    warped_taps[filter_index(phase)].map(|tap| i16x8::splat(simd, tap))
}

#[inline(always)]
fn tap_sum<S: Simd>(rows: [i16x8<S>; WARP_FILTER_TAPS], weights: &TapWeights<S>) -> i32x8<S> {
    #[cfg(target_arch = "x86_64")]
    return paired_sum(rows, weights);
    #[cfg(not(target_arch = "x86_64"))]
    {
        let product = |row: i16x8<S>, weight: i16x8<S>| {
            let ((row_low, row_high), (weight_low, weight_high)) = (row.widen(), weight.widen());
            (row_low * weight_low, row_high * weight_high)
        };
        let (mut low, mut high) = product(rows[0], weights[0]);
        for (row, &weight) in rows.iter().zip(weights).skip(1) {
            let (l, h) = product(*row, weight);
            low += l;
            high += h;
        }
        low.combine(high)
    }
}

#[cfg(target_arch = "aarch64")]
mod neon_warp {
    use super::Intermediate;
    use core::arch::aarch64::*;

    use fearless_simd::{Neon, SimdBase, SimdCombine, SimdFrom, i16x8, i32x4};

    #[inline]
    #[target_feature(enable = "neon")]
    fn to_i32x8(t: Neon, low: int32x4_t, high: int32x4_t) -> [i32; 8] {
        i32x4::<Neon>::simd_from(t, low)
            .combine(i32x4::<Neon>::simd_from(t, high))
            .to_array()
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn uniform_dot(t: Neon, rows: [int16x8_t; 8], taps: &[i16; 8]) -> [i32; 8] {
        let taps: int16x8_t = i16x8::load_array_ref(t, taps).into();
        let (mut low, mut high) = (
            vmull_laneq_s16::<0>(vget_low_s16(rows[0]), taps),
            vmull_high_laneq_s16::<0>(rows[0], taps),
        );
        macro_rules! acc { ($($k:literal),+) => { $(
            low = vmlal_laneq_s16::<$k>(low, vget_low_s16(rows[$k]), taps);
            high = vmlal_high_laneq_s16::<$k>(high, rows[$k], taps);
        )+ }; }
        acc!(1, 2, 3, 4, 5, 6, 7);
        to_i32x8(t, low, high)
    }

    fearless_simd::kernel! {
        #[inline(always)]
        pub(super) fn uniform_rows(t: Neon, intermediate: &Intermediate, row: usize, taps: &[i16; 8]) -> [i32; 8] {
            uniform_dot(t, core::array::from_fn(|tap| intermediate.get(row + tap).map_or(vdupq_n_s16(0), |l| i16x8::load_array_ref(t, l).into())), taps)
        }
    }
}

#[inline(always)]
fn rows_sum<S: Simd>(
    simd: S,
    intermediate: &Intermediate,
    row: usize,
    weights: &TapWeights<S>,
) -> i32x8<S> {
    #[cfg(target_arch = "x86_64")]
    {
        let pair = {
            #[inline(always)]
            |pair: usize| {
                let rows = intermediate[row + 2 * pair..]
                    .as_flattened()
                    .first_chunk::<16>();
                match rows {
                    Some(rows) => i16x16::load_array_ref(simd, rows),
                    None => i16x16::splat(simd, 0),
                }
                .split()
            }
        };
        let [(r0, r1), (r2, r3), (r4, r5), (r6, r7)] = [pair(0), pair(1), pair(2), pair(3)];
        tap_sum([r0, r1, r2, r3, r4, r5, r6, r7], weights)
    }
    #[cfg(not(target_arch = "x86_64"))]
    tap_sum(
        core::array::from_fn(|tap| {
            intermediate
                .get(row + tap)
                .map_or(i16x8::splat(simd, 0), |lanes| {
                    i16x8::load_array_ref(simd, lanes)
                })
        }),
        weights,
    )
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn paired_sum<S: Simd>(
    rows: [i16x8<S>; WARP_FILTER_TAPS],
    weights: &[i16x16<S>; WARP_FILTER_TAPS / 2],
) -> i32x8<S> {
    let product = |pair: usize| {
        interleave_columns(rows[2 * pair], rows[2 * pair + 1]).pairwise_dot_product(weights[pair])
    };
    product(0) + product(1) + (product(2) + product(3))
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn interleave_columns<S: Simd>(a: i16x8<S>, b: i16x8<S>) -> i16x16<S> {
    let (low, high) = a.interleave(b);
    low.combine(high)
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn tap_pairs<S: Simd>(simd: S, taps: i16x8<S>) -> [i16x16<S>; WARP_FILTER_TAPS / 2] {
    let pairs = taps.bitcast::<i32x4<S>>().to_array();
    pairs.map(|pair| i32x8::splat(simd, pair).bitcast())
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn paired_column_taps<S: Simd>(
    simd: S,
    columns: [i16x8<S>; WARPED_BLOCK_SIZE],
) -> [i16x16<S>; WARP_FILTER_TAPS / 2] {
    if let Some(avx2) = simd.level().as_avx2() {
        let pairs = avx2_paired_column_taps(
            avx2,
            [
                columns[0].into(),
                columns[1].into(),
                columns[2].into(),
                columns[3].into(),
                columns[4].into(),
                columns[5].into(),
                columns[6].into(),
                columns[7].into(),
            ],
        );
        return [
            pairs[0].simd_into(simd),
            pairs[1].simd_into(simd),
            pairs[2].simd_into(simd),
            pairs[3].simd_into(simd),
        ];
    }
    let half = |first: usize| {
        let words = |col: usize| columns[first + col].bitcast::<i32x4<S>>();
        let pairs = |a: i32x4<S>, b: i32x4<S>| {
            let (low, high) = a.bitcast::<i64x2<S>>().interleave(b.bitcast::<i64x2<S>>());
            [low.bitcast::<i32x4<S>>(), high.bitcast::<i32x4<S>>()]
        };
        let (zero, one) = words(0).interleave(words(1));
        let (two, three) = words(2).interleave(words(3));
        let [p0, p1] = pairs(zero, two);
        let [p2, p3] = pairs(one, three);
        [p0, p1, p2, p3]
    };
    let (low, high) = (half(0), half(WARPED_BLOCK_SIZE / 2));
    core::array::from_fn(|pair| low[pair].combine(high[pair]).bitcast())
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel! {
    #[inline(always)]
    fn avx2_paired_column_taps(
        _avx2: Avx2,
        columns: [core::arch::x86_64::__m128i; WARPED_BLOCK_SIZE],
    ) -> [core::arch::x86_64::__m256i; WARP_FILTER_TAPS / 2] {
        use core::arch::x86_64::{
            __m256i, _mm256_inserti128_si256, _mm256_unpackhi_epi32, _mm256_unpackhi_epi64,
            _mm256_unpacklo_epi32, _mm256_unpacklo_epi64, _mm256_zextsi128_si256,
        };
        let half = |col: usize| -> __m256i {
            _mm256_inserti128_si256::<1>(_mm256_zextsi128_si256(columns[col]), columns[col + 4])
        };
        let (near, far) = ((half(0), half(1)), (half(2), half(3)));
        let low = (_mm256_unpacklo_epi32(near.0, near.1), _mm256_unpacklo_epi32(far.0, far.1));
        let high = (_mm256_unpackhi_epi32(near.0, near.1), _mm256_unpackhi_epi32(far.0, far.1));
        [
            _mm256_unpacklo_epi64(low.0, low.1),
            _mm256_unpackhi_epi64(low.0, low.1),
            _mm256_unpacklo_epi64(high.0, high.1),
            _mm256_unpackhi_epi64(high.0, high.1),
        ]
    }
}

#[inline(always)]
fn warp_source_lanes<S: Simd, T: ReconSample>(simd: S, source: &[T], start: usize) -> i16x8<S> {
    let Some(source) = source.get(start..start.wrapping_add(8)) else {
        return i16x8::splat(simd, 0);
    };
    if let Some(lanes) = T::u16_slice(source).and_then(<[u16]>::first_chunk::<8>) {
        return u16x8::load_array_ref(simd, lanes).bitcast();
    }
    if let Some(lanes) = T::u8_slice(source).and_then(<[u8]>::first_chunk::<8>) {
        let bytes = u64x2::splat(simd, u64::from_le_bytes(*lanes)).bitcast::<u8x16<S>>();
        return bytes.widen().0.bitcast();
    }
    i16x8::splat(simd, 0)
}

#[inline(always)]
fn warp_span<S: Simd, T: ReconSample>(simd: S, source: &[T], first_col: usize) -> [i16x8<S>; 2] {
    let zero = i16x8::splat(simd, 0);
    let Some(source) = source.get(first_col..first_col.wrapping_add(16)) else {
        return [zero; 2];
    };
    if let Some(span) = T::u16_slice(source).and_then(<[u16]>::first_chunk::<16>) {
        let (lo, hi) = u16x16::load_array_ref(simd, span).split();
        return [lo.bitcast(), hi.bitcast()];
    }
    if let Some(span) = T::u8_slice(source).and_then(<[u8]>::first_chunk::<16>) {
        let (lo, hi) = u8x16::load_array_ref(simd, span).widen();
        return [lo.bitcast(), hi.bitcast()];
    }
    [zero; 2]
}

#[inline(always)]
fn sliding_windows<S: Simd>(lo: i16x8<S>, hi: i16x8<S>) -> [i16x8<S>; 8] {
    [
        lo,
        lo.slide::<1>(hi),
        lo.slide::<2>(hi),
        lo.slide::<3>(hi),
        lo.slide::<4>(hi),
        lo.slide::<5>(hi),
        lo.slide::<6>(hi),
        lo.slide::<7>(hi),
    ]
}

#[cfg(test)]
fn warped_filter_row(phase: i32) -> &'static [i8; WARP_FILTER_TAPS] {
    let offset =
        ((phase + (1 << (WARPEDDIFF_PREC_BITS - 1))) >> WARPEDDIFF_PREC_BITS) + WARP_FILTER_CENTER;
    debug_assert!((0..WARPED_FILTERS.len() as i32).contains(&offset));
    &WARPED_FILTERS[offset as usize]
}

type WarpedTaps = [[i16; WARP_FILTER_TAPS]; 512];

static WARPED_TAPS: LazyLock<Box<WarpedTaps>> = LazyLock::new(|| {
    let mut taps = Box::new([[0i16; WARP_FILTER_TAPS]; 512]);
    for (dst, src) in taps.iter_mut().zip(&WARPED_FILTERS) {
        *dst = src.map(i16::from);
    }
    taps
});

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
type WarpTables<'a> = (&'a WarpedTaps, &'a [[u8; 8]; 512], &'a [[u8; 8]; 512]);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
type WarpTables<'a> = (&'a WarpedTaps,);

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn warp_tables() -> WarpTables<'static> {
    (&WARPED_TAPS, &eight_bit::EVEN_ODD, &eight_bit::NATURAL)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn warp_tables() -> WarpTables<'static> {
    (&WARPED_TAPS,)
}

#[inline(always)]
fn warp_taps<S: Simd>(simd: S, warped_taps: &WarpedTaps, phase: i32) -> i16x8<S> {
    i16x8::load_array_ref(simd, &warped_taps[filter_index(phase)])
}

#[inline(always)]
fn filter_index(phase: i32) -> usize {
    const BIAS: i32 =
        (1 << (WARPEDDIFF_PREC_BITS - 1)) + (WARP_FILTER_CENTER << WARPEDDIFF_PREC_BITS);
    debug_assert!(
        (0..WARPED_FILTERS.len() as i32).contains(&((phase + BIAS) >> WARPEDDIFF_PREC_BITS))
    );
    ((phase + BIAS) as u32 >> WARPEDDIFF_PREC_BITS) as usize & 511
}

fn project_pair(w: &[i32; 6], sx: i32, sy: i32, context: &'static str) -> Result<(i64, i64)> {
    let proj = |cx: i32, cy: i32, t: i32| {
        (i64::from(cx) * i64::from(sx) + i64::from(t))
            .checked_add(i64::from(cy) * i64::from(sy))
            .ok_or(ovf(context))
    };
    Ok((proj(w[2], w[3], w[0])?, proj(w[4], w[5], w[1])?))
}

fn warp_product(left: i32, middle: i32, right: i32, context: &'static str) -> Result<i64> {
    (i64::from(left) * i64::from(middle))
        .checked_mul(i64::from(right))
        .ok_or(ovf(context))
}

#[cfg(test)]
#[path = "../tests/support/warp_oracle.rs"]
mod oracle;

#[cfg(test)]
#[path = "warp_prediction_tests.rs"]
mod tests;
