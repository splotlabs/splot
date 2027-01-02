// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4.1 kernel-by-kernel 2D matrix transform.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdInt, i16x8, i16x16, i32x4, i32x8, u8x16, u16x8, u16x16,
    u32x8, u64x2,
};
use splot_core::simd::SimdBackend;
use splot_tables::tables::transform_1d::{DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16, DCT_KERNEL32};

use crate::dequant_process::{dequant_coefficient, dequant_lanes};
use crate::inverse_transform::{InverseTransform1dType, Kernel1d, select_kernel};
use crate::inverse_transform_2d::InverseTransform2dDim;
use crate::secondary_transform::{
    SecondaryInverseTransform, SecondaryOutput, SecondaryQuant,
    secondary_inverse_transform_quant_with,
};
use crate::{BitDepth, ReconSample};

#[cfg(target_arch = "x86_64")]
macro_rules! dispatch_col_pass {
    ($pass:expr, $call:ident) => {
        match $pass {
            Pass::Identity4 => $call!(4, 2, IDENTITY, &DCT4, 128),
            Pass::Identity8 => $call!(8, 4, IDENTITY, &DCT8, 181),
            Pass::Identity16 => $call!(16, 8, IDENTITY, &DCT16, 256),
            Pass::Identity32 => $call!(32, 16, IDENTITY, &DCT32, 362),
            Pass::Dct4 => $call!(4, 2, SPLIT, &DCT4, 0),
            Pass::Adst4 => $call!(4, 2, DENSE, &ADST4, 0),
            Pass::Fdst4 => $call!(4, 2, DENSE, &FDST4, 0),
            Pass::Dct8 => $call!(8, 4, SPLIT, &DCT8, 0),
            Pass::Adst8 => $call!(8, 4, DENSE, &ADST8, 0),
            Pass::Fdst8 => $call!(8, 4, DENSE, &FDST8, 0),
            Pass::Ddtx8 => $call!(8, 4, DENSE, &DDTX8, 0),
            Pass::Fddt8 => $call!(8, 4, DENSE, &FDDT8, 0),
            Pass::Dct16 => $call!(16, 8, SPLIT, &DCT16, 0),
            Pass::Adst16 => $call!(16, 8, DENSE, &ADST16, 0),
            Pass::Fdst16 => $call!(16, 8, DENSE, &FDST16, 0),
            Pass::Ddtx16 => $call!(16, 8, DENSE, &DDTX16, 0),
            Pass::Fddt16 => $call!(16, 8, DENSE, &FDDT16, 0),
            Pass::Dct32 => $call!(32, 16, SPLIT, &DCT32, 0),
        }
    };
}

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(target_arch = "x86_64")]
mod tables;

#[derive(Clone, Copy)]
pub(crate) struct Transform8 {
    pub bit_depth: crate::BitDepth,
    pub row: InverseTransform2dDim,
    pub col: InverseTransform2dDim,
    /// Adjusted width and height.
    pub w: usize,
    pub h: usize,
    /// Whether the row inputs take the `Round2(x * 2896, 12)` rescale.
    pub rescale: bool,
    pub row_shift: u8,
    pub col_shift: u8,
    /// The flat dequantization of a quantized input, or `None` for an already dequantized whole-row prefix.
    pub dequant: Option<FlatDequant>,
}

/// The § 7.14.4 `useQm == 0` dequantization of a transform block with a power-of-two `dq_denom`, applied as the row pass loads its input; its clamp `±2^(BitDepth + 7)` is the row input clamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlatDequant {
    dc: u32,
    ac: u32,
    denom_shift: u32,
}

impl FlatDequant {
    #[cfg(target_arch = "x86_64")]
    fn inputs_fit(largest: u32, scale: Option<&Self>) -> bool {
        let level = match scale {
            Some(dq) => {
                (u64::from(largest) * u64::from(dq.dc.max(dq.ac)) + 4) >> (3 + dq.denom_shift)
            }
            None => u64::from(largest),
        };
        i16::try_from(level).is_ok()
    }

    /// The flat dequantization by the `dc_quant` and `ac_quant` quantizers and `dq_denom`, or `None` when `dq_denom` is not a power of two.
    #[must_use]
    pub const fn new(dc_quant: u32, ac_quant: u32, dq_denom: u32) -> Option<Self> {
        if !dq_denom.is_power_of_two() {
            return None;
        }
        Some(Self {
            dc: dc_quant,
            ac: ac_quant,
            denom_shift: dq_denom.trailing_zeros(),
        })
    }
}

#[derive(Clone, Copy)]
struct Load {
    rescale: bool,
    dequant: Option<FlatDequant>,
}

impl Load {
    #[inline]
    fn coeffs<S: Simd>(
        self,
        simd: S,
        row: &[i32],
        (start, bound): (usize, i32),
        dc: bool,
    ) -> i32x8<S> {
        splot_core::in_scope!(simd, {
            let v = if let Some(chunk) = row.get(start..start + 8) {
                i32x8::from_slice(simd, chunk)
            } else {
                let tail = row.get(start..).unwrap_or_default();
                if tail.is_empty() {
                    return i32x8::splat(simd, 0);
                }
                let padded: [i32; 8] = core::array::from_fn(|i| tail.get(i).copied().unwrap_or(0));
                i32x8::from_slice(simd, &padded)
            };
            self.dequantize(simd, v, dc, bound)
        })
    }

    #[inline]
    fn dequantize<S: Simd>(self, simd: S, v: i32x8<S>, dc: bool, bound: i32) -> i32x8<S> {
        let Some(dq) = self.dequant else {
            return v;
        };
        let q2 = if dc {
            let ac = dq.ac;
            u32x8::load_array(simd, [dq.dc, ac, ac, ac, ac, ac, ac, ac])
        } else {
            u32x8::splat(simd, dq.ac)
        };
        dequant_lanes(simd, v, q2, dq.denom_shift, bound)
    }
}

#[inline]
fn input_row(input: &[i32], row: usize, w: usize) -> &[i32] {
    let row = input.get(row * w..).unwrap_or_default();
    &row[..row.len().min(w)]
}

/// Working memory of `InverseTransformAdd`: the row-pass outputs of a block and its tile.
pub type InverseTransformAddScratch = [[i32; 32 * 32]; 2];

#[inline]
fn put<S: Simd>(out: &mut [i32], index: usize, v: i32x8<S>) {
    if let Some(out) = out.as_chunks_mut::<8>().0.get_mut(index) {
        v.store_slice(out);
    }
}

#[inline]
fn put_tile<S: Simd>(simd: S, tile: &mut [i32], index: usize, v: i32x8<S>) {
    if let Some(out) = tile.as_chunks_mut::<4>().0.get_mut(index) {
        let (lo, hi) = simd.split_i32x8(v);
        let v: i16x8<S> = simd.saturating_narrow_i32x4(lo, hi);
        v.bitcast::<i32x4<S>>().store_slice(out);
    }
}

#[inline(always)]
fn tile_group<S: Simd>(simd: S, words: &[i32; 4]) -> i16x8<S> {
    i32x4::from_slice(simd, words).bitcast()
}

#[inline]
fn put_out<S: Simd>(
    simd: S,
    out: &mut [i32],
    index: usize,
    v: i32x8<S>,
    bound: i32,
    residual: bool,
) {
    if residual {
        let v = v
            .max(i32x8::splat(simd, -bound))
            .min(i32x8::splat(simd, bound - 1));
        put(out, index, v);
    } else {
        put_tile(simd, out, index, v);
    }
}

#[inline(always)]
fn add_u8_pair<S: Simd>(simd: S, rows: &mut [u8], stride: usize, res: i16x8<S>) -> Option<()> {
    let (a, b) = rows.split_at_mut_checked(stride)?;
    let (a, b) = (a.first_chunk_mut::<4>()?, b.first_chunk_mut::<4>()?);
    let pred = u64::from(u32::from_le_bytes(*a)) | u64::from(u32::from_le_bytes(*b)) << 32;
    let s = add_u8x8(simd, pred, res);
    (*a, *b) = ((s as u32).to_le_bytes(), ((s >> 32) as u32).to_le_bytes());
    Some(())
}

#[inline(always)]
fn add_u16_pair<S: Simd>(
    simd: S,
    rows: &mut [u16],
    stride: usize,
    res: i16x8<S>,
    max: i16,
) -> Option<()> {
    let (a, b) = rows.split_at_mut_checked(stride)?;
    let (a, b) = (a.first_chunk_mut::<4>()?, b.first_chunk_mut::<4>()?);
    let s = add_u16x8(
        simd,
        [a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]],
        res,
        max,
    );
    (*a, *b) = ([s[0], s[1], s[2], s[3]], [s[4], s[5], s[6], s[7]]);
    Some(())
}

