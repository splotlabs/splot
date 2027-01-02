// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.3 secondary (inverse) transform process.
#![expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m512i, _mm512_add_epi32, _mm512_castsi512_si128, _mm512_castsi512_si256,
    _mm512_extracti32x4_epi32, _mm512_extracti32x8_epi32, _mm512_madd_epi16,
    _mm512_maskz_permutex2var_epi32, _mm512_maskz_permutexvar_epi32, _mm512_max_epi32,
    _mm512_min_epi32, _mm512_permutexvar_epi32, _mm512_set1_epi32, _mm512_setzero_si512,
    _mm512_slli_epi32, _mm512_srai_epi32,
};
use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdIntWiden as _, SimdMask as _, i16x16, i32x8, u32x8,
};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{SimdCombine as _, i16x8, i32x4};

use splot_core::simd::SimdBackend;
use splot_tables::tables::secondary_transform::{IST_4X4_KERNEL, IST_8X8_KERNEL, STX_SCAN_MAP};

use crate::coefficient_scan::TransformClass;
use crate::error::len_err;
use crate::{BitDepth, Result};

const IST_4X4_HEIGHT: usize = 8;
const IST_4X4_WIDTH: usize = 16;
pub(crate) const IST_8X8_HEIGHT: usize = 32;
pub(crate) const IST_8X8_WIDTH: usize = 48;
const IST_SET_SIZE_4X4: usize = 14;
const IST_SET_SIZE_8X8: usize = 11;
const STX_TYPES: usize = 4;

const STX_SCAN_ORDER_4X4: [usize; IST_4X4_WIDTH] =
    [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

const STX_SCAN_ORDER_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Caller-resolved parameters for the AV2 § 7.15.3 secondary transform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecondaryInverseTransform {
    /// Operating width `Min(32, Tx_Width`txSz`)` (a power of two in `4..=32`).
    pub w: usize,
    /// Operating height `Min(32, Tx_Height`txSz`)` (a power of two in `4..=32`).
    pub h: usize,
    /// § 7.15.3 input coefficient count (`n`), at most the kernel height.
    pub n: usize,
    /// § 9.7 IST kernel-set index (`kernel`).
    pub kernel: usize,
    /// § 7.15.3 secondary transform type (`sec_tx_type`, `1..=3`).
    pub sec_tx_type: usize,
    /// AVM-compatible input scan class for the primary transform.
    pub primary_scan_class: TransformClass,
    /// § 7.15.3 output transpose flag.
    pub transpose: bool,
    /// Active decoded bit depth (bounds the `Clip3`).
    pub bit_depth: BitDepth,
}

/// The § 7.15.3 geometry of one secondary transform, shared by the inverse and an encoder's forward transform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecondaryTransformLayout {
    /// Row-major block positions of the `n` inputs, the first `n` of the primary scan.
    pub inputs: &'static [u16],
    /// Row-major block positions of the 4x4 or 8x8 corner that holds the outputs. Every kernel of a block has the same corner.
    pub corner: &'static [u16],
    /// The entry of `corner` of each output.
    pub outputs: &'static [u8],
    /// One kernel row for each input, with one weight for each output.
    pub kernel: &'static [i8],
    /// The `Clip3` bound `1 << (BitDepth + 7)`.
    pub bound: i32,
}

/// The 4x4 kernels write the whole corner in scan order.
static OUTPUTS_4X4: [u8; IST_4X4_WIDTH] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

static STX_SCAN_MAP_U8: [[[u8; IST_8X8_WIDTH]; 3]; IST_SET_SIZE_8X8] = {
    let (mut out, mut i) = ([[[0u8; IST_8X8_WIDTH]; 3]; IST_SET_SIZE_8X8], 0);
    while i < IST_SET_SIZE_8X8 * 3 * IST_8X8_WIDTH {
        out[i / (3 * IST_8X8_WIDTH)][i / IST_8X8_WIDTH % 3][i % IST_8X8_WIDTH] =
            STX_SCAN_MAP[i / (3 * IST_8X8_WIDTH)][i / IST_8X8_WIDTH % 3][i % IST_8X8_WIDTH] as u8;
        i += 1;
    }
    out
};

/// [`SecondaryTransformLayout::corner`] by output transpose and `log2(w) - 2`.
type Corners<const N: usize> = [[[u16; N]; 4]; 2];
static CORNERS_4X4: Corners<16> = corners(&STX_SCAN_ORDER_4X4, 4);
static CORNERS_8X8: Corners<64> = corners(&STX_SCAN_ORDER_8X8, 8);

const fn corners<const N: usize>(scan: &[usize; N], side: usize) -> Corners<N> {
    let mut corners = [[[0; N]; 4]; 2];
    let mut i = 0;
    while i < 4 * N {
        let (size, x, y) = (i / N, scan[i % N] % side, scan[i % N] / side);
        corners[0][size][i % N] = ((y << (size + 2)) + x) as u16;
        corners[1][size][i % N] = ((x << (size + 2)) + y) as u16;
        i += 1;
    }
    corners
}