#[cfg(target_arch = "aarch64")]
fn add_tile_scaled<S: Simd, T: ReconSample>(
    simd: S,
    tile: &[i32],
    (aw, sx, sy): (usize, usize, usize),
    dst: &mut [T],
    stride: usize,
    max: i16,
) {
    splot_core::in_scope!(simd, {
        macro_rules! run_rows {
            ($slice:expr, |$rows:ident, $res:ident| $add4:expr, |$out:ident, $v:ident| $add8:expr) => {{
                if aw == 4 {
                    for (w2, $rows) in tile
                        .chunks_exact(2)
                        .zip($slice.chunks_mut(2 * stride.max(2)))
                    {
                        let $res = tile_group(simd, &[w2[0], w2[1], w2[0], w2[1]]);
                        if $add4.is_none() {
                            return;
                        }
                    }
                    return;
                }
                for (r, words) in tile.chunks_exact(aw / 2).enumerate() {
                    for dy in 0..sy {
                        let Some(row) = $slice.get_mut((r * sy + dy) * stride..) else {
                            continue;
                        };
                        for (g, chunk) in words
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .zip(row.chunks_exact_mut(8 * sx))
                        {
                            let v = tile_group(simd, g);
                            let p = if sx == 2 {
                                [simd.zip_low_i16x8(v, v), simd.zip_high_i16x8(v, v)]
                            } else {
                                [v, v]
                            };
                            for ($v, slot) in p[..sx].iter().copied().zip(chunk.chunks_exact_mut(8))
                            {
                                if let Some($out) = slot.first_chunk_mut::<8>() {
                                    $add8;
                                }
                            }
                        }
                    }
                }
            }};
        }
        if let Some(dst) = T::u16_slice_mut(&mut *dst) {
            run_rows!(
                dst,
                |r, res| add_u16_pair(simd, r, stride, res, max),
                |out, v| *out = add_u16x8(simd, *out, v, max)
            );
        } else if let Some(dst) = T::u8_slice_mut(dst) {
            run_rows!(dst, |r, res| add_u8_pair(simd, r, stride, res), |out, v| {
                *out = add_u8x8(simd, u64::from_le_bytes(*out), v).to_le_bytes();
            });
        }
    });
}

fn add_tile_u8<S: Simd>(simd: S, tile: &[i32], w: usize, dst: &mut [u8], stride: usize) {
    splot_core::in_scope!(simd, {
        let groups = tile.as_chunks::<4>().0;
        if w == 4 {
            for (res, rows) in groups.iter().zip(dst.chunks_mut(2 * stride.max(2))) {
                if add_u8_pair(simd, rows, stride, tile_group(simd, res)).is_none() {
                    return;
                }
            }
            return;
        }
        for (res, row) in groups
            .chunks_exact(w / 8)
            .zip(dst.chunks_mut(stride.max(1)))
        {
            for (res, out) in res.iter().zip(row.as_chunks_mut::<8>().0) {
                *out =
                    add_u8x8(simd, u64::from_le_bytes(*out), tile_group(simd, res)).to_le_bytes();
            }
        }
    });
}

fn add_tile_u16<S: Simd>(
    simd: S,
    tile: &[i32],
    w: usize,
    (dst, stride): (&mut [u16], usize),
    max: i16,
) {
    splot_core::in_scope!(simd, {
        let groups = tile.as_chunks::<4>().0;
        if w == 4 {
            for (res, rows) in groups.iter().zip(dst.chunks_mut(2 * stride.max(2))) {
                if add_u16_pair(simd, rows, stride, tile_group(simd, res), max).is_none() {
                    return;
                }
            }
            return;
        }
        if w == 8 {
            for (res, row) in groups.iter().zip(dst.chunks_mut(stride.max(1))) {
                if let Some(out) = row.first_chunk_mut::<8>() {
                    *out = add_u16x8(simd, *out, tile_group(simd, res), max);
                }
            }
            return;
        }
        let rows = tile.chunks_exact(w / 2).zip(dst.chunks_mut(stride.max(1)));
        for (res, row) in rows {
            let res = res.as_chunks::<8>().0;
            for (res, out) in res.iter().zip(row.as_chunks_mut::<16>().0) {
                let res: i16x16<S> = i32x8::from_slice(simd, res).bitcast();
                let pred = u16x16::load_array(simd, *out).bitcast::<i16x16<S>>();
                let sum = simd
                    .saturating_add_i16x16(pred, res)
                    .max(i16x16::splat(simd, 0))
                    .min(i16x16::splat(simd, max));
                *out = sum.bitcast::<u16x16<S>>().into();
            }
        }
    });
}

#[inline(always)]
fn add_u16x8<S: Simd>(simd: S, pred: [u16; 8], res: i16x8<S>, max: i16) -> [u16; 8] {
    let pred = u16x8::load_array(simd, pred).bitcast::<i16x8<S>>();
    let sum = simd
        .saturating_add_i16x8(pred, res)
        .max(i16x8::splat(simd, 0))
        .min(i16x8::splat(simd, max));
    sum.bitcast::<u16x8<S>>().into()
}

#[inline(always)]
fn add_u8x8<S: Simd>(simd: S, pred: u64, res: i16x8<S>) -> u64 {
    let pred: u8x16<S> = u64x2::load_array(simd, [pred, 0]).bitcast();
    let (pred, _) = simd.widen_u8x16(pred);
    let sum = simd
        .saturating_add_i16x8(pred.bitcast::<i16x8<S>>(), res)
        .max(i16x8::splat(simd, 0));
    let packed = simd.saturating_narrow_u16x8(sum.bitcast::<u16x8<S>>(), u16x8::splat(simd, 0));
    packed.bitcast::<u64x2<S>>().as_array()[0]
}

/// One transform shape and type that has the fused form of the § 7.15.4 process: the § 7.15.4.1 transform added in place as the § 7.14.3 `Clip1(prediction + Residual)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InverseTransformAdd {
    row: InverseTransform2dDim,
    col: InverseTransform2dDim,
    w_log2: u8,
    h_log2: u8,
    width: u8,
    height: u8,
    max_coeffs: u16,
    row_shift: u8,
    col_shift: u8,
    rescale: bool,
    flat: bool,
    #[cfg(target_arch = "x86_64")]
    passes: (avx2::Pass, avx2::Pass),
    #[cfg(target_arch = "aarch64")]
    passes: (neon::Pass, neon::Pass),
}

const FUSED_SIDES: usize = if cfg!(target_arch = "aarch64") { 5 } else { 4 };

static FUSED: [[[[Option<InverseTransformAdd>; 2]; 16]; FUSED_SIDES]; FUSED_SIDES] = {
    let (mut out, mut i) = ([[[[None; 2]; 16]; FUSED_SIDES]; FUSED_SIDES], 0);
    while i < FUSED_SIDES * FUSED_SIDES * 16 * 2 {
        let (w, h, tx, ddt) = (
            i / (FUSED_SIDES * 32),
            i / 32 % FUSED_SIDES,
            i / 2 % 16,
            i % 2 == 1,
        );
        out[w][h][tx][ddt as usize] =
            InverseTransformAdd::resolve(tx, w as u32 + 2, h as u32 + 2, ddt);
        i += 1;
    }
    out
};