/// The § 7.15.3 layout of `params`.
pub fn secondary_transform_layout(
    params: &SecondaryInverseTransform,
) -> Result<SecondaryTransformLayout> {
    let SecondaryInverseTransform {
        w, h, n, kernel, ..
    } = *params;
    let (scan, bound) = validated(params, w.wrapping_mul(h), 0)?;
    let stx = params.sec_tx_type - 1;
    let (transpose, size) = (usize::from(params.transpose), w.ilog2() as usize - 2);
    let (corner, outputs, kernel): (&[_], &[_], _) = if w >= 8 && h >= 8 {
        (
            &CORNERS_8X8[transpose][size],
            &STX_SCAN_MAP_U8[kernel][stx],
            IST_8X8_KERNEL[kernel][stx].as_flattened(),
        )
    } else {
        (
            &CORNERS_4X4[transpose][size],
            &OUTPUTS_4X4,
            IST_4X4_KERNEL[kernel][stx].as_flattened(),
        )
    };
    Ok(SecondaryTransformLayout {
        inputs: &scan[..n],
        corner,
        outputs,
        kernel: &kernel[..n * outputs.len()],
        bound,
    })
}

/// Applies the AV2 § 7.15.3 secondary inverse transform to `dequant` using caller-selected `backend`.
#[inline]
pub fn secondary_inverse_transform_with(
    backend: SimdBackend,
    dequant: &mut [i32],
    params: &SecondaryInverseTransform,
) -> Result<()> {
    let coded = dequant.len();
    secondary_inverse_transform_prefix_with(backend, dequant, coded, params).map(|_| ())
}

#[inline]
pub(crate) fn secondary_inverse_transform_prefix_with(
    backend: SimdBackend,
    dequant: &mut [i32],
    coded: usize,
    params: &SecondaryInverseTransform,
) -> Result<usize> {
    let (scan, bound) = validated(params, dequant.len(), coded)?;
    let mut coefs = [0i32; IST_8X8_HEIGHT];
    gather_raster(&mut coefs[..params.n], &dequant[..coded], scan);
    splot_core::with_simd!(backend, simd => {
        let groups = coefs.as_chunks_mut::<8>().0;
        for chunk in groups.iter_mut().take(params.n.div_ceil(8)) {
            i32x8::load_array_ref(simd, chunk)
                .max(i32x8::splat(simd, -bound))
                .min(i32x8::splat(simd, bound - 1))
                .store_array(chunk);
        }
    });
    Ok(transform_into_with(
        backend, &coefs, params, params.w, dequant, coded,
    ))
}