impl InverseTransformAdd {
    /// The fused form of `PlaneTxType` `plane_tx_type` on the original `log2_width x log2_height` transform with the `use_ddt` substitution, as `InverseTransform2dOuter::resolve` derives its transform, or `None` for an invalid shape or type.
    #[inline]
    #[must_use]
    pub fn new(
        plane_tx_type: usize,
        log2_width: u32,
        log2_height: u32,
        use_ddt: bool,
    ) -> Option<&'static Self> {
        FUSED
            .get(log2_width.wrapping_sub(2) as usize)?
            .get(log2_height.wrapping_sub(2) as usize)?
            .get(plane_tx_type)?
            .get(usize::from(use_ddt))?
            .as_ref()
    }

    const fn resolve(
        plane_tx_type: usize,
        log2_width: u32,
        log2_height: u32,
        use_ddt: bool,
    ) -> Option<Self> {
        let Ok(outer) = crate::InverseTransform2dOuter::resolve(
            plane_tx_type,
            log2_width,
            log2_height,
            use_ddt,
            false,
            crate::BitDepth::Eight,
            None,
        ) else {
            return None;
        };
        Self::of(
            outer.row_type,
            outer.col_type,
            (log2_width, log2_height),
            (outer.row_shift, outer.col_shift),
            log2_width.abs_diff(log2_height) % 2 == 1,
        )
    }

    #[inline]
    pub(crate) const fn of(
        row: InverseTransform2dDim,
        col: InverseTransform2dDim,
        (w_log2, h_log2): (u32, u32),
        (row_shift, col_shift): (u8, u8),
        rescale: bool,
    ) -> Option<Self> {
        let shifts_valid = row_shift >= 1 && row_shift <= 20 && col_shift >= 1 && col_shift <= 20;
        let max_log2 = if cfg!(target_arch = "aarch64") { 6 } else { 5 };
        if w_log2 < 2 || w_log2 > max_log2 || h_log2 < 2 || h_log2 > max_log2 || !shifts_valid {
            return None;
        }
        let (width, height) = (1 << w_log2, 1 << h_log2);
        Some(Self {
            row,
            col,
            w_log2: w_log2 as u8,
            h_log2: h_log2 as u8,
            width,
            height,
            max_coeffs: (Self::adj_side(width) * Self::adj_side(height)) as u16,
            row_shift,
            col_shift,
            rescale,
            flat: matches!(
                (row, col),
                (
                    InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
                    InverseTransform2dDim::Kernel(InverseTransform1dType::Dct)
                )
            ),
            #[cfg(target_arch = "x86_64")]
            passes: (avx2::Pass::of(row, w_log2), avx2::Pass::of(col, h_log2)),
            #[cfg(target_arch = "aarch64")]
            passes: (
                neon::Pass::of(row, 1 << if w_log2 < 5 { w_log2 } else { 5 }),
                neon::Pass::of(col, 1 << if h_log2 < 5 { h_log2 } else { 5 }),
            ),
        })
    }

    const fn w(self) -> usize {
        self.width as usize
    }

    const fn h(self) -> usize {
        self.height as usize
    }

    const fn adj_side(side: u8) -> usize {
        if cfg!(target_arch = "aarch64") && side > 32 {
            32
        } else {
            side as usize
        }
    }

    pub(crate) const fn adj_w(self) -> usize {
        Self::adj_side(self.width)
    }

    pub(crate) const fn adj_h(self) -> usize {
        Self::adj_side(self.height)
    }

    #[cfg(target_arch = "x86_64")]
    fn whole_rows(&self, len: usize) -> bool {
        len & (self.w() - 1) == 0
    }

    /// Adds the transform of `coeffs` at `bit_depth` to the block at the start of `dst`, whose rows are `stride` apart, using `backend`.
    #[expect(clippy::inline_always, reason = "measured: once per transform block")]
    #[inline(always)]
    pub fn add_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        coeffs: &[i32],
        (dequant, bit_depth): (Option<FlatDequant>, BitDepth),
        dst: &mut [T],
        stride: usize,
        scratch: &mut InverseTransformAddScratch,
    ) -> bool {
        if !T::supports_bit_depth(bit_depth)
            || coeffs.len() > usize::from(self.max_coeffs)
            || !self.fits(dst.len(), stride)
        {
            return false;
        }
        if coeffs.is_empty() {
            return true;
        }
        let w = self.w();
        #[cfg(target_arch = "x86_64")]
        if self.whole_rows(coeffs.len()) {
            let v4 = backend.avx512_v4().filter(|_| w >= 16);
            if let Some(words) = T::u16_slice_mut(&mut *dst) {
                if let Some(token) = v4
                    && crate::avx512_v4::itx_words(
                        token,
                        self,
                        dequant,
                        coeffs,
                        false,
                        (words, stride, bit_depth),
                        &mut scratch[0],
                    )
                {
                    return true;
                }
                if let Some(token) = backend.avx2_token()
                    && avx2::transform_words(
                        token,
                        self,
                        dequant,
                        coeffs,
                        false,
                        (words, stride, bit_depth),
                        &mut scratch[0],
                    )
                {
                    return true;
                }
            } else if let Some(bytes) = T::u8_slice_mut(&mut *dst) {
                if let Some(token) = v4
                    && crate::avx512_v4::itx_u8(
                        token,
                        self,
                        dequant,
                        coeffs,
                        false,
                        bytes,
                        stride,
                        &mut scratch[0],
                    )
                {
                    return true;
                }
                if let Some(token) = backend.avx2_token() {
                    let sink = avx2::Sink::Add { dst: bytes, stride };
                    avx2::transform(token, self, dequant, coeffs, false, sink, &mut scratch[0]);
                    return true;
                }
            }
        }
        if let Some(words) = T::u16_slice_mut(&mut *dst)
            && let Some(value) = self.flat_residual_with(Some(backend), coeffs, dequant, bit_depth)
        {
            let block = (0, stride, w, self.h());
            crate::reconstruct::add_constant_u16_rows_with(
                backend,
                words,
                block,
                value,
                bit_depth.max_sample(),
            );
            return true;
        }
        #[cfg(target_arch = "aarch64")]
        if self.w_log2 > 5 || self.h_log2 > 5 {
            return self.add_scaled_with(
                backend,
                coeffs,
                (dequant, bit_depth),
                dst,
                stride,
                scratch,
            );
        }
        #[cfg(target_arch = "aarch64")]
        let h = self.h();
        #[cfg(target_arch = "aarch64")]
        if let (Some(token), Some(words)) = (backend.neon_token(), T::u16_slice_mut(&mut *dst)) {
            let (input, block) = ((coeffs, w, dequant), (words, stride, bit_depth));
            let Err(coded) = neon::add_words(token, *self, input, block, &mut scratch[1]) else {
                return true;
            };
            if coded > 0 {
                neon::wide_rows(token, *self, coded, scratch, bit_depth);
            }
            let t = self.transform8(dequant, bit_depth);
            return self.run_add(backend, t, (coeffs, w, coded > 0), dst, stride, scratch);
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(token) = backend.neon_token()
            && let Some(dst) = T::u8_slice_mut(&mut *dst)
        {
            if self.flat
                && let Some(dc) = dc_prefix(backend, coeffs, w)
            {
                neon::add_flat(token, *self, (dc, dequant), (dst, stride));
            } else if w * h <= 32 {
                neon::add_small(token, *self, (coeffs, dequant), (dst, stride));
            } else {
                neon::add(
                    token,
                    *self,
                    (coeffs, w, dequant),
                    (dst, stride),
                    &mut scratch[0],
                );
            }
            return true;
        }
        let t = self.transform8(dequant, bit_depth);
        self.run_add(backend, t, (coeffs, w, false), dst, stride, scratch)
    }

    #[cfg(target_arch = "aarch64")]
    #[inline(never)]
    fn add_scaled_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        coeffs: &[i32],
        (dequant, bit_depth): (Option<FlatDequant>, BitDepth),
        dst: &mut [T],
        stride: usize,
        scratch: &mut InverseTransformAddScratch,
    ) -> bool {
        let adj_w = self.adj_w();
        let mut wide = false;
        if let (Some(token), Some(words)) = (backend.neon_token(), T::u16_slice_mut(&mut *dst)) {
            let block = (words, stride, bit_depth);
            let Err(coded) =
                neon::add_scaled_words(token, *self, (coeffs, dequant), block, scratch)
            else {
                return true;
            };
            if coded > 0 {
                neon::wide_rows(token, *self, coded, scratch, bit_depth);
                wide = true;
            }
        } else if let Some(token) = backend.neon_token()
            && let Some(dst) = T::u8_slice_mut(&mut *dst)
        {
            if self.flat
                && let Some(dc) = dc_prefix(backend, coeffs, adj_w)
            {
                neon::add_flat(token, *self, (dc, dequant), (dst, stride));
            } else {
                neon::add_scaled(token, *self, (coeffs, dequant), (dst, stride), scratch);
            }
            return true;
        }
        let t = self.transform8(dequant, bit_depth);
        self.run_add(backend, t, (coeffs, adj_w, wide), dst, stride, scratch)
    }

    /// Adds the secondary and primary inverse transforms using either row-major coefficients or the active primary-scan prefix, using `backend`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn add_secondary_quant_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        (quantizers, secondary): ((u32, u32, u32), &SecondaryInverseTransform),
        quant: SecondaryQuant<'_>,
        dequant: &mut [i32],
        (dst, stride): (&mut [T], usize),
        scratch: &mut InverseTransformAddScratch,
    ) -> crate::Result<bool> {
        let bit_depth = secondary.bit_depth;
        if self.w_log2 >= 4
            && self.w_log2 <= 5
            && self.h_log2 <= 5
            && self.fits(dst.len(), stride)
            && let Some(rows) = dequant.first_chunk_mut::<64>()
        {
            let len = secondary_inverse_transform_quant_with(
                backend,
                quant,
                quantizers,
                secondary,
                SecondaryOutput::Rows8(rows),
            )?;
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = backend.avx512_v4()
                && self.w() >= 16
                && self.row != InverseTransform2dDim::Identity
            {
                if let (Some(dst), BitDepth::Eight) = (T::u8_slice_mut(&mut *dst), bit_depth)
                    && crate::avx512_v4::itx_u8(
                        v4,
                        self,
                        None,
                        &rows[..len],
                        true,
                        dst,
                        stride,
                        &mut scratch[0],
                    )
                {
                    return Ok(true);
                }
                if let Some(dst) = T::u16_slice_mut(&mut *dst)
                    && crate::avx512_v4::itx_words(
                        v4,
                        self,
                        None,
                        &rows[..len],
                        true,
                        (dst, stride, bit_depth),
                        &mut scratch[0],
                    )
                {
                    return Ok(true);
                }
            }
            #[cfg(target_arch = "x86_64")]
            if let (Some(token), Some(dst), BitDepth::Eight) =
                (backend.avx2_token(), T::u8_slice_mut(&mut *dst), bit_depth)
                && self.row != InverseTransform2dDim::Identity
            {
                let sink = avx2::Sink::Add { dst, stride };
                avx2::transform(token, self, None, &rows[..len], true, sink, &mut scratch[0]);
                return Ok(true);
            }
            #[cfg(target_arch = "x86_64")]
            if let (Some(token), Some(dst)) = (backend.avx2_token(), T::u16_slice_mut(&mut *dst))
                && self.row != InverseTransform2dDim::Identity
            {
                let block = (dst, stride, bit_depth);
                if avx2::transform_words(
                    token,
                    self,
                    None,
                    &rows[..len],
                    true,
                    block,
                    &mut scratch[0],
                ) {
                    return Ok(true);
                }
            }
            #[cfg(target_arch = "aarch64")]
            if let (Some(token), Some(dst), BitDepth::Eight) =
                (backend.neon_token(), T::u8_slice_mut(&mut *dst), bit_depth)
            {
                if len > 0 {
                    let scratch = &mut scratch[0];
                    neon::add(
                        token,
                        *self,
                        (&rows[..len], 8, None),
                        (dst, stride),
                        scratch,
                    );
                }
                return Ok(true);
            }
            let t = self.transform8(None, bit_depth);
            #[cfg(target_arch = "aarch64")]
            if let (Some(token), Some(words)) = (backend.neon_token(), T::u16_slice_mut(&mut *dst))
            {
                let (input, block) = ((&rows[..len], 8, None), (words, stride, bit_depth));
                let Err(coded) = neon::add_words(token, *self, input, block, &mut scratch[1])
                else {
                    return Ok(true);
                };
                if coded > 0 {
                    neon::wide_rows(token, *self, coded, scratch, bit_depth);
                }
                let input = (&rows[..len], 8, coded > 0);
                return Ok(self.run_add(backend, t, input, dst, stride, scratch));
            }
            return Ok(self.run_add(backend, t, (&rows[..len], 8, false), dst, stride, scratch));
        }
        let coded = secondary_inverse_transform_quant_with(
            backend,
            quant,
            quantizers,
            secondary,
            SecondaryOutput::Full(dequant),
        )?;
        Ok(self.add_with(
            backend,
            &dequant[..coded],
            (None, bit_depth),
            dst,
            stride,
            scratch,
        ))
    }

    fn run_add<T: ReconSample>(
        self,
        backend: SimdBackend,
        t: Transform8,
        input: (&[i32], usize, bool),
        dst: &mut [T],
        stride: usize,
        [rows, tile]: &mut InverseTransformAddScratch,
    ) -> bool {
        let (w, aw, ah) = (self.w(), self.adj_w(), self.adj_h());
        let tile = &mut tile[..aw * ah / 2];
        if !T::supports_bit_depth(t.bit_depth) || !run(backend, t, input, tile, rows, false) {
            return false;
        }
        let max = t.bit_depth.max_sample() as i16;
        #[cfg(target_arch = "aarch64")]
        if (w, self.h()) != (aw, ah) {
            let scale = (aw, w / aw, self.h() / ah);
            splot_core::with_simd!(backend, simd => add_tile_scaled(simd, tile, scale, dst, stride, max));
            return true;
        }
        if let Some(dst) = T::u8_slice_mut(&mut *dst) {
            splot_core::with_simd!(backend, simd => add_tile_u8(simd, tile, w, dst, stride));
        } else if let Some(dst) = T::u16_slice_mut(dst) {
            splot_core::with_simd!(backend, simd => add_tile_u16(simd, tile, w, (dst, stride), max));
        } else {
            return false;
        }
        true
    }

    fn fits(&self, len: usize, stride: usize) -> bool {
        let w = self.w();
        stride >= w
            && stride
                .checked_mul(self.h())
                .is_some_and(|end| end - stride + w <= len)
    }

    const fn transform8(self, dequant: Option<FlatDequant>, bit_depth: BitDepth) -> Transform8 {
        Transform8 {
            bit_depth,
            row: self.row,
            col: self.col,
            w: self.adj_w(),
            h: self.adj_h(),
            rescale: self.rescale,
            row_shift: self.row_shift,
            col_shift: self.col_shift,
            dequant,
        }
    }

    #[inline]
    fn flat_residual_with(
        &self,
        backend: Option<SimdBackend>,
        coeffs: &[i32],
        dequant: Option<FlatDequant>,
        bit_depth: BitDepth,
    ) -> Option<i32> {
        if !self.flat || coeffs.len() > self.adj_w() {
            return None;
        }
        let &first = coeffs.first()?;
        let dc = if coeffs.len() == 1 {
            first
        } else {
            let be = backend.or_else(|| {
                splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).ok()
            })?;
            dc_prefix(be, coeffs, self.adj_w())?
        };
        let dc = dequant.map_or(dc, |dq| {
            dequant_coefficient(dc, dq.dc, 1 << dq.denom_shift, bit_depth)
        });
        let (row_bound, col_bound) = bounds(bit_depth);
        let round = |v: i32, shift: u8| (v + (1 << (shift - 1))) >> shift;
        let dc = if self.rescale {
            dc.wrapping_mul(2896).wrapping_add(1 << 11) >> 12
        } else {
            dc
        };
        let dc = dc.clamp(-row_bound, row_bound - 1);
        let row = round(dc * 64, self.row_shift).clamp(-row_bound, row_bound - 1);
        Some(round(row * 64, self.col_shift).clamp(-col_bound, col_bound - 1))
    }

    /// The constant residual at `bit_depth` of a `DCT_DCT` block whose only nonzero coefficient is the first of `coeffs` (as `Self::add_with` takes them), or `None` when the block's residual is not constant.
    #[cfg(any(target_arch = "x86_64", test))]
    #[inline]
    #[must_use]
    pub(crate) fn flat_residual(
        &self,
        coeffs: &[i32],
        dequant: Option<FlatDequant>,
        bit_depth: BitDepth,
    ) -> Option<i32> {
        self.flat_residual_with(None, coeffs, dequant, bit_depth)
    }
}

#[inline]
pub(crate) fn inverse_transform_2d_8bit(
    backend: SimdBackend,
    t: Transform8,
    dequant: &[i32],
    residual: &mut [i32],
    scratch: &mut [i32; 32 * 32],
) -> bool {
    if residual.len() != t.w * t.h || dequant.len() > t.w * t.h {
        return false;
    }
    let shape = || {
        let dims = (t.w.trailing_zeros(), t.h.trailing_zeros());
        InverseTransformAdd::of(t.row, t.col, dims, (t.row_shift, t.col_shift), t.rescale)
    };
    #[cfg(target_arch = "x86_64")]
    let v4 = backend.avx512_v4().filter(|_| t.w >= 16);
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token()
        && (t.bit_depth == BitDepth::Eight || v4.is_some())
        && let Some(shape) = shape()
        && shape.w() == t.w
        && shape.h() == t.h
    {
        if let Some(v4) = v4
            && crate::avx512_v4::itx_residual(
                v4,
                &shape,
                t.dequant,
                dequant,
                t.bit_depth,
                residual,
                scratch,
            )
        {
            return true;
        }
        if t.bit_depth == BitDepth::Eight && shape.whole_rows(dequant.len()) {
            let sink = avx2::Sink::Residual(residual);
            avx2::transform(token, &shape, t.dequant, dequant, false, sink, scratch);
            return true;
        }
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(token) = backend.neon_token()
        && let Some(shape) = shape()
        && neon::add_residual(
            token,
            shape,
            (dequant, t.dequant, t.bit_depth),
            residual,
            scratch,
        )
    {
        return true;
    }
    run(backend, t, (dequant, t.w, false), residual, scratch, true)
}

fn valid(t: &Transform8, dequant: &[i32]) -> bool {
    dequant.len() <= t.w * t.h && matches!(t.w, 4 | 8 | 16 | 32) && matches!(t.h, 4 | 8 | 16 | 32)
}

#[inline]
fn dc_prefix(backend: SimdBackend, coeffs: &[i32], w: usize) -> Option<i32> {
    use fearless_simd::prelude::*;
    if coeffs.len() > w {
        return None;
    }
    let &dc = coeffs.first()?;
    if coeffs.len() == 1 {
        return Some(dc);
    }
    splot_core::with_simd!(backend, s => splot_core::in_scope!(s, {
        let zero = if let Some((first, rest)) = coeffs.as_chunks::<8>().0.split_first() {
            let ac = i32x8::load_array(s, [dc, 0, 0, 0, 0, 0, 0, 0]) ^ i32x8::from_slice(s, first);
            let mut all = rest.iter().fold(ac, |v, r| v | i32x8::from_slice(s, r));
            if !coeffs.len().is_multiple_of(8) {
                all |= i32x8::from_slice(s, coeffs.last_chunk::<8>()?);
            }
            all.simd_eq(i32x8::splat(s, 0)).all_true()
        } else {
            let all = if let Some(first) = coeffs.first_chunk::<4>() {
                let ac = i32x4::load_array(s, [dc, 0, 0, 0]) ^ i32x4::from_slice(s, first);
                if coeffs.len() > 4 {
                    ac | i32x4::from_slice(s, coeffs.last_chunk::<4>()?)
                } else {
                    ac
                }
            } else {
                let (a, b) = (coeffs.get(1).copied().unwrap_or(0), coeffs.get(2).copied().unwrap_or(0));
                i32x4::load_array(s, [0, a, b, 0])
            };
            all.simd_eq(i32x4::splat(s, 0)).all_true()
        };
        zero.then_some(dc)
    }))
}

fn dc_only(backend: SimdBackend, t: &Transform8, dequant: &[i32], in_w: usize) -> Option<i32> {
    let dc = dc_prefix(backend, dequant, in_w)?;
    Some(t.dequant.map_or(dc, |dq| {
        dequant_coefficient(dc, dq.dc, 1 << dq.denom_shift, t.bit_depth)
    }))
}

const fn bounds(bit_depth: crate::BitDepth) -> (i32, i32) {
    let bits = bit_depth.bits() as u32;
    (1 << (bits + 7), 1 << bits)
}

type Pass1d = Option<(Kernel1d, bool)>;

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy)]
enum Basis {
    Direct,
    Reversed,
    Odd,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl Basis {
    const fn size(self, n: usize) -> usize {
        match self {
            Self::Odd => n / 2,
            _ => n,
        }
    }

    const fn weight<const N: usize>(self, kernel: &[[i32; N]; N], row: usize, i: usize) -> i16 {
        let value = match self {
            Self::Direct => kernel[row][i],
            Self::Reversed => kernel[row][N - 1 - i],
            Self::Odd => kernel[2 * row + 1][i],
        };
        assert!(value == value as i16 as i32);
        value as i16
    }

    const fn pair<const N: usize>(self, kernel: &[[i32; N]; N], p: usize, i: usize) -> [i16; 2] {
        [
            self.weight(kernel, 2 * p, i),
            self.weight(kernel, 2 * p + 1, i),
        ]
    }
}

/// Every even row is a row of the half-size basis followed by its mirror.
/// Odd rows are antisymmetric. Both column layouts depend on these identities.
const fn check_dct<const N: usize, const H: usize>(kernel: &[[i32; N]; N], half: &[[i32; H]; H]) {
    assert!(N == 2 * H);
    let mut row = 0;
    while row < N {
        let even = row % 2 == 0;
        let sign = if even { 1 } else { -1 };
        let mut i = 0;
        while i < H {
            assert!(kernel[row][N - 1 - i] == sign * kernel[row][i]);
            if even {
                assert!(kernel[row][i] == half[row / 2][i]);
            }
            i += 1;
        }
        row += 1;
    }
}

const _: () = {
    check_dct(&DCT_KERNEL4, &[[64, 64], [64, -64]]);
    check_dct(&DCT_KERNEL8, &DCT_KERNEL4);
    check_dct(&DCT_KERNEL16, &DCT_KERNEL8);
    check_dct(&DCT_KERNEL32, &DCT_KERNEL16);
};

pub(super) fn run(
    backend: SimdBackend,
    t: Transform8,
    (dequant, in_w, rows_done): (&[i32], usize, bool),
    out: &mut [i32],
    scratch: &mut [i32; 32 * 32],
    residual: bool,
) -> bool {
    if !valid(&t, dequant)
        || out.len() != t.w * t.h / if residual { 1 } else { 2 }
        || !(in_w == t.w || (in_w == 8 && t.w >= 16))
    {
        return false;
    }
    let pass = |dim, len| match dim {
        InverseTransform2dDim::Kernel(tx_type) => select_kernel(len, tx_type)
            .map(|kernel| Some((kernel, tx_type == InverseTransform1dType::Dct))),
        InverseTransform2dDim::Identity => Some(None),
    };
    let (Some(row), Some(col)) = (pass(t.row, t.w), pass(t.col, t.h)) else {
        return false;
    };
    if let Some(dc) = dc_only(backend, &t, dequant, in_w) {
        splot_core::with_simd!(backend, simd => {
            dc_only_transform(simd, t, dc, (row, col), out, residual);
        });
        return true;
    }
    let rows = Rows {
        input: dequant,
        in_w,
        coded: dequant.len().div_ceil(in_w).min(t.h),
        load: Load {
            rescale: t.rescale,
            dequant: t.dequant,
        },
        shift: u32::from(t.row_shift).min(31),
        bound: bounds(t.bit_depth).0,
    };
    let pass = ColPass {
        w: t.w,
        h: t.h,
        shift: u32::from(t.col_shift).min(31),
        bound: bounds(t.bit_depth).1,
        residual,
    };
    splot_core::with_simd!(backend, simd => {
        transform(simd, (row, col), (rows, rows_done), pass, out, scratch);
    });
    true
}

#[inline(always)]
fn transform<S: Simd>(
    simd: S,
    (row, col): (Pass1d, Pass1d),
    (rows, rows_done): (Rows<'_>, bool),
    pass: ColPass,
    out: &mut [i32],
    scratch: &mut [i32; 32 * 32],
) {
    if pass.residual || !rows_done {
        row_dispatch(simd, row, pass.w, rows, &mut scratch[..]);
    }
    if col.is_none() {
        let scale = identity_scale(pass.h);
        let coded = (rows.coded * pass.w).div_ceil(8);
        let row_outputs = scratch.as_chunks::<8>().0;
        for (index, chunk) in row_outputs.iter().enumerate().take(coded) {
            let v = i32x8::from_slice(simd, chunk) * scale;
            let v = round_lanes(v, pass.shift);
            put_out(simd, out, index, v, pass.bound, pass.residual);
        }
        let written = coded * if pass.residual { 2 } else { 1 };
        for words in out.as_chunks_mut::<4>().0.iter_mut().skip(written) {
            *words = [0; 4];
        }
        return;
    }
    if pass.w >= 8
        && (1..=2).contains(&rows.coded)
        && let Some((kernel, true)) = col
    {
        let ac = kernel.row(1).0;
        let chunks = pass.w / 8;
        let input = scratch.as_chunks::<8>().0;
        for c in 0..chunks {
            let even = i32x8::load_array_ref(simd, &input[c]) << 6;
            let odd = if rows.coded == 2 {
                i32x8::load_array_ref(simd, &input[chunks + c])
            } else {
                i32x8::splat(simd, 0)
            };
            #[cfg(target_arch = "x86_64")]
            let narrow = {
                use fearless_simd::prelude::*;
                matches!(simd.level(), fearless_simd::Level::Sse2(_))
                    && ((odd << 16) >> 16).simd_eq(odd).all_true()
            };
            for (r, &weight) in ac.iter().take(pass.h / 2).enumerate() {
                #[cfg(target_arch = "x86_64")]
                let v = if narrow {
                    simd.pairwise_dot_product_i16x16(
                        odd.bitcast(),
                        i32x8::splat(simd, weight & 0xffff).bitcast(),
                    )
                } else {
                    odd.mul_weight(i32x8::splat(simd, weight))
                };
                #[cfg(not(target_arch = "x86_64"))]
                let v = odd.mul_weight(i32x8::splat(simd, weight));
                for (y, sum) in [(r, even + v), (pass.h - 1 - r, even - v)] {
                    put_out(
                        simd,
                        out,
                        y * chunks + c,
                        round_lanes(sum, pass.shift),
                        pass.bound,
                        pass.residual,
                    );
                }
            }
        }
        return;
    }
    let input_rows = col_input_rows(pass.h, rows.coded);
    let chunks = scratch.as_chunks_mut::<8>().0.iter_mut();
    for chunk in chunks
        .take(input_rows * pass.w / 8)
        .skip((rows.coded * pass.w).div_ceil(8))
    {
        *chunk = [0; 8];
    }
    let pass = (pass, rows.coded);
    if pass.0.w == 4 {
        col_dispatch::<_, i32x4<S>>(simd, col, scratch, pass, out);
    } else {
        col_dispatch::<_, i32x8<S>>(simd, col, scratch, pass, out);
    }
}

#[inline(always)]
fn row_dispatch<S: Simd>(simd: S, row: Pass1d, w: usize, rows: Rows<'_>, out: &mut [i32]) {
    match row {
        None => row_pass_identity(simd, w, rows, out),
        Some((Kernel1d::N4(k), _)) => row_pass_4(simd, k, rows, out),
        Some((Kernel1d::N8(k, true), _)) => {
            row_pass::<_, i32x4<S>, 8, false, true>(simd, k, rows, out);
        }
        Some((Kernel1d::N8(k, false), true)) => {
            row_pass::<_, i32x4<S>, 8, true, false>(simd, k, rows, out);
        }
        Some((Kernel1d::N8(k, false), false)) => {
            row_pass::<_, i32x4<S>, 8, false, false>(simd, k, rows, out);
        }
        Some((Kernel1d::N16(k, true), _)) => {
            row_pass::<_, i32x4<S>, 16, false, true>(simd, k, rows, out);
        }
        Some((Kernel1d::N16(k, false), true)) => {
            row_pass::<_, i32x4<S>, 16, true, false>(simd, k, rows, out);
        }
        Some((Kernel1d::N16(k, false), false)) => {
            row_pass::<_, i32x4<S>, 16, false, false>(simd, k, rows, out);
        }
        Some((Kernel1d::N32(k), _)) => row_pass::<_, i32x8<S>, 32, true, false>(simd, k, rows, out),
    }
}

const fn identity_scale(len: usize) -> i32 {
    match len {
        4 => 128,
        8 => 181,
        16 => 256,
        _ => 362,
    }
}

fn first_kernel_row(pass: Pass1d, len: usize) -> [i32; 32] {
    let mut row = [0; 32];
    if let Some((kernel, _)) = pass {
        let (first, reversed) = kernel.row(0);
        let dst = &mut row[..first.len()];
        dst.copy_from_slice(first); // splot-copy-ok: expand the first transform matrix row into the 32-entry DC weights.
        if reversed {
            dst.reverse();
        }
    } else {
        row[0] = identity_scale(len);
    }
    row
}

fn dc_only_transform<S: Simd>(
    simd: S,
    t: Transform8,
    dc: i32,
    (row, col): (Pass1d, Pass1d),
    out: &mut [i32],
    residual: bool,
) {
    splot_core::in_scope!(simd, {
        let (row_bound, col_bound) = bounds(t.bit_depth);
        let dc = row_input(i32x8::splat(simd, dc), t.rescale, row_bound);
        let (row_shift, col_shift) = (
            u32::from(t.row_shift).min(31),
            u32::from(t.col_shift).min(31),
        );
        let kr = first_kernel_row(row, t.w);
        let kc = first_kernel_row(col, t.h);
        let row0 = |c: usize| {
            let k = kr.as_chunks::<8>().0.get(c).map_or([0; 8], |k| *k);
            clip_round(i32x8::from_slice(simd, &k) * dc, row_shift, row_bound)
        };
        let dct = |dim| dim == InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        if dct(t.row) && dct(t.col) {
            let value: [i32; 8] = round_lanes(row0(0) * kc[0], col_shift).into();
            let value = i32x8::splat(simd, value[0]);
            for index in 0..t.w * t.h / 8 {
                put_out(simd, out, index, value, col_bound, residual);
            }
            return;
        }
        if t.w == 4 {
            let (row0, _) = simd.split_i32x8(row0(0));
            let row0 = simd.combine_i32x4(row0, row0);
            for (index, &[a, b]) in kc.as_chunks::<2>().0.iter().take(t.h / 2).enumerate() {
                let k = i32x8::from_slice(simd, &[a, a, a, a, b, b, b, b]);
                let v = round_lanes(row0 * k, col_shift);
                put_out(simd, out, index, v, col_bound, residual);
            }
            return;
        }
        let chunks = t.w / 8;
        let mut row0s = [i32x8::splat(simd, 0); 4];
        for (c, slot) in row0s.iter_mut().enumerate().take(chunks) {
            *slot = row0(c);
        }
        for (r, &k) in kc.iter().take(t.h).enumerate() {
            for (c, &row0) in row0s.iter().take(chunks).enumerate() {
                let v = round_lanes(row0 * k, col_shift);
                put_out(simd, out, r * chunks + c, v, col_bound, residual);
            }
        }
    });
}

#[inline]
fn rescaled<S: Simd>(v: i32x8<S>, rescale: bool) -> i32x8<S> {
    if rescale {
        (v * 2896 + (1 << 11)) >> 12
    } else {
        v
    }
}

#[inline(always)]
fn row_input<S: Simd>(v: i32x8<S>, rescale: bool, bound: i32) -> i32x8<S> {
    let v = rescaled(v, rescale);
    v.max(i32x8::splat(v.simd, -bound))
        .min(i32x8::splat(v.simd, bound - 1))
}

#[inline]
fn clip_round<S: Simd, V: Lanes<S>>(sum: V, shift: u32, bound: i32) -> V {
    round_lanes(sum, shift)
        .max(V::splat(sum.token(), -bound))
        .min(V::splat(sum.token(), bound - 1))
}

#[inline]
fn round_lanes<S: Simd, V: SimdInt<S, Element = i32>>(sum: V, shift: u32) -> V {
    (sum + ((1u32 << shift) >> 1) as i32) >> shift
}

#[derive(Clone, Copy)]
struct Rows<'a> {
    input: &'a [i32],
    in_w: usize,
    coded: usize,
    load: Load,
    shift: u32,
    bound: i32,
}

impl Rows<'_> {
    #[inline]
    fn inputs<S: Simd>(self, simd: S, row: &[i32], k: usize, dc: bool) -> i32x8<S> {
        row_input(
            self.load.coeffs(simd, row, (8 * k, self.bound), dc),
            self.load.rescale,
            self.bound,
        )
    }
}