/// Quantized inputs of a § 7.15.3 secondary inverse transform.
#[derive(Clone, Copy, Debug)]
pub enum SecondaryQuant<'a> {
    /// Row-major coefficients through the last stored raster position.
    Raster(&'a [i32]),
    /// Up to `n` coefficients in the primary scan order of the transform.
    Scan(&'a [i32]),
}

pub(crate) enum SecondaryOutput<'a> {
    Full(&'a mut [i32]),
    Rows8(&'a mut [i32; 64]),
}

#[inline]
pub(crate) fn secondary_inverse_transform_quant_with(
    backend: SimdBackend,
    quant: SecondaryQuant<'_>,
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    dequant: SecondaryOutput<'_>,
) -> Result<usize> {
    let (len, w, dst) = match dequant {
        SecondaryOutput::Full(dst) => (dst.len(), params.w, dst),
        SecondaryOutput::Rows8(rows) => {
            if params.w < 16 {
                return Err(crate::error::param_err("SecondaryTransformInvalidShape"));
            }
            (params.w.wrapping_mul(params.h), 8, rows.as_mut_slice())
        }
    };
    let coefs = dequantized_inputs_with(backend, quant, quantizers, params, len)?;
    Ok(transform_into_with(backend, &coefs, params, w, dst, 0))
}

/// Applies flat dequantization and the secondary inverse transform to a primary-scan prefix.
#[inline]
pub fn secondary_inverse_transform_scan_with(
    backend: SimdBackend,
    quant: &[i32],
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    out: &mut [i32],
) -> Result<usize> {
    secondary_inverse_transform_quant_with(
        backend,
        SecondaryQuant::Scan(quant),
        quantizers,
        params,
        SecondaryOutput::Full(out),
    )
}

#[inline]
fn gather_raster(out: &mut [i32], values: &[i32], scan: &[u16]) {
    for (slot, &pos) in out.iter_mut().zip(scan) {
        *slot = values.get(usize::from(pos)).copied().unwrap_or(0);
    }
}

#[inline]
fn dequant_ist_pow2<S: Simd>(
    simd: S,
    coefs: &mut [i32; IST_8X8_HEIGHT],
    n: usize,
    (dc, ac, shift): (u32, u32, u32),
    bound: i32,
) {
    splot_core::in_scope!(simd, {
        let groups = coefs.as_chunks_mut::<8>().0;
        for (k, chunk) in groups.iter_mut().take(n.div_ceil(8)).enumerate() {
            let first = if k == 0 { dc } else { ac };
            let q2 = u32x8::load_array(simd, [first, ac, ac, ac, ac, ac, ac, ac]);
            let input = i32x8::from_slice(simd, chunk);
            crate::dequant_process::dequant_lanes(simd, input, q2, shift, bound).store_slice(chunk);
        }
    });
}

#[expect(clippy::inline_always, reason = "4-vector IST range check")]
#[inline(always)]
fn needs_wide<S: Simd>(simd: S, coefs: &[i32; IST_8X8_HEIGHT], large: bool) -> bool {
    let (bias, chunks) = (i32x8::splat(simd, 1 << 15), coefs.as_chunks::<8>().0);
    let mut bits = i32x8::load_array_ref(simd, &chunks[0]) + bias;
    if large {
        for c in &chunks[1..] {
            bits |= i32x8::load_array_ref(simd, c) + bias;
        }
    }
    (bits & i32x8::splat(simd, !0xFFFF))
        .simd_ne(i32x8::splat(simd, 0))
        .any_true()
}

#[inline]
fn ist_8x8_simd<S: Simd>(
    simd: S,
    kernel: Option<&IstKernel>,
    coefs: &[i32],
    wide: bool,
    bound: i32,
    (w, len): (usize, usize),
    dequant: &mut [i32],
) {
    splot_core::in_scope!(simd, {
        let zero = i32x8::splat(simd, 0);
        let mut sums = [zero; 6];
        let rows = if let Some(kernel) = kernel {
            accumulate_kernel_pairs(simd, &kernel.pairs, coefs, wide, &mut sums);
            raster_rows(simd, kernel.layout, sums.map(|s| clip(simd, s, bound)))
        } else {
            [zero; 8]
        };
        if let (8, Some(block)) = (w, dequant.first_chunk_mut::<64>()) {
            for (row, &t) in block.as_chunks_mut::<8>().0.iter_mut().zip(&rows) {
                t.store_array(row);
            }
        } else {
            for (dst, &t) in dequant[..len].chunks_mut(w).zip(&rows) {
                if let Some(row) = dst.first_chunk_mut::<8>() {
                    t.store_array(row);
                }
            }
        }
    });
}

#[inline]
fn ist_4x4_simd_into<S: Simd>(
    simd: S,
    (kernel, stx): (usize, usize),
    coefs: &[i32],
    (wide, bound, transpose): (bool, i32, bool),
    (w, len): (usize, usize),
    dequant: &mut [i32],
) {
    splot_core::in_scope!(simd, {
        let mut sums = [i32x8::splat(simd, 0); IST_4X4_WIDTH / 8];
        if let Some(pairs) = ist_4x4_pairs(kernel, stx) {
            accumulate_kernel_pairs(simd, pairs, coefs, wide, &mut sums);
        }
        let (r0, r1) = simd.split_i32x8(clip(simd, sums[0], bound));
        let (r2, r3) = simd.split_i32x8(clip(simd, sums[1], bound));
        let rows = if transpose {
            crate::pc_wiener::transpose4([r0, r1, r2, r3])
        } else {
            [r0, r1, r2, r3]
        };
        if let (4, Some(block)) = (w, dequant[..len].first_chunk_mut::<16>()) {
            let out = block.as_chunks_mut::<8>().0;
            simd.combine_i32x4(rows[0], rows[1])
                .store_array(&mut out[0]);
            simd.combine_i32x4(rows[2], rows[3])
                .store_array(&mut out[1]);
        } else {
            for (dst, &src) in dequant[..len].chunks_mut(w).zip(&rows) {
                if let Some(dst) = dst.first_chunk_mut::<4>() {
                    src.store_array(dst);
                }
            }
        }
    });
}

#[cfg(test)]
#[inline]
fn ist_4x4_simd<S: Simd>(
    simd: S,
    kernel: usize,
    stx: usize,
    coefs: &[i32],
    wide: bool,
    bound: i32,
) -> [i32; IST_4X4_WIDTH] {
    let mut out = [0i32; IST_4X4_WIDTH];
    ist_4x4_simd_into(
        simd,
        (kernel, stx),
        coefs,
        (wide, bound, false),
        (4, IST_4X4_WIDTH),
        &mut out,
    );
    out
}

fn dequantized_inputs_with(
    backend: SimdBackend,
    quant: SecondaryQuant<'_>,
    (dc_quant, ac_quant, dq_denom): (u32, u32, u32),
    params: &SecondaryInverseTransform,
    len: usize,
) -> Result<[i32; IST_8X8_HEIGHT]> {
    let (SecondaryQuant::Raster(values) | SecondaryQuant::Scan(values)) = quant;
    let (scan, bound) = validated(params, len, values.len())?;
    let mut coefs = [0i32; IST_8X8_HEIGHT];
    match quant {
        SecondaryQuant::Raster(values) => gather_raster(&mut coefs[..params.n], values, scan),
        SecondaryQuant::Scan(values) => {
            let dst = coefs[..params.n]
                .get_mut(..values.len())
                .ok_or(len_err(0, 0))?;
            dst.copy_from_slice(values); // splot-copy-ok: scan-ordered inputs go directly into the dequantization lanes.
        }
    }
    let dq_denom = dq_denom.max(1);
    if !dq_denom.is_power_of_two() {
        return Err(crate::error::param_err("InvalidDequantDenominator"));
    }
    let shift = dq_denom.trailing_zeros();
    splot_core::with_simd!(backend, simd => {
        dequant_ist_pow2(simd, &mut coefs, params.n, (dc_quant, ac_quant, shift), bound);
    });
    Ok(coefs)
}

fn validated(
    params: &SecondaryInverseTransform,
    len: usize,
    coded: usize,
) -> Result<(&'static [u16], i32)> {
    let SecondaryInverseTransform {
        w,
        h,
        n,
        kernel,
        sec_tx_type,
        primary_scan_class,
        bit_depth,
        ..
    } = *params;
    if !is_valid_side(w) || !is_valid_side(h) {
        return Err(crate::error::param_err("SecondaryTransformInvalidShape"));
    }
    let (set_size, kernel_height) = if w >= 8 && h >= 8 {
        (IST_SET_SIZE_8X8, IST_8X8_HEIGHT)
    } else {
        (IST_SET_SIZE_4X4, IST_4X4_HEIGHT)
    };
    if n == 0 || n > kernel_height || kernel >= set_size || !(1..STX_TYPES).contains(&sec_tx_type) {
        return Err(crate::error::param_err("SecondaryTransformInvalidParams"));
    }
    let scan = crate::coefficient_scan_slice(w, h, primary_scan_class)?;
    if len != w * h || coded > len {
        return Err(len_err(0, 0));
    }
    Ok((scan, 1i32 << (u32::from(bit_depth.bits()) + 7)))
}

fn transform_into_with(
    backend: SimdBackend,
    coefs: &[i32; IST_8X8_HEIGHT],
    params: &SecondaryInverseTransform,
    w: usize,
    dequant: &mut [i32],
    coded: usize,
) -> usize {
    let SecondaryInverseTransform {
        h,
        n,
        kernel,
        sec_tx_type,
        transpose,
        bit_depth,
        ..
    } = *params;
    let bound = 1i32 << (u32::from(bit_depth.bits()) + 7);
    let expected = w * h;
    let large = w >= 8 && h >= 8;
    let output_rows = if large { 8 } else { 4 };
    let len = coded
        .max((output_rows * w).min(expected))
        .min(dequant.len());
    let clear_from = if w == output_rows { w * output_rows } else { 0 };
    if clear_from < len {
        dequant[clear_from..len].fill(0);
    }
    let (active, stx) = (
        coefs.get(..n.div_ceil(2) * 2).unwrap_or(&coefs[..]),
        sec_tx_type - 1,
    );
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4() {
        let wide = bound > 1 << 15
            && splot_core::with_simd!(backend, simd => needs_wide(simd, coefs, large));
        if large {
            let k = ist_8x8_packed(transpose, kernel, stx);
            crate::avx512_v4::ist_8x8(v4, k, active, wide, bound, (w, len), dequant);
        } else {
            crate::avx512_v4::ist_4x4(
                v4,
                (kernel, stx),
                active,
                (wide, bound, transpose),
                (w, len),
                dequant,
            );
        }
        return len;
    }
    splot_core::with_simd!(backend, simd => {
        let wide = bound > 1 << 15 && needs_wide(simd, coefs, large);
        if large {
            let k = ist_8x8_packed(transpose, kernel, stx);
            ist_8x8_simd(simd, k, active, wide, bound, (w, len), dequant);
        } else {
            ist_4x4_simd_into(simd, (kernel, stx), active, (wide, bound, transpose), (w, len), dequant);
        }
    });
    len
}

#[expect(clippy::inline_always, reason = "IST output clip inside SIMD scope")]
#[inline(always)]
fn clip<S: Simd>(simd: S, t: i32x8<S>, bound: i32) -> i32x8<S> {
    ((t + (1 << 6) + (t >> 31)) >> 7)
        .max(i32x8::splat(simd, -bound))
        .min(i32x8::splat(simd, bound - 1))
}

#[derive(Clone, Copy)]
enum IstRaster {
    SixRows,
    SixColumns,
    TaperedRows,
}

#[derive(Clone, Copy)]
pub(crate) struct IstKernel {
    layout: IstRaster,
    pairs: [[i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
}

const IST_8X8_STRIDE: usize = STX_TYPES - 1;
const IST_8X8_PLANE: usize = IST_SET_SIZE_8X8 * IST_8X8_STRIDE;

static IST_8X8_PACKED: std::sync::LazyLock<Box<[IstKernel]>> = std::sync::LazyLock::new(|| {
    const EMPTY: IstKernel = IstKernel {
        layout: IstRaster::TaperedRows,
        pairs: [[0i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
    };
    let mut kernels = vec![EMPTY; 2 * IST_8X8_PLANE].into_boxed_slice();
    for (i, dst) in kernels.iter_mut().enumerate() {
        let transpose = i / IST_8X8_PLANE;
        let set = i % IST_8X8_PLANE / IST_8X8_STRIDE;
        let kind = i % IST_8X8_STRIDE;
        let mut outputs = [0; IST_8X8_WIDTH];
        let mut mask = 0u64;
        for (col, out) in outputs.iter_mut().enumerate() {
            let mapped = usize::from(STX_SCAN_MAP_U8[set][kind][col]);
            assert!(mapped < STX_SCAN_ORDER_8X8.len());
            let pos = STX_SCAN_ORDER_8X8[mapped];
            let pos = if transpose == 0 {
                pos
            } else {
                (pos % 8) * 8 + pos / 8
            };
            *out = pos;
            mask |= 1u64 << pos;
        }
        dst.layout = if mask == 0x0000_ffff_ffff_ffff {
            IstRaster::SixRows
        } else if mask == 0x3f3f_3f3f_3f3f_3f3f {
            IstRaster::SixColumns
        } else {
            assert_eq!(mask, 0x030f_3f3f_7f7f_ffff);
            IstRaster::TaperedRows
        };
        for (col, &pos) in outputs.iter().enumerate() {
            let rank = (mask & ((1u64 << pos) - 1)).count_ones() as usize;
            for row in 0..IST_8X8_HEIGHT {
                let weight = IST_8X8_KERNEL[set][kind][row][col];
                dst.pairs[row / 2][2 * rank + row % 2] = i16::from(weight);
            }
        }
    }
    kernels
});

#[inline]
fn ist_8x8_packed(transpose: bool, set: usize, kind: usize) -> Option<&'static IstKernel> {
    if set >= IST_SET_SIZE_8X8 || kind >= IST_8X8_STRIDE {
        return None;
    }
    IST_8X8_PACKED.get(usize::from(transpose) * IST_8X8_PLANE + set * IST_8X8_STRIDE + kind)
}

#[inline]
fn raster_rows<S: Simd>(
    simd: S,
    layout: IstRaster,
    [sum0, sum1, sum2, sum3, sum4, sum5]: [i32x8<S>; 6],
) -> [i32x8<S>; 8] {
    splot_core::in_scope!(simd, {
        let zero = i32x8::splat(simd, 0);
        let mask6 = i32x8::load_array(simd, [-1, -1, -1, -1, -1, -1, 0, 0]);
        match layout {
            IstRaster::SixRows => [sum0, sum1, sum2, sum3, sum4, sum5, zero, zero],
            IstRaster::SixColumns => [
                sum0 & mask6,
                simd.slide_i32x8::<6>(sum0, sum1) & mask6,
                simd.slide_i32x8::<4>(sum1, sum2) & mask6,
                simd.slide_i32x8::<2>(sum2, sum3) & mask6,
                sum3 & mask6,
                simd.slide_i32x8::<6>(sum3, sum4) & mask6,
                simd.slide_i32x8::<4>(sum4, sum5) & mask6,
                simd.slide_i32x8::<2>(sum5, zero) & mask6,
            ],
            IstRaster::TaperedRows => {
                let mask7 = i32x8::load_array(simd, [-1, -1, -1, -1, -1, -1, -1, 0]);
                let mask4 = i32x8::load_array(simd, [-1, -1, -1, -1, 0, 0, 0, 0]);
                [
                    sum0,
                    sum1,
                    sum2 & mask7,
                    simd.slide_i32x8::<7>(sum2, sum3) & mask7,
                    simd.slide_i32x8::<6>(sum3, sum4) & mask6,
                    simd.slide_i32x8::<4>(sum4, sum5) & mask6,
                    simd.slide_i32x8::<2>(sum5, zero) & mask4,
                    simd.slide_i32x8::<6>(sum5, zero),
                ]
            }
        }
    })
}

type Ist4x4Pairs = [[i16; 2 * IST_4X4_WIDTH]; IST_4X4_HEIGHT / 2];

static IST_4X4_PAIRS: std::sync::LazyLock<Box<[Ist4x4Pairs]>> = std::sync::LazyLock::new(|| {
    let mut out =
        vec![[[0i16; 2 * IST_4X4_WIDTH]; IST_4X4_HEIGHT / 2]; IST_SET_SIZE_4X4 * IST_8X8_STRIDE]
            .into_boxed_slice();
    for (idx, dst) in out.iter_mut().enumerate() {
        let (set, kind) = (idx / IST_8X8_STRIDE, idx % IST_8X8_STRIDE);
        for row in 0..IST_4X4_HEIGHT {
            for col in 0..IST_4X4_WIDTH {
                dst[row / 2][2 * STX_SCAN_ORDER_4X4[col] + row % 2] =
                    i16::from(IST_4X4_KERNEL[set][kind][row][col]);
            }
        }
    }
    out
});

#[inline]
fn ist_4x4_pairs(set: usize, kind: usize) -> Option<&'static Ist4x4Pairs> {
    if set >= IST_SET_SIZE_4X4 || kind >= IST_8X8_STRIDE {
        return None;
    }
    IST_4X4_PAIRS.get(set * IST_8X8_STRIDE + kind)
}

#[inline]
fn accumulate_kernel_pairs<S: Simd, const W2: usize, const N: usize>(
    simd: S,
    pairs: &[[i16; W2]],
    coefs: &[i32],
    wide: bool,
    sums: &mut [i32x8<S>; N],
) {
    splot_core::in_scope!(simd, {
        let operand =
            |a: i32, b: i32| i32x8::splat(simd, (a & 0xffff) | (b << 16)).bitcast::<i16x16<S>>();
        #[cfg(target_arch = "aarch64")]
        if !wide {
            for (pass, out) in sums.chunks_mut(4).enumerate() {
                let mut acc = [i32x4::splat(simd, 0); 16];
                for (pair, &[a, b]) in pairs.iter().zip(coefs.as_chunks::<2>().0) {
                    if a | b == 0 {
                        continue;
                    }
                    let op = i16x8::splat(simd, a as i16).zip_low(i16x8::splat(simd, b as i16));
                    let chunks = pair.get(64 * pass..).unwrap_or_default().as_chunks::<8>().0;
                    for (chunk, acc) in chunks.iter().zip(acc.as_chunks_mut::<2>().0) {
                        let (low, high) = i16x8::from_slice(simd, chunk).widening_mul(op);
                        acc[0] += low;
                        acc[1] += high;
                    }
                }
                for (sum, [a, b, c, d]) in out.iter_mut().zip(acc.as_chunks::<4>().0) {
                    let pair_sums = |x: i32x4<S>, y| x.unzip_low(y) + x.unzip_high(y);
                    *sum = pair_sums(*a, *b).combine(pair_sums(*c, *d));
                }
            }
            return;
        }
        for (pair, &[a, b]) in pairs.iter().zip(coefs.as_chunks::<2>().0) {
            if a | b == 0 {
                continue;
            }
            let (high, low) = if wide {
                (operand(a >> 8, b >> 8), operand(a & 0xff, b & 0xff))
            } else {
                (operand(a, b), operand(0, 0))
            };
            for (chunk, sum) in pair.as_chunks::<16>().0.iter().zip(sums.iter_mut()) {
                let weights = i16x16::from_slice(simd, chunk);
                let mut term = high.pairwise_dot_product(weights);
                if wide {
                    term = (term << 8) + low.pairwise_dot_product(weights);
                }
                *sum += term;
            }
        }
    });
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn ist_pair_ops_v4<const WIDE: bool>(a: i32, b: i32) -> (__m512i, __m512i) {
    if WIDE {
        (
            _mm512_set1_epi32(((a >> 8) & 0xffff) | ((b >> 8) << 16)),
            _mm512_set1_epi32((a & 0xff) | ((b & 0xff) << 16)),
        )
    } else {
        (
            _mm512_set1_epi32((a & 0xffff) | (b << 16)),
            _mm512_setzero_si512(),
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn ist_madd_step_v4<const WIDE: bool>(
    acc: __m512i,
    weights: __m512i,
    hi: __m512i,
    lo: __m512i,
) -> __m512i {
    let term = _mm512_madd_epi16(hi, weights);
    if WIDE {
        _mm512_add_epi32(
            acc,
            _mm512_add_epi32(_mm512_slli_epi32::<8>(term), _mm512_madd_epi16(lo, weights)),
        )
    } else {
        _mm512_add_epi32(acc, term)
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clip_v4(t: __m512i, bound: i32) -> __m512i {
    let rounded = _mm512_srai_epi32::<7>(_mm512_add_epi32(
        _mm512_add_epi32(t, _mm512_set1_epi32(1 << 6)),
        _mm512_srai_epi32::<31>(t),
    ));
    _mm512_min_epi32(
        _mm512_max_epi32(rounded, _mm512_set1_epi32(-bound)),
        _mm512_set1_epi32(bound - 1),
    )
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn ist_accum_v4<const WIDE: bool, const N: usize, const W2: usize>(
    pairs: &[[i16; W2]],
    coefs: &[i32],
) -> [__m512i; N] {
    let mut sums = [_mm512_setzero_si512(); N];
    for (pair, &[a, b]) in pairs.iter().zip(coefs.as_chunks::<2>().0) {
        if a | b == 0 {
            continue;
        }
        let (hi, lo) = ist_pair_ops_v4::<WIDE>(a, b);
        let chunks = pair.as_chunks::<32>().0;
        for i in 0..N {
            sums[i] = ist_madd_step_v4::<WIDE>(
                sums[i],
                crate::avx512_v4::load_i16x32(&chunks[i]),
                hi,
                lo,
            );
        }
    }
    sums
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn ist_8x8_v4(
    kernel: Option<&IstKernel>,
    coefs: &[i32],
    wide: bool,
    bound: i32,
    (w, len): (usize, usize),
    dequant: &mut [i32],
) {
    const SIX_COL_01: [i32; 16] = [0, 1, 2, 3, 4, 5, 0, 0, 6, 7, 8, 9, 10, 11, 0, 0];
    const SIX_COL_23: [i32; 16] = [12, 13, 14, 15, 16, 17, 0, 0, 18, 19, 20, 21, 22, 23, 0, 0];
    const SIX_COL_45: [i32; 16] = [8, 9, 10, 11, 12, 13, 0, 0, 14, 15, 16, 17, 18, 19, 0, 0];
    const SIX_COL_67: [i32; 16] = [4, 5, 6, 7, 8, 9, 0, 0, 10, 11, 12, 13, 14, 15, 0, 0];
    const TAPER_23: [i32; 16] = [0, 1, 2, 3, 4, 5, 6, 0, 7, 8, 9, 10, 11, 12, 13, 0];
    const TAPER_45: [i32; 16] = [14, 15, 16, 17, 18, 19, 0, 0, 20, 21, 22, 23, 24, 25, 0, 0];
    const TAPER_67: [i32; 16] = [10, 11, 12, 13, 0, 0, 0, 0, 14, 15, 0, 0, 0, 0, 0, 0];

    let zero = _mm512_setzero_si512();
    let [r01, r23, r45, r67] = if let Some(kernel) = kernel {
        let [s0, s1, s2] = if wide {
            ist_accum_v4::<true, 3, _>(&kernel.pairs, coefs)
        } else {
            ist_accum_v4::<false, 3, _>(&kernel.pairs, coefs)
        };
        let (c0, c1, c2) = (clip_v4(s0, bound), clip_v4(s1, bound), clip_v4(s2, bound));
        let perm1 =
            |m, idx, a| _mm512_maskz_permutexvar_epi32(m, crate::avx512_v4::load_i32x16(idx), a);
        let perm2 = |m, a, idx, b| {
            _mm512_maskz_permutex2var_epi32(m, a, crate::avx512_v4::load_i32x16(idx), b)
        };
        match kernel.layout {
            IstRaster::SixRows => [c0, c1, c2, zero],
            IstRaster::SixColumns => [
                perm1(0x3F3F, &SIX_COL_01, c0),
                perm2(0x3F3F, c0, &SIX_COL_23, c1),
                perm2(0x3F3F, c1, &SIX_COL_45, c2),
                perm1(0x3F3F, &SIX_COL_67, c2),
            ],
            IstRaster::TaperedRows => [
                c0,
                perm1(0x7F7F, &TAPER_23, c1),
                perm2(0x3F3F, c1, &TAPER_45, c2),
                perm1(0x030F, &TAPER_67, c2),
            ],
        }
    } else {
        [zero; 4]
    };
    if let (8, Some(block)) = (w, dequant.first_chunk_mut::<64>()) {
        for (dst, v) in block
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip([r01, r23, r45, r67])
        {
            crate::avx512_v4::store_i32x16(dst, v);
        }
    } else {
        let rows = [
            _mm512_castsi512_si256(r01),
            _mm512_extracti32x8_epi32::<1>(r01),
            _mm512_castsi512_si256(r23),
            _mm512_extracti32x8_epi32::<1>(r23),
            _mm512_castsi512_si256(r45),
            _mm512_extracti32x8_epi32::<1>(r45),
            _mm512_castsi512_si256(r67),
            _mm512_extracti32x8_epi32::<1>(r67),
        ];
        for (dst, &t) in dequant[..len].chunks_mut(w).zip(&rows) {
            if let Some(row) = dst.first_chunk_mut::<8>() {
                crate::avx512_v4::store_i32x8(row, t);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn ist_4x4_v4(
    (kernel, stx): (usize, usize),
    coefs: &[i32],
    (wide, bound, transpose): (bool, i32, bool),
    (w, len): (usize, usize),
    dequant: &mut [i32],
) {
    const TRANSPOSE_4X4: [i32; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
    let sum = match ist_4x4_pairs(kernel, stx) {
        Some(pairs) if wide => ist_accum_v4::<true, 1, _>(pairs, coefs)[0],
        Some(pairs) => ist_accum_v4::<false, 1, _>(pairs, coefs)[0],
        None => _mm512_setzero_si512(),
    };
    let mut out = clip_v4(sum, bound);
    if transpose {
        out = _mm512_permutexvar_epi32(crate::avx512_v4::load_i32x16(&TRANSPOSE_4X4), out);
    }
    if let (4, Some(block)) = (w, dequant[..len].first_chunk_mut::<16>()) {
        crate::avx512_v4::store_i32x16(block, out);
    } else {
        let rows = [
            _mm512_castsi512_si128(out),
            _mm512_extracti32x4_epi32::<1>(out),
            _mm512_extracti32x4_epi32::<2>(out),
            _mm512_extracti32x4_epi32::<3>(out),
        ];
        for (dst, &src) in dequant[..len].chunks_mut(w).zip(&rows) {
            if let Some(dst) = dst.first_chunk_mut::<4>() {
                crate::avx512_v4::store_i32x4(dst, src);
            }
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn ist_8x8_sums_v4(
    pairs: &[[i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
    coefs: &[i32],
    wide: bool,
) -> [i32; IST_8X8_WIDTH] {
    let [s0, s1, s2] = if wide {
        ist_accum_v4::<true, 3, _>(pairs, coefs)
    } else {
        ist_accum_v4::<false, 3, _>(pairs, coefs)
    };
    let mut out = [0i32; IST_8X8_WIDTH];
    let chunks = out.as_chunks_mut::<16>().0;
    crate::avx512_v4::store_i32x16(&mut chunks[0], s0);
    crate::avx512_v4::store_i32x16(&mut chunks[1], s1);
    crate::avx512_v4::store_i32x16(&mut chunks[2], s2);
    out
}

const fn is_valid_side(side: usize) -> bool {
    matches!(side, 4 | 8 | 16 | 32)
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "secondary_transform_wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
#[path = "secondary_transform_reference_tests.rs"]
mod reference;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    use crate::coefficient_scan::coefficient_scan_order;

    fn mk(
        w: usize,
        h: usize,
        n: usize,
        kernel: usize,
        sec_tx_type: usize,
        transpose: bool,
    ) -> SecondaryInverseTransform {
        SecondaryInverseTransform {
            w,
            h,
            n,
            kernel,
            sec_tx_type,
            primary_scan_class: TransformClass::TwoD,
            transpose,
            bit_depth: BitDepth::Eight,
        }
    }
    fn run_ist(dequant: &mut [i32], p: &SecondaryInverseTransform) -> Result<()> {
        secondary_inverse_transform_with(crate::test_backend(), dequant, p)
    }
    fn check_ref<const N: usize>(base: [i32; N], p: &SecondaryInverseTransform) {
        use splot_core::simd::{SimdPolicy, resolve_backend};
        let bound = 1i32 << (u32::from(p.bit_depth.bits()) + 7);
        let mut scan = [0u16; N];
        coefficient_scan_order(p.w, p.h, p.primary_scan_class, &mut scan).unwrap();
        let coefs: Vec<_> = scan[..p.n]
            .iter()
            .map(|&pos| base[pos as usize].clamp(-bound, bound - 1))
            .collect();
        let mut exp = [0; N];
        reference::inverse(p, &coefs, &mut exp);
        for backend in core::iter::once(crate::test_backend())
            .chain(resolve_backend(SimdPolicy::Sse2))
            .chain(resolve_backend(SimdPolicy::Avx512))
        {
            let mut got = base;
            secondary_inverse_transform_with(backend, &mut got, p).unwrap();
            assert_eq!(got, exp);
        }
    }

    #[test]
    fn secondary_transform_matches_reference_extremes_and_backends() {
        let mut dc = [0i32; 16];
        dc[0] = 128;
        run_ist(&mut dc, &mk(4, 4, IST_4X4_HEIGHT, 0, 1, false)).unwrap();
        assert_eq!((dc[0], dc[1], dc[4]), (102, -45, -53));
        let b16: [i32; 16] = core::array::from_fn(|idx| (idx as i32) * 5 - 30);
        let p_plain = mk(4, 4, IST_4X4_HEIGHT, 1, 1, false);
        for prm in [
            p_plain,
            mk(4, 4, IST_4X4_HEIGHT, 1, 1, true),
            SecondaryInverseTransform {
                primary_scan_class: TransformClass::Horizontal,
                ..p_plain
            },
        ] {
            check_ref(b16, &prm);
        }
        let mut st = 0x9e37_79b9_7f4a_7c15u64;
        for (bd, range) in [(BitDepth::Eight, 8), (BitDepth::Ten, 6)] {
            let bound = 1i32 << (u32::from(bd.bits()) + 7);
            for kernel in [0, 5, 10] {
                for sec in 1..STX_TYPES {
                    for tr in [false, true] {
                        for pat in 0..6u8 {
                            let base: [i32; 64] = core::array::from_fn(|idx| match pat {
                                0 => 0,
                                1 => bound - 1,
                                2 => {
                                    if idx & 1 == 0 {
                                        -bound
                                    } else {
                                        bound - 1
                                    }
                                }
                                3 => [i32::MIN, i32::MAX][idx % 2],
                                4 => [-32769, -32768, 32767, 32768][idx % 4],
                                _ => {
                                    (((crate::lcg_next(&mut st) >> 7) as i32) - (1 << 23)) >> range
                                }
                            });
                            if pat == 5 {
                                assert!(base.iter().any(|&v| v > 0) && base.iter().any(|&v| v < 0));
                            }
                            for cnt in [1, 7, 8, 9, 15, 16, 17, 20, 31, IST_8X8_HEIGHT] {
                                check_ref(
                                    base,
                                    &SecondaryInverseTransform {
                                        bit_depth: bd,
                                        ..mk(8, 8, cnt, kernel, sec, tr)
                                    },
                                );
                            }
                        }
                    }
                }
                let small: [i32; 16] = core::array::from_fn(|idx| match idx % 4 {
                    0 => 0,
                    1 => bound - 1,
                    2 => -bound,
                    _ => (((crate::lcg_next(&mut st) >> 7) as i32) - (1 << 23)) >> range,
                });
                let rect32: [i32; 32] = core::array::from_fn(|idx| {
                    [-32769, -32768, 32767, 32768, i32::MIN, i32::MAX][idx % 6]
                });
                for tr in [false, true] {
                    let sec = 1 + kernel % 3;
                    check_ref(
                        small,
                        &SecondaryInverseTransform {
                            bit_depth: bd,
                            ..mk(4, 4, IST_4X4_HEIGHT, kernel, sec, tr)
                        },
                    );
                    for (bw, bh) in [(4, 8), (8, 4)] {
                        check_ref(
                            rect32,
                            &SecondaryInverseTransform {
                                bit_depth: bd,
                                ..mk(bw, bh, IST_4X4_HEIGHT, kernel, sec, tr)
                            },
                        );
                    }
                    check_ref(
                        core::array::from_fn::<_, 128, _>(|i| rect32[i % 32]),
                        &SecondaryInverseTransform {
                            bit_depth: bd,
                            ..mk(16, 8, IST_8X8_HEIGHT, kernel, sec, tr)
                        },
                    );
                }
            }
        }
        for (bw, bh, cnt, krn) in [(4, 4, IST_4X4_HEIGHT, 13), (32, 32, IST_8X8_HEIGHT, 0)] {
            run_ist(&mut vec![i32::MAX; bw * bh], &mk(bw, bh, cnt, krn, 3, true)).unwrap();
            run_ist(
                &mut vec![i32::MIN; bw * bh],
                &mk(bw, bh, cnt, krn, 3, false),
            )
            .unwrap();
        }
        assert!(matches!(
            run_ist(&mut [0; 9], &mk(3, 3, 8, 0, 1, false)),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            run_ist(&mut [0; 15], &mk(4, 4, 8, 0, 1, false)),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        let mut blk = [0i32; 16];
        for bad in [
            mk(4, 4, 9, 0, 1, false),
            mk(4, 4, 8, 0, 0, false),
            mk(4, 4, 8, 14, 1, false),
        ] {
            assert!(matches!(
                run_ist(&mut blk, &bad),
                Err(ReconError::InvalidParameter { .. })
            ));
        }
        assert_eq!(blk, [0; 16]);
        let auto = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let backends = [auto.without_avx512(), auto];
        for (bw, bh, cnt, krn, tr) in [
            (4, 4, 8, 0, false),
            (8, 8, 24, 3, true),
            (16, 8, 32, 5, false),
        ] {
            let par = mk(bw, bh, cnt, krn, 2, tr);
            let init: Vec<i32> = (0..bw * bh).map(|idx| (idx as i32 * 53) - 310).collect();
            let quant: Vec<i32> = (0..(bw * bh).min(36))
                .map(|idx| (idx as i32 * 19) - 100)
                .collect();
            let (coded, qz) = ((bw * bh).min(bw * 2), (96, 144, 2));
            let res = backends.map(|be| {
                let (mut full, mut pref, mut qout, mut r8) =
                    (init.clone(), init.clone(), vec![0; bw * bh], [0; 64]);
                secondary_inverse_transform_with(be, &mut full, &par).unwrap();
                let pl =
                    secondary_inverse_transform_prefix_with(be, &mut pref, coded, &par).unwrap();
                let ql = secondary_inverse_transform_quant_with(
                    be,
                    SecondaryQuant::Raster(&quant),
                    qz,
                    &par,
                    SecondaryOutput::Full(&mut qout),
                )
                .unwrap();
                let rl = if bw >= 16 {
                    secondary_inverse_transform_quant_with(
                        be,
                        SecondaryQuant::Raster(&quant),
                        qz,
                        &par,
                        SecondaryOutput::Rows8(&mut r8),
                    )
                    .unwrap()
                } else {
                    0
                };
                (full, pl, pref, ql, qout, rl, r8)
            });
            assert_eq!(res[0], res[1]);
            assert!(matches!(
                secondary_inverse_transform_quant_with(
                    backends[1],
                    SecondaryQuant::Raster(&quant),
                    (96, 144, 3),
                    &par,
                    SecondaryOutput::Full(&mut vec![0; bw * bh])
                ),
                Err(ReconError::InvalidParameter { .. })
            ));
        }
    }
}

#[cfg(test)]
#[path = "secondary_transform_small_tests.rs"]
mod small_kernel_tests;