#[inline(always)]
fn row_pass<S: Simd, V: Lanes<S>, const N: usize, const SPLIT: bool, const REV: bool>(
    simd: S,
    kernel: &[[i32; N]; N],
    rows: Rows<'_>,
    out: &mut [i32],
) {
    let zero = i32x4::splat(simd, 0);
    let step = 32 / N;
    for r0 in (0..rows.coded).step_by(step) {
        let mut x = [[zero; 8]; 4];
        for (r, x) in (r0..).zip(&mut x).take(step) {
            let row = input_row(rows.input, r, rows.in_w);
            for (k, pair) in x.as_chunks_mut::<2>().0.iter_mut().take(N / 8).enumerate() {
                let v = rows.inputs(simd, row, k, r == 0 && k == 0);
                (pair[0], pair[1]) = simd.split_i32x8(v);
            }
        }
        let chunks = N / V::LEN;
        let mut sums = [[[V::splat(simd, 0); 4]; 2]; 4];
        for (g, k) in kernel.as_chunks::<4>().0.iter().enumerate() {
            if 4 * g >= rows.in_w || (N >= 32 && !simd.any_true_mask32x4(x[0][g].simd_ne(zero))) {
                continue;
            }
            for (lane, k) in k.iter().enumerate() {
                let parity = if SPLIT { lane % 2 } else { 0 };
                let len = if SPLIT { chunks / 2 } else { chunks };
                for (v, k) in k.chunks_exact(V::LEN).take(len).enumerate() {
                    let k = V::from_slice(simd, k);
                    for (sums, x) in sums.iter_mut().zip(&x).take(step) {
                        sums[parity][v] += V::splat(simd, x[g][lane]).mul_weight(k);
                    }
                }
            }
        }
        for (r, [first, second]) in (r0..rows.coded).zip(sums).take(step) {
            for i in 0..chunks {
                let v = if SPLIT && i < chunks / 2 {
                    first[i] + second[i]
                } else if SPLIT {
                    let i = chunks - 1 - i;
                    (first[i] - second[i]).reverse()
                } else if REV {
                    first[chunks - 1 - i].reverse()
                } else {
                    first[i]
                };
                let start = r * N + i * V::LEN;
                clip_round(v, rows.shift, rows.bound).store_slice(&mut out[start..start + V::LEN]);
            }
        }
    }
}

fn row_pass_4<S: Simd>(simd: S, kernel: &[[i32; 4]; 4], rows: Rows<'_>, out: &mut [i32]) {
    splot_core::in_scope!(simd, {
        let k = kernel.map(|k| i32x4::from_slice(simd, &k));
        let transform = {
            #[inline(always)]
            |x: i32x4<S>| {
                let term = |i: usize| i32x4::splat(simd, x[i]).mul_weight(k[i]);
                term(0) + term(1) + term(2) + term(3)
            }
        };
        for q in 0..rows.coded.div_ceil(2) {
            let (a, b) = simd.split_i32x8(rows.inputs(simd, rows.input, q, q == 0));
            let sum = simd.combine_i32x4(transform(a), transform(b));
            put(out, q, clip_round(sum, rows.shift, rows.bound));
        }
    });
}

fn row_pass_identity<S: Simd>(simd: S, w: usize, rows: Rows<'_>, out: &mut [i32]) {
    splot_core::in_scope!(simd, {
        let scale = identity_scale(w);
        let scaled = {
            #[inline(always)]
            |v: i32x8<S>| clip_round(v * scale, rows.shift, rows.bound)
        };
        if rows.in_w == w {
            for k in 0..(rows.coded * w).div_ceil(8) {
                put(out, k, scaled(rows.inputs(simd, rows.input, k, k == 0)));
            }
            return;
        }
        for r in 0..rows.coded {
            let row = input_row(rows.input, r, rows.in_w);
            for k in 0..w / 8 {
                let v = rows.inputs(simd, row, k, r == 0 && k == 0);
                put(out, r * w / 8 + k, scaled(v));
            }
        }
    });
}

#[derive(Clone, Copy)]
struct ColPass {
    w: usize,
    h: usize,
    shift: u32,
    bound: i32,
    residual: bool,
}

trait Lanes<S: Simd>: SimdInt<S, Element = i32> {
    fn mul_weight(self, k: Self) -> Self;

    fn put(simd: S, at: (usize, usize, usize), v: [Self; 4], out: (&mut [i32], i32, bool));
}

impl<S: Simd> Lanes<S> for i32x4<S> {
    #[inline]
    fn mul_weight(self, k: Self) -> Self {
        #[cfg(target_arch = "x86_64")]
        if matches!(self.simd.level(), fearless_simd::Level::Sse2(_)) {
            let wide = |x| self.simd.combine_i32x4(x, x);
            return self.simd.split_i32x8(wide(self).mul_weight(wide(k))).0;
        }
        self * k
    }

    #[inline(always)]
    fn put(
        simd: S,
        (_, _, start): (usize, usize, usize),
        v: [Self; 4],
        (out, bound, residual): (&mut [i32], i32, bool),
    ) {
        let [r0, r1, r2, r3] = v;
        put_out(
            simd,
            out,
            start / 2,
            simd.combine_i32x4(r0, r1),
            bound,
            residual,
        );
        put_out(
            simd,
            out,
            start / 2 + 1,
            simd.combine_i32x4(r2, r3),
            bound,
            residual,
        );
    }
}

impl<S: Simd> Lanes<S> for i32x8<S> {
    #[inline]
    fn mul_weight(self, k: Self) -> Self {
        #[cfg(target_arch = "x86_64")]
        if matches!(self.simd.level(), fearless_simd::Level::Sse2(_)) {
            let lo = self
                .simd
                .pairwise_dot_product_i16x16(self.bitcast(), (k & 0xffff).bitcast());
            let high = (self + 0x8000).bitcast::<i16x16<S>>() * (k << 16).bitcast::<i16x16<S>>();
            return lo + high.bitcast::<Self>();
        }
        self * k
    }

    #[inline(always)]
    fn put(
        simd: S,
        (w, c, start): (usize, usize, usize),
        v: [Self; 4],
        (out, bound, residual): (&mut [i32], i32, bool),
    ) {
        let chunks = w / 8;
        for (row, v) in (start..).zip(v) {
            put_out(simd, out, row * chunks + c, v, bound, residual);
        }
    }
}

fn col_input_rows(height: usize, coded: usize) -> usize {
    if height == 32 {
        coded.min(height)
    } else if height >= 8 && coded <= height / 2 {
        height / 2
    } else {
        height
    }
}

#[inline(always)]
fn col_dispatch<S: Simd, V: Lanes<S>>(
    simd: S,
    col: Pass1d,
    scratch: &[i32; 32 * 32],
    pass: (ColPass, usize),
    out: &mut [i32],
) {
    match col {
        None => {}
        Some((Kernel1d::N4(k), _)) => {
            col_pass::<_, V, 4, false, false>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N8(k, true), _)) => {
            col_pass::<_, V, 8, false, true>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N8(k, false), true)) => {
            col_pass::<_, V, 8, true, false>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N8(k, false), false)) => {
            col_pass::<_, V, 8, false, false>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N16(k, true), _)) => {
            col_pass::<_, V, 16, false, true>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N16(k, false), true)) => {
            col_pass::<_, V, 16, true, false>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N16(k, false), false)) => {
            col_pass::<_, V, 16, false, false>(simd, k, scratch, pass, out);
        }
        Some((Kernel1d::N32(k), _)) => {
            col_pass::<_, V, 32, true, false>(simd, k, scratch, pass, out);
        }
    }
}

#[inline(always)]
fn col_pass<S: Simd, V: Lanes<S>, const M: usize, const SPLIT: bool, const REV: bool>(
    simd: S,
    kernel: &[[i32; M]; M],
    scratch: &[i32; 32 * 32],
    (
        ColPass {
            w,
            shift,
            bound,
            residual,
            ..
        },
        coded,
    ): (ColPass, usize),
    out: &mut [i32],
) {
    let rows = col_input_rows(M, coded);
    let zero = V::splat(simd, 0);
    let outputs = if SPLIT { M / 2 } else { M };
    let round = |v: V| round_lanes(v, shift);
    for c in 0..w / V::LEN {
        let at = |r: usize| {
            let start = r * w + c * V::LEN;
            scratch
                .get(start..start + V::LEN)
                .map(|lanes| V::from_slice(simd, lanes))
        };
        for base in (0..outputs).step_by(4) {
            let mut sums = [[zero; 4]; 2];
            for (parity, sum) in sums.iter_mut().enumerate().take(1 + usize::from(SPLIT)) {
                let step = 1 + usize::from(SPLIT);
                for r in (parity..rows).step_by(step) {
                    let k = kernel.get(r).and_then(|k| k.get(base..base + 4));
                    let (Some(y), Some(k)) = (at(r), k) else {
                        break;
                    };
                    for (sum, &k) in sum.iter_mut().zip(k) {
                        *sum += y.mul_weight(V::splat(simd, k));
                    }
                }
            }
            let [first, second] = sums;
            if SPLIT {
                let low = core::array::from_fn(|o| round(first[o] + second[o]));
                V::put(simd, (w, c, base), low, (&mut *out, bound, residual));
                let high = core::array::from_fn(|o| round(first[3 - o] - second[3 - o]));
                V::put(
                    simd,
                    (w, c, M - 4 - base),
                    high,
                    (&mut *out, bound, residual),
                );
            } else if REV {
                let high = core::array::from_fn(|o| round(first[3 - o]));
                V::put(
                    simd,
                    (w, c, M - 4 - base),
                    high,
                    (&mut *out, bound, residual),
                );
            } else {
                V::put(
                    simd,
                    (w, c, base),
                    first.map(round),
                    (&mut *out, bound, residual),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_prefix_rejects_each_nonzero_ac_lane() {
        let be = crate::test_backend();
        let mut seed = 0x726b_8839;
        let mut row = [0; 33];
        for width in [4, 8, 16, 32] {
            for n in 0..=width + 1 {
                for dc in [0, i32::MIN, i32::MAX, crate::lcg_next(&mut seed) as i32] {
                    row[0] = dc;
                    assert_eq!(
                        dc_prefix(be, &row[..n], width),
                        (1..=width).contains(&n).then_some(dc)
                    );
                }
                for i in 1..n {
                    row[i] = [i32::MIN, i32::MAX, 1, -1][i % 4];
                    assert_eq!(dc_prefix(be, &row[..n], width), None, "{width} {n} {i}");
                    row[i] = 0;
                }
            }
        }
    }

    #[test]
    fn empty_add_validates_storage_and_preserves_the_prediction() {
        let block = InverseTransformAdd::new(0, 4, 4, false).unwrap();
        let (_, backend) = crate::kernel_backend::policy_and_backend();
        let mut scratch = [[i32::MAX; 1024]; 2];
        let mut bytes = [215u8; 16 + 15 * 19];
        let mut words = [913u16; 16 + 15 * 19];
        let q8 = (None, BitDepth::Eight);
        let q10 = (None, BitDepth::Ten);
        for (len, stride, expected) in [
            (301, 19, true),
            (300, 19, false),
            (301, 15, false),
            (301, 0, false),
            (301, usize::MAX, false),
        ] {
            let b = &mut bytes[..len];
            let w = &mut words[..len];
            assert_eq!(
                block.add_with(backend, &[], q8, b, stride, &mut scratch),
                expected
            );
            assert_eq!(
                block.add_with(backend, &[], q10, w, stride, &mut scratch),
                expected
            );
        }
        assert!(!block.add_with(backend, &[], q10, &mut bytes, 19, &mut scratch));
        assert_eq!(bytes, [215; 301]);
        assert_eq!(words, [913; 301]);
        assert_eq!(scratch, [[i32::MAX; 1024]; 2]);
    }

    #[test]
    fn short_dct_columns_match_signed_matrix_products() {
        let (_, backend) = crate::kernel_backend::policy_and_backend();
        let col = Some((select_kernel(8, InverseTransform1dType::Dct).unwrap(), true));
        let load = Load {
            rescale: false,
            dequant: None,
        };
        let mut seed = 0x7dc7_04a5;
        let mut scratch = [0; 1024];
        let mut tile = [0; 32];
        for i in 0..24 {
            for x in 0..8 {
                scratch[x] = (crate::lcg_next(&mut seed) as i32) >> 15;
                scratch[8 + x] = match i {
                    0 => [0, -1, 32_767, -32_768][x % 4],
                    1 => [32_768, -32_769, 131_071, -131_072][x % 4],
                    _ => (crate::lcg_next(&mut seed) as i32) >> (15 + i % 3),
                };
            }
            for coded in [1, 2] {
                let rows = Rows {
                    input: &[],
                    in_w: 8,
                    coded,
                    load,
                    shift: 0,
                    bound: 1 << 17,
                };
                let pass = ColPass {
                    w: 8,
                    h: 8,
                    shift: 11,
                    bound: 1024,
                    residual: false,
                };
                splot_core::with_simd!(backend, simd => transform(simd,(None,col),(rows,true),pass,&mut tile,&mut scratch));
                let expected: [i16; 64] = core::array::from_fn(|j| {
                    let x = j % 8;
                    let y = j / 8;
                    let sum = (0..coded)
                        .map(|k| scratch[k * 8 + x] * DCT_KERNEL8[k][y])
                        .sum::<i32>();
                    ((sum + 1024) >> 11) as i16
                });
                assert_eq!(tile.as_slice(), tile_words(&expected));
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn sse2_transform_weights_preserve_wide_signed_samples() {
        let simd = baseline_simd!(t => t.level().as_sse2().unwrap());
        let mut seed = 0x3322_1155;
        let edge = [0, -1, 32_767, 32_768, -32_769, -32_768, -40_211, 37_441];
        for i in 0..96 {
            let input = match i {
                0 => edge,
                1 => core::array::from_fn(|j| [-524_288, 524_287][j % 2]),
                _ => core::array::from_fn(|_| (crate::lcg_next(&mut seed) as i32) >> 12),
            };
            let weights = DCT_KERNEL32[i % 32].first_chunk::<8>().unwrap();
            let got =
                i32x8::load_array(simd, input).mul_weight(i32x8::load_array_ref(simd, weights));
            assert_eq!(
                got.to_array(),
                core::array::from_fn(|j| input[j] * weights[j])
            );
        }
    }

    fn tile_samples(count: usize, mut state: u32) -> Vec<i16> {
        (0..count)
            .map(|i| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                match i % 7 {
                    0 => i16::MIN,
                    1 => i16::MAX,
                    2 => (state >> 20) as i16 % 300,
                    _ => (state >> 16) as i16,
                }
            })
            .collect()
    }

    fn tile_words(samples: &[i16]) -> Vec<i32> {
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| i32::from(lo as u16) | i32::from(hi) << 16)
            .collect()
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_tile_sinks() {
        let (_, resolved) = crate::kernel_backend::policy_and_backend();
        splot_core::with_simd!(resolved, simd => {
            tile_sink_case::<u8>(BitDepth::Eight, "u8", |tile, w, dst, stride, _| add_tile_u8(simd, tile, w, dst, stride));
            for depth in [BitDepth::Eight, BitDepth::Ten] {
                tile_sink_case::<u16>(depth, "u16", |tile, w, dst, stride, max| add_tile_u16(simd, tile, w, (dst, stride), max));
            }
        });
    }

    fn tile_sink_case<T: ReconSample>(
        depth: BitDepth,
        storage: &str,
        mut run: impl FnMut(&[i32], usize, &mut [T], usize, i16),
    ) {
        use crate::kernel_timing::{Fixture, KernelSource, selected_case};
        use std::hint::black_box;
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let (isa, max, h) = (
            resolved.without_avx512().kind().as_str(),
            depth.max_sample(),
            4,
        );
        for w in [4usize, 16] {
            let label = format!("transform/{}/{w}x{h}/tile-add-{storage}", depth.bits());
            if !selected_case(&label) {
                continue;
            }
            let (seed, stride) = ((w * 31 + h) as u32, w + 3);
            let samples = tile_samples(w * h, seed);
            let tile = tile_words(&samples);
            let initial: Vec<_> = (0..stride * h + 2)
                .map(|i| T::try_from_u16((i * 37) as u16 & max).unwrap())
                .collect();
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{w},{h}],"stride":{stride},"destination_offset":1,"sample_type":"{storage}","input_type":"packed i16","seed":{seed},"mutable_state":"restore prediction","pixels_per_call":{},"blocks_per_call":1}}"#,
                depth.bits(),
                w * h
            );
            let implementation = format!("transform.add-tile-{storage}.{isa}");
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: registered::add_fingerprint(&tile, &initial, &[]),
                implementation: &implementation,
                source: KernelSource::generic(isa),
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: false,
            };
            registered::checked_add(
                &label,
                &fixture,
                &initial,
                (w, stride, max),
                |dst| {
                    run(black_box(&tile), w, dst, stride, max as i16);
                    true
                },
                || samples.iter().copied().map(i32::from).collect(),
            );
        }
    }

    #[test]
    fn tile_sinks_and_typed_backend_match_oracle() {
        for (w, h) in [(4, 4), (4, 16), (8, 8), (16, 4), (32, 8)] {
            let (st, len) = (w + 3, (h - 1) * (w + 3) + w);
            for pat in 0..4 {
                let s = match pat {
                    0 => vec![0i16; w * h],
                    1 => vec![i16::MAX; w * h],
                    2 => (0..w * h)
                        .map(|i| [i16::MAX, i16::MIN][(i % 2) ^ 1])
                        .collect(),
                    _ => tile_samples(w * h, (w * 31 + h) as u32),
                };
                let tile = tile_words(&s);
                for max in [255u16, 1023, 4095] {
                    let pred: Vec<u16> = (0..len)
                        .map(|i| [0, max, (i as u16 * 37) % (max + 1)][i % 3])
                        .collect();
                    let (mut want, mut wide) = (pred.clone(), pred.clone());
                    crate::transform_reference::add_samples(&mut want, (0, w, st), max, &s);
                    baseline_simd!(sm => add_tile_u16(sm, &tile, w, (&mut wide, st), max as i16));
                    assert_eq!(wide, want);
                    if max == 255 {
                        let mut narrow: Vec<u8> = pred.iter().map(|&p| p as u8).collect();
                        baseline_simd!(sm => add_tile_u8(sm, &tile, w, &mut narrow, st));
                        assert!(narrow.iter().map(|&p| u16::from(p)).eq(want));
                    }
                }
            }
        }
        let backend =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let add = InverseTransformAdd::new(0, 4, 3, false).unwrap();
        let (w, h, st) = (add.w(), add.h(), add.w() + 5);
        let sec = SecondaryInverseTransform {
            w,
            h,
            n: 16,
            kernel: 0,
            sec_tx_type: 1,
            primary_scan_class: crate::coefficient_scan::TransformClass::TwoD,
            transpose: false,
            bit_depth: BitDepth::Eight,
        };
        let scan = crate::coefficient_scan_slice(w, h, sec.primary_scan_class).unwrap();
        let (mut sa, mut sb) = (Box::new([[0i32; 1024]; 2]), Box::new([[0i32; 1024]; 2]));
        for (prefix, denom) in [(0, 1), (7, 4), (16, 8)] {
            let compact: Vec<_> = (0..prefix).map(|i| i * 7 - 31).collect();
            let mut raster = vec![0; w * h];
            for (&v, &pos) in compact.iter().zip(scan) {
                raster[usize::from(pos)] = v;
            }
            let mut ea = vec![7u8; (h - 1) * st + w];
            let (mut aa, mut edq, mut adq) = (ea.clone(), vec![99; w * h], vec![99; w * h]);
            let run_sq = |sq, dq: &mut [i32], out: &mut [u8], sc: &mut [[i32; 1024]; 2]| {
                add.add_secondary_quant_with(
                    backend,
                    ((13, 29, denom), &sec),
                    sq,
                    dq,
                    (out, st),
                    sc,
                )
                .unwrap()
            };
            assert_eq!(
                run_sq(SecondaryQuant::Raster(&raster), &mut edq, &mut ea, &mut sa),
                run_sq(SecondaryQuant::Scan(&compact), &mut adq, &mut aa, &mut sb)
            );
            assert_eq!((adq, aa), (edq, ea));
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx512_inverse_transform_matches_scalar_oracle() {
        let Some(backend) = crate::wide_kernels::test_support::avx512_backend() else {
            return;
        };
        let fallback = backend.without_avx512();
        let flat = FlatDequant::new(192, 224, 4);
        let mut seed = 0x55aa_1234u64;
        let mut s_v4 = Box::new([[0i32; 1024]; 2]);
        let mut s_ref = Box::new([[0i32; 1024]; 2]);
        for (lw, lh) in [(4, 2), (4, 3), (4, 4), (4, 5), (5, 3), (5, 4), (5, 5)] {
            let (w, h) = (1usize << lw, 1usize << lh);
            let stride = w + 5;
            for (ty, ddt) in [
                (0, false),
                (1, false),
                (2, false),
                (3, false),
                (6, false),
                (9, false),
                (3, true),
                (6, true),
            ] {
                let Some(shape) = InverseTransformAdd::new(ty, lw, lh, ddt) else {
                    continue;
                };
                for &(scale, dq_opt, rows_coded) in &[
                    (120, flat, h),
                    (120, None, h),
                    (120, flat, 1),
                    (120, flat, 2.min(h)),
                    (3500, flat, h),
                    (8192, flat, h),
                ] {
                    let coeffs: Vec<i32> = (0..rows_coded * w)
                        .map(|i| {
                            if scale >= 3500 {
                                if i % 3 == 0 { scale } else { -scale / 2 }
                            } else {
                                ((crate::lcg_next(&mut seed) % 251) as i32) - 125
                            }
                        })
                        .collect();
                    let pred8: Vec<u8> = (0..h * stride)
                        .map(|i| ((i * 37 + 19) & 0xff) as u8)
                        .collect();
                    let (mut got8, mut want8) = (pred8.clone(), pred8.clone());
                    assert!(shape.add_with(
                        backend,
                        &coeffs,
                        (dq_opt, BitDepth::Eight),
                        &mut got8,
                        stride,
                        &mut s_v4,
                    ));
                    assert!(shape.add_with(
                        fallback,
                        &coeffs,
                        (dq_opt, BitDepth::Eight),
                        &mut want8,
                        stride,
                        &mut s_ref,
                    ));
                    assert_eq!(
                        got8, want8,
                        "8-bit {w}x{h} ty={ty} ddt={ddt} scale={scale} rows={rows_coded}"
                    );
                    let pred10: Vec<u16> = (0..h * stride)
                        .map(|i| ((i * 53 + 7) % 1024) as u16)
                        .collect();
                    let (mut got10, mut want10) = (pred10.clone(), pred10.clone());
                    assert!(shape.add_with(
                        backend,
                        &coeffs,
                        (dq_opt, BitDepth::Ten),
                        &mut got10,
                        stride,
                        &mut s_v4,
                    ));
                    assert!(shape.add_with(
                        fallback,
                        &coeffs,
                        (dq_opt, BitDepth::Ten),
                        &mut want10,
                        stride,
                        &mut s_ref,
                    ));
                    assert_eq!(
                        got10, want10,
                        "10-bit {w}x{h} ty={ty} ddt={ddt} scale={scale} rows={rows_coded}"
                    );
                    if dq_opt.is_none() {
                        for bd in [BitDepth::Eight, BitDepth::Ten] {
                            let tx = shape.transform8(None, bd);
                            let (mut r_v4, mut r_ref) = (vec![0i32; w * h], vec![0i32; w * h]);
                            assert!(inverse_transform_2d_8bit(
                                backend,
                                tx,
                                &coeffs,
                                &mut r_v4,
                                &mut s_v4[0],
                            ));
                            assert!(inverse_transform_2d_8bit(
                                fallback,
                                tx,
                                &coeffs,
                                &mut r_ref,
                                &mut s_ref[0],
                            ));
                            assert_eq!(r_v4, r_ref, "residual {bd:?} {w}x{h} ty={ty} ddt={ddt}");
                        }
                    }
                }
            }
        }
        let token = backend.avx512_v4().unwrap();
        for (lw, lh) in [(4, 3), (4, 4), (5, 4), (5, 5)] {
            let shape = InverseTransformAdd::new(0, lw, lh, false).unwrap();
            let (w, stride) = (shape.w(), shape.w() + 5);
            let prediction = vec![511u16; stride * (shape.h() - 1) + w];
            for index in [0, 7, 8, 55, 63] {
                let mut packed = core::array::from_fn::<_, 64, _>(|i| (i as i32 * 61) % 521 - 260);
                packed[index] = if index % 2 == 0 { 65_535 } else { -65_536 };
                let mut rows = vec![0; w * 8];
                for (src, row) in packed.chunks_exact(8).zip(rows.chunks_exact_mut(w)) {
                    row[..8].copy_from_slice(src); // splot-copy-ok: unpack test rows for the oracle
                }
                let (mut got, mut want) = (prediction.clone(), prediction.clone());
                assert!(crate::avx512_v4::itx_words(
                    token,
                    shape,
                    None,
                    &packed,
                    true,
                    (&mut got, stride, BitDepth::Ten),
                    &mut s_v4[0],
                ));
                assert!(shape.add_with(
                    fallback,
                    &rows,
                    (None, BitDepth::Ten),
                    &mut want,
                    stride,
                    &mut s_ref,
                ));
                assert_eq!(got, want, "packed {lw}x{lh} at {index}");
            }
        }
        for (lw, lh, lens) in [
            (4u32, 4u32, &[5usize, 15, 21][..]),
            (5, 5, &[7, 24, 35, 50][..]),
        ] {
            let (w, h) = (1usize << lw, 1usize << lh);
            let shape = InverseTransformAdd::new(0, lw, lh, false).unwrap();
            for &len in lens {
                let coeffs: Vec<i32> = (0..len)
                    .map(|i| ((i as i32 * 37 + 13) % 211) - 105)
                    .collect();
                for bd in [BitDepth::Eight, BitDepth::Ten] {
                    let tx = shape.transform8(None, bd);
                    let (mut r_v4, mut r_ref) = (vec![0i32; w * h], vec![0i32; w * h]);
                    assert!(inverse_transform_2d_8bit(
                        backend,
                        tx,
                        &coeffs,
                        &mut r_v4,
                        &mut s_v4[0],
                    ));
                    assert!(inverse_transform_2d_8bit(
                        fallback,
                        tx,
                        &coeffs,
                        &mut r_ref,
                        &mut s_ref[0],
                    ));
                    assert!(r_v4.iter().any(|&v| v != 0));
                    assert_eq!(r_v4, r_ref, "prefix {bd:?} {w}x{h} len={len}");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "inverse_transform_2d_8bit/tests/registered.rs"]
mod registered;
