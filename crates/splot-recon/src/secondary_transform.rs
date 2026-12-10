// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.3 secondary (inverse) transform process.

use fearless_simd::{Bytes as _, Simd, SimdBase as _, SimdIntWiden as _, i16x16, i32x8, u32x8};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{SimdCombine as _, i16x8, i32x4};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{i16x32, i32x16};

use splot_core::simd::SimdBackend;
use splot_tables::tables::secondary_transform::{IST_4X4_KERNEL, IST_8X8_KERNEL, STX_SCAN_MAP};

use crate::coefficient_scan::TransformClass;
use crate::{BitDepth, KernelSelection, ReconError, Result};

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

/// The § 7.15.3 geometry of one secondary transform, shared by the inverse and an encoder's forward transform: the row-major block positions of the `n` inputs (the first `n` of the primary scan), the block position of each of the `width` outputs, and the `n` kernel rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecondaryTransformLayout {
    /// § 7.15.3 `n`.
    pub n: usize,
    /// Block positions of the `n` inputs.
    pub inputs: [u16; IST_8X8_HEIGHT],
    /// Kernel width: `IST_4X4_WIDTH` or `IST_8X8_WIDTH`.
    pub width: usize,
    /// Block position of each of the `width` outputs.
    pub outputs: [u16; IST_8X8_WIDTH],
    /// The `n` kernel rows of `width` weights each, row-major.
    pub kernel: &'static [i8],
    /// The `Clip3` bound `1 << (BitDepth + 7)`.
    pub bound: i32,
}

/// The § 7.15.3 layout of `params`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn secondary_transform_layout(
    params: &SecondaryInverseTransform,
) -> Result<SecondaryTransformLayout> {
    let SecondaryInverseTransform {
        w,
        h,
        n,
        kernel,
        sec_tx_type,
        transpose,
        ..
    } = *params;
    let (scan, bound) = validated(params, w.wrapping_mul(h), 0)?;
    let large = w >= 8 && h >= 8;
    let width = if large { IST_8X8_WIDTH } else { IST_4X4_WIDTH };
    let invalid = || ReconError::InvalidParameter {
        context: "SecondaryTransformInvalidParams",
    };
    let stx = sec_tx_type - 1;
    let mut inputs = [0u16; IST_8X8_HEIGHT];
    for (slot, &pos) in inputs[..n].iter_mut().zip(scan.iter()) {
        *slot = pos;
    }
    let (scan_bwl, scan_w) = if large {
        (3u32, 8usize)
    } else {
        (2u32, 4usize)
    };
    let mut outputs = [0u16; IST_8X8_WIDTH];
    for (i, slot) in outputs[..width].iter_mut().enumerate() {
        let pos = if large {
            let mapped = usize::try_from(STX_SCAN_MAP[kernel][stx][i]).map_err(|_| invalid())?;
            STX_SCAN_ORDER_8X8[mapped]
        } else {
            STX_SCAN_ORDER_4X4[i]
        };
        let (x, y) = (pos & (scan_w - 1), pos >> scan_bwl);
        let index = if transpose { x * w + y } else { y * w + x };
        *slot = u16::try_from(index).map_err(|_| invalid())?;
    }
    let kernel = if large {
        &IST_8X8_KERNEL[kernel][stx].as_flattened()[..n * width]
    } else {
        &IST_4X4_KERNEL[kernel][stx].as_flattened()[..n * width]
    };
    Ok(SecondaryTransformLayout {
        n,
        inputs,
        width,
        outputs,
        kernel,
        bound,
    })
}

#[cfg(test)]
pub(crate) fn secondary_inverse_transform(
    dequant: &mut [i32],
    params: &SecondaryInverseTransform,
) -> Result<()> {
    secondary_inverse_transform_with(
        crate::test_backend(),
        KernelSelection::default(),
        dequant,
        params,
    )
}

/// Applies the AV2 § 7.15.3 secondary inverse transform to `dequant` using caller-selected `backend` and the wider kernels of `kernels`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn secondary_inverse_transform_with(
    backend: SimdBackend,
    kernels: KernelSelection,
    dequant: &mut [i32],
    params: &SecondaryInverseTransform,
) -> Result<()> {
    let coded = dequant.len();
    secondary_inverse_transform_prefix_with(backend, kernels, dequant, coded, params).map(|_| ())
}

#[inline]
pub(crate) fn secondary_inverse_transform_prefix_with(
    backend: SimdBackend,
    kernels: KernelSelection,
    dequant: &mut [i32],
    coded: usize,
    params: &SecondaryInverseTransform,
) -> Result<usize> {
    let (scan, bound) = validated(params, dequant.len(), coded)?;
    let mut coefs = [0i32; IST_8X8_HEIGHT];
    for (slot, &pos) in coefs[..params.n].iter_mut().zip(scan) {
        if let Some(&coeff) = dequant[..coded].get(usize::from(pos)) {
            *slot = coeff.clamp(-bound, bound - 1);
        }
    }
    Ok(transform_into_with(
        backend,
        kernels,
        &coefs,
        params,
        dequant,
        coded,
        |_| {},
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
    kernels: KernelSelection,
    quant: SecondaryQuant<'_>,
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    dequant: SecondaryOutput<'_>,
) -> Result<usize> {
    secondary_quant_observed(backend, kernels, quant, quantizers, params, dequant, |_| {})
}

#[inline]
pub(crate) fn secondary_quant_observed(
    backend: SimdBackend,
    kernels: KernelSelection,
    quant: SecondaryQuant<'_>,
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    dequant: SecondaryOutput<'_>,
    observe: impl FnMut(&'static str),
) -> Result<usize> {
    let (len, output_params, dst) = match dequant {
        SecondaryOutput::Full(dst) => (dst.len(), *params, dst),
        SecondaryOutput::Rows8(rows) => {
            if params.w < 16 {
                return Err(ReconError::InvalidParameter {
                    context: "SecondaryTransformInvalidShape",
                });
            }
            (
                params.w.wrapping_mul(params.h),
                SecondaryInverseTransform { w: 8, ..*params },
                rows.as_mut_slice(),
            )
        }
    };
    let coefs = dequantized_inputs_with(backend, quant, quantizers, params, len)?;
    Ok(transform_into_with(
        backend,
        kernels,
        &coefs,
        &output_params,
        dst,
        0,
        observe,
    ))
}

/// Applies flat dequantization and the secondary inverse transform to a primary-scan prefix.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn secondary_inverse_transform_scan_with(
    backend: SimdBackend,
    kernels: KernelSelection,
    quant: &[i32],
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    out: &mut [i32],
) -> Result<usize> {
    secondary_inverse_transform_quant_with(
        backend,
        kernels,
        SecondaryQuant::Scan(quant),
        quantizers,
        params,
        SecondaryOutput::Full(out),
    )
}

#[cfg(feature = "test-oracle")]
#[doc(hidden)]
/// Applies the scan transform and reports the executed sum route.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn secondary_scan_route(
    backend: SimdBackend,
    kernels: KernelSelection,
    quant: &[i32],
    quantizers: (u32, u32, u32),
    params: &SecondaryInverseTransform,
    dst: &mut [i32],
) -> Result<&'static str> {
    let mut route = "unknown";
    secondary_quant_observed(
        backend,
        kernels,
        SecondaryQuant::Scan(quant),
        quantizers,
        params,
        SecondaryOutput::Full(dst),
        |id| route = id,
    )?;
    Ok(route)
}

#[inline]
fn dequant_ist_pow2<S: Simd>(
    simd: S,
    coefs: &mut [i32; IST_8X8_HEIGHT],
    n: usize,
    (dc_quant, ac_quant, shift): (u32, u32, u32),
    bound: i32,
) {
    let used = n.div_ceil(8);
    for (k, chunk) in coefs
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .take(used)
        .enumerate()
    {
        let first = if k == 0 { dc_quant } else { ac_quant };
        let q2 = u32x8::load_array(
            simd,
            [
                first, ac_quant, ac_quant, ac_quant, ac_quant, ac_quant, ac_quant, ac_quant,
            ],
        );
        crate::dequant_process::dequant_lanes(
            simd,
            i32x8::from_slice(simd, chunk),
            q2,
            shift,
            bound,
        )
        .store_slice(chunk);
    }
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn ist_8x8_simd<S: Simd>(
    simd: S,
    kernels: KernelSelection,
    kernel: Option<&IstKernel>,
    coefs: &[i32],
    wide: bool,
    bound: i32,
    (w, len): (usize, usize),
    (dequant, mut observe): (&mut [i32], impl FnMut(&'static str)),
) {
    let zero = i32x8::splat(simd, 0);
    let mut sums = [zero; 6];
    let rows = if let Some(kernel) = kernel {
        #[cfg(target_arch = "x86_64")]
        if let Some(wide_kernels) = kernels.wide() {
            observe(if wide {
                "large-avx512-wide"
            } else {
                "large-avx512-packed"
            });
            let lanes = (wide_kernels.ist_8x8_sums)(&kernel.pairs, coefs, wide);
            for (sum, lanes) in sums.iter_mut().zip(lanes.as_chunks::<8>().0) {
                *sum = i32x8::from_slice(simd, lanes);
            }
        } else {
            observe(if wide {
                "large-shared-wide"
            } else {
                "large-shared-packed"
            });
            accumulate_kernel_pairs(simd, &kernel.pairs, coefs, wide, &mut sums);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = kernels;
            observe(if wide {
                "large-shared-wide"
            } else {
                "large-shared-packed"
            });
            accumulate_kernel_pairs(simd, &kernel.pairs, coefs, wide, &mut sums);
        }
        raster_rows(simd, kernel.layout, sums.map(|s| clip(simd, s, bound)))
    } else {
        [zero; 8]
    };
    if let (8, Some(block)) = (w, dequant.first_chunk_mut::<64>()) {
        for (row, &t) in block.as_chunks_mut::<8>().0.iter_mut().zip(&rows) {
            t.store_array(row);
        }
    } else {
        for (r, &t) in rows.iter().enumerate() {
            if let Some(row) = dequant
                .get_mut(r * w..len)
                .and_then(<[i32]>::first_chunk_mut::<8>)
            {
                t.store_array(row);
            }
        }
    }
}

#[inline]
fn ist_4x4_simd<S: Simd>(
    simd: S,
    kernel: usize,
    stx: usize,
    coefs: &[i32],
    wide: bool,
    bound: i32,
) -> [i32; IST_4X4_WIDTH] {
    let mut sums = [i32x8::splat(simd, 0); IST_4X4_WIDTH / 8];
    if let Some(pairs) = IST_4X4_PAIRS.get(kernel).and_then(|set| set.get(stx)) {
        accumulate_kernel_pairs(simd, pairs, coefs, wide, &mut sums);
    }
    let mut clipped = [0i32; IST_4X4_WIDTH];
    for (&t, out) in sums.iter().zip(clipped.as_chunks_mut::<8>().0) {
        clip(simd, t, bound).store_slice(out);
    }
    clipped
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
        SecondaryQuant::Raster(values) => {
            for (slot, &pos) in coefs[..params.n].iter_mut().zip(scan) {
                *slot = values.get(usize::from(pos)).copied().unwrap_or(0);
            }
        }
        SecondaryQuant::Scan(values) => {
            let dst = coefs[..params.n].get_mut(..values.len()).ok_or(
                ReconError::BufferLengthMismatch {
                    expected: 0,
                    actual: 0,
                },
            )?;
            dst.copy_from_slice(values); // splot-copy-ok: scan-ordered inputs go directly into the dequantization lanes.
        }
    }
    if dq_denom.is_power_of_two() && scan.first() == Some(&0) {
        let shift = dq_denom.trailing_zeros();
        splot_core::with_simd!(backend, simd => {
            dequant_ist_pow2(simd, &mut coefs, params.n, (dc_quant, ac_quant, shift), bound);
        });
    } else {
        for (slot, &pos) in coefs[..params.n].iter_mut().zip(scan) {
            let q2 = if pos == 0 { dc_quant } else { ac_quant };
            *slot = crate::dequant_coefficient(*slot, q2, dq_denom, params.bit_depth);
        }
    }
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
        return Err(ReconError::InvalidParameter {
            context: "SecondaryTransformInvalidShape",
        });
    }
    let (set_size, kernel_height) = if w >= 8 && h >= 8 {
        (IST_SET_SIZE_8X8, IST_8X8_HEIGHT)
    } else {
        (IST_SET_SIZE_4X4, IST_4X4_HEIGHT)
    };
    if n == 0 || n > kernel_height || kernel >= set_size || !(1..STX_TYPES).contains(&sec_tx_type) {
        return Err(ReconError::InvalidParameter {
            context: "SecondaryTransformInvalidParams",
        });
    }
    let scan = crate::coefficient_scan_slice(w, h, primary_scan_class)?;
    if len != w * h || coded > len {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    Ok((scan, 1i32 << (u32::from(bit_depth.bits()) + 7)))
}

fn transform_into_with(
    backend: SimdBackend,
    kernels: KernelSelection,
    coefs: &[i32; IST_8X8_HEIGHT],
    params: &SecondaryInverseTransform,
    dequant: &mut [i32],
    coded: usize,
    mut observe: impl FnMut(&'static str),
) -> usize {
    let SecondaryInverseTransform {
        w,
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
    let wide = bound > 1 << 15
        && coefs
            .iter()
            .fold(0u32, |bits, &coef| bits | coef.wrapping_add(1 << 15) as u32)
            > u32::from(u16::MAX);
    let coefs = coefs.get(..n.div_ceil(2) * 2).unwrap_or(&coefs[..]);
    let stx = sec_tx_type - 1;
    if large {
        let kernel = IST_8X8_PACKED
            .get(usize::from(transpose))
            .and_then(|sets| sets.get(kernel))
            .and_then(|set| set.get(stx));
        splot_core::with_simd!(backend, simd => {
            ist_8x8_simd(simd, kernels, kernel, coefs, wide, bound, (w, len), (dequant, observe));
        });
        return len;
    }
    observe(if wide {
        "small-shared-wide"
    } else {
        "small-shared-packed"
    });
    let clipped = splot_core::with_simd!(backend, simd => {
        ist_4x4_simd(simd, kernel, stx, coefs, wide, bound)
    });
    let rows = clipped.as_chunks::<4>().0;
    for (y, (dst, &src)) in dequant[..len].chunks_mut(w).zip(rows).enumerate() {
        if let Some(dst) = dst.first_chunk_mut::<4>() {
            *dst = if transpose {
                [rows[0][y], rows[1][y], rows[2][y], rows[3][y]]
            } else {
                src
            };
        }
    }
    len
}

#[inline]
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
struct IstKernel {
    layout: IstRaster,
    pairs: [[i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
}

static IST_8X8_PACKED: [[[IstKernel; STX_TYPES - 1]; IST_SET_SIZE_8X8]; 2] = {
    const EMPTY: IstKernel = IstKernel {
        layout: IstRaster::TaperedRows,
        pairs: [[0i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
    };
    let mut kernels = [[[EMPTY; STX_TYPES - 1]; IST_SET_SIZE_8X8]; 2];
    let mut i = 0;
    while i < 2 * IST_SET_SIZE_8X8 * (STX_TYPES - 1) {
        let count = IST_SET_SIZE_8X8 * (STX_TYPES - 1);
        let transpose = i / count;
        let set = i % count / (STX_TYPES - 1);
        let kind = i % (STX_TYPES - 1);
        let mut outputs = [0; IST_8X8_WIDTH];
        let mut mask = 0;
        let mut col = 0;
        while col < outputs.len() {
            let mapped = STX_SCAN_MAP[set][kind][col];
            assert!(mapped >= 0 && (mapped as usize) < STX_SCAN_ORDER_8X8.len());
            let pos = STX_SCAN_ORDER_8X8[mapped as usize];
            let pos = if transpose == 0 {
                pos
            } else {
                (pos % 8) * 8 + pos / 8
            };
            outputs[col] = pos;
            mask |= 1u64 << pos;
            col += 1;
        }
        let layout = if mask == 0x0000_ffff_ffff_ffff {
            IstRaster::SixRows
        } else if mask == 0x3f3f_3f3f_3f3f_3f3f {
            IstRaster::SixColumns
        } else {
            assert!(mask == 0x030f_3f3f_7f7f_ffff);
            IstRaster::TaperedRows
        };
        kernels[transpose][set][kind].layout = layout;
        col = 0;
        while col < outputs.len() {
            let rank = (mask & ((1u64 << outputs[col]) - 1)).count_ones() as usize;
            let mut row = 0;
            while row < IST_8X8_HEIGHT {
                let weight = IST_8X8_KERNEL[set][kind][row][col];
                kernels[transpose][set][kind].pairs[row / 2][2 * rank + row % 2] = weight as i16;
                row += 1;
            }
            col += 1;
        }
        i += 1;
    }
    kernels
};

fn raster_rows<S: Simd>(
    simd: S,
    layout: IstRaster,
    [sum0, sum1, sum2, sum3, sum4, sum5]: [i32x8<S>; 6],
) -> [i32x8<S>; 8] {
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
}

static IST_4X4_PAIRS: [[[[i16; 2 * IST_4X4_WIDTH]; IST_4X4_HEIGHT / 2]; STX_TYPES - 1];
    IST_SET_SIZE_4X4] = pair_kernels(&IST_4X4_KERNEL, &STX_SCAN_ORDER_4X4);

const fn pair_kernels<
    const W: usize,
    const H: usize,
    const T: usize,
    const S: usize,
    const W2: usize,
    const H2: usize,
>(
    kernels: &[[[[i8; W]; H]; T]; S],
    raster_positions: &[usize; W],
) -> [[[[i16; W2]; H2]; T]; S] {
    assert!(W2 == 2 * W && 2 * H2 == H);
    let mut out = [[[[0i16; W2]; H2]; T]; S];
    let mut index = 0;
    while index < S * T * H * W {
        let (set, rest) = (index / (T * H * W), index % (T * H * W));
        let (kind, rest) = (rest / (H * W), rest % (H * W));
        let (row, col) = (rest / W, rest % W);
        let weight = kernels[set][kind][row][col];
        out[set][kind][row / 2][2 * raster_positions[col] + row % 2] = weight as i16;
        index += 1;
    }
    out
}

#[inline]
fn accumulate_kernel_pairs<S: Simd, const W2: usize, const N: usize>(
    simd: S,
    pairs: &[[i16; W2]],
    coefs: &[i32],
    wide: bool,
    sums: &mut [i32x8<S>; N],
) {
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
}

#[cfg(target_arch = "x86_64")]
#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn ist_8x8_sums_wide<S: Simd>(
    simd: S,
    pairs: &[[i16; 2 * IST_8X8_WIDTH]; IST_8X8_HEIGHT / 2],
    coefs: &[i32],
    wide: bool,
) -> [i32; IST_8X8_WIDTH] {
    let operand =
        |a: i32, b: i32| i32x16::splat(simd, (a & 0xffff) | (b << 16)).bitcast::<i16x32<S>>();
    let mut sums = [i32x16::splat(simd, 0); IST_8X8_WIDTH / 16];
    for (pair, &[a, b]) in pairs.iter().zip(coefs.as_chunks::<2>().0) {
        if a | b == 0 {
            continue;
        }
        let (high, low) = if wide {
            (operand(a >> 8, b >> 8), operand(a & 0xff, b & 0xff))
        } else {
            (operand(a, b), operand(0, 0))
        };
        for (chunk, sum) in pair.as_chunks::<32>().0.iter().zip(sums.iter_mut()) {
            let weights = i16x32::load_array_ref(simd, chunk);
            let mut term = high.pairwise_dot_product(weights);
            if wide {
                term = (term << 8) + low.pairwise_dot_product(weights);
            }
            *sum += term;
        }
    }
    let mut out = [0i32; IST_8X8_WIDTH];
    for (sum, out) in sums.iter().zip(out.as_chunks_mut::<16>().0) {
        sum.store_array(out);
    }
    out
}

const fn is_valid_side(side: usize) -> bool {
    matches!(side, 4 | 8 | 16 | 32)
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "secondary_transform_wide_tests.rs"]
mod wide_tests;

#[cfg(any(test, feature = "test-oracle"))]
#[doc(hidden)]
/// Computes the secondary transform with scalar sums and the original tables.
///
/// # Errors
/// Returns an error if the scan rejects the shape.
///
/// # Panics
/// Panics if the fixture does not supply valid parameters and a full block.
#[expect(clippy::many_single_char_names)]
pub fn reference_secondary_transform(
    dequant: &mut [i32],
    p: &SecondaryInverseTransform,
) -> Result<()> {
    let large = p.w >= 8 && p.h >= 8;
    let (kw, sbwl, sw) = if large {
        (IST_8X8_WIDTH, 3u32, 8usize)
    } else {
        (IST_4X4_WIDTH, 2u32, 4usize)
    };
    let scan = crate::coefficient_scan::coefficient_scan_slice(p.w, p.h, p.primary_scan_class)?;
    let coefs: Vec<i64> = scan[..p.n]
        .iter()
        .map(|&pos| i64::from(dequant[pos as usize]))
        .collect();
    dequant.fill(0);
    let (stx, bound) = (
        p.sec_tx_type - 1,
        1i64 << (u32::from(p.bit_depth.bits()) + 7),
    );
    for i in 0..kw {
        let t: i64 = coefs
            .iter()
            .enumerate()
            .map(|(j, &c)| {
                c * i64::from(if large {
                    IST_8X8_KERNEL[p.kernel][stx][j][i]
                } else {
                    IST_4X4_KERNEL[p.kernel][stx][j][i]
                })
            })
            .sum();
        let mag = (t.unsigned_abs() + 64) >> 7;
        let v = (if t < 0 { -(mag as i64) } else { mag as i64 }).clamp(-bound, bound - 1) as i32;
        let pos = if large {
            STX_SCAN_ORDER_8X8[STX_SCAN_MAP[p.kernel][stx][i] as usize]
        } else {
            STX_SCAN_ORDER_4X4[i]
        };
        let (x, y) = (pos & (sw - 1), pos >> sbwl);
        dequant[if p.transpose {
            x * p.w + y
        } else {
            y * p.w + x
        }] = v;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn check_ref<const N: usize>(base: [i32; N], p: &SecondaryInverseTransform) {
        let (mut got, mut exp) = (base, base);
        secondary_inverse_transform(&mut got, p).unwrap();
        reference_secondary_transform(&mut exp, p).unwrap();
        assert_eq!(got, exp);
    }

    #[test]
    fn secondary_transform_matches_reference_extremes_and_backends() {
        let mut dc = [0i32; 16];
        dc[0] = 128;
        secondary_inverse_transform(&mut dc, &mk(4, 4, IST_4X4_HEIGHT, 0, 1, false)).unwrap();
        assert_eq!((dc[0], dc[1], dc[4]), (102, -45, -53));
        let mut clr = [0i32; 16];
        clr[15] = 4096;
        secondary_inverse_transform(&mut clr, &mk(4, 4, IST_4X4_HEIGHT, 0, 1, false)).unwrap();
        assert_eq!(clr[15], 0);

        let b16: [i32; 16] = core::array::from_fn(|i| (i as i32) * 5 - 30);
        let (p_plain, p_tr) = (
            mk(4, 4, IST_4X4_HEIGHT, 1, 1, false),
            mk(4, 4, IST_4X4_HEIGHT, 1, 1, true),
        );
        check_ref(b16, &p_plain);
        check_ref(b16, &p_tr);
        let (mut r0, mut r1) = (b16, b16);
        secondary_inverse_transform(&mut r0, &p_plain).unwrap();
        secondary_inverse_transform(&mut r1, &p_tr).unwrap();
        assert_ne!(r0, r1);
        let p_horiz = SecondaryInverseTransform {
            primary_scan_class: TransformClass::Horizontal,
            ..p_plain
        };
        check_ref(b16, &p_horiz);
        let mut r2 = b16;
        secondary_inverse_transform(&mut r2, &p_horiz).unwrap();
        assert_ne!(r0, r2);

        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as i32 - (1 << 23)
        };
        for (bd, range) in [(BitDepth::Eight, 8), (BitDepth::Ten, 6)] {
            for kernel in 0..IST_SET_SIZE_8X8 {
                for sec in 1..STX_TYPES {
                    for transpose in [false, true] {
                        for shift in [range, range + 3] {
                            let base: [i32; 64] = core::array::from_fn(|_| next() >> shift);
                            for n in [IST_8X8_HEIGHT, 20, 7] {
                                check_ref(
                                    base,
                                    &SecondaryInverseTransform {
                                        bit_depth: bd,
                                        ..mk(8, 8, n, kernel, sec, transpose)
                                    },
                                );
                            }
                        }
                    }
                }
            }
            for (kernel, sec) in [(0, 1), (5, 2), (10, 3)] {
                let small: [i32; 16] = core::array::from_fn(|_| next() >> (range + (next() & 3)));
                check_ref(
                    small,
                    &SecondaryInverseTransform {
                        bit_depth: bd,
                        ..mk(4, 4, IST_4X4_HEIGHT, kernel, sec, true)
                    },
                );
            }
        }
        for (w, h, n, k) in [
            (4usize, 4usize, IST_4X4_HEIGHT, 13usize),
            (32, 32, IST_8X8_HEIGHT, 0),
        ] {
            secondary_inverse_transform(&mut vec![i32::MAX; w * h], &mk(w, h, n, k, 3, true))
                .unwrap();
            secondary_inverse_transform(&mut vec![i32::MIN; w * h], &mk(w, h, n, k, 3, false))
                .unwrap();
        }
        assert!(matches!(
            secondary_inverse_transform(&mut [0; 9], &mk(3, 3, 8, 0, 1, false)),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            secondary_inverse_transform(&mut [0; 15], &mk(4, 4, 8, 0, 1, false)),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        let mut blk = [0i32; 16];
        for bad in [
            mk(4, 4, 9, 0, 1, false),
            mk(4, 4, 8, 0, 0, false),
            mk(4, 4, 8, 14, 1, false),
        ] {
            assert!(matches!(
                secondary_inverse_transform(&mut blk, &bad),
                Err(ReconError::InvalidParameter { .. })
            ));
        }
        assert_eq!(blk, [0; 16]);

        let resolved =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let (backend, kernels) = (resolved.backend(), KernelSelection::of(resolved));
        for (w, h, n, k, tr) in [
            (4usize, 4usize, 8usize, 0usize, false),
            (8, 8, 24, 3, true),
            (16, 8, 32, 5, false),
        ] {
            let p = mk(w, h, n, k, 2, tr);
            let init: Vec<i32> = (0..w * h).map(|i| (i as i32 * 53) - 310).collect();
            let quant: Vec<i32> = (0..(w * h).min(36))
                .map(|i| (i as i32 * 19) - 100)
                .collect();
            let (coded, qz) = ((w * h).min(w * 2), (96, 144, 2));
            let (mut cf, mut tf, mut cp, mut tp, mut cq, mut tq, mut cr, mut tr8) = (
                init.clone(),
                init.clone(),
                init.clone(),
                init.clone(),
                vec![0; w * h],
                vec![0; w * h],
                [0; 64],
                [0; 64],
            );
            secondary_inverse_transform(&mut cf, &p).unwrap();
            secondary_inverse_transform_with(backend, kernels, &mut tf, &p).unwrap();
            let cl = secondary_inverse_transform_prefix_with(
                crate::test_backend(),
                KernelSelection::default(),
                &mut cp,
                coded,
                &p,
            )
            .unwrap();
            let tl = secondary_inverse_transform_prefix_with(backend, kernels, &mut tp, coded, &p)
                .unwrap();
            let cql = secondary_inverse_transform_quant_with(
                crate::test_backend(),
                KernelSelection::default(),
                SecondaryQuant::Raster(&quant),
                qz,
                &p,
                SecondaryOutput::Full(&mut cq),
            )
            .unwrap();
            let tql = secondary_inverse_transform_quant_with(
                backend,
                kernels,
                SecondaryQuant::Raster(&quant),
                qz,
                &p,
                SecondaryOutput::Full(&mut tq),
            )
            .unwrap();
            assert_eq!((tf, tl, tp, tql, tq), (cf, cl, cp, cql, cq));
            if w >= 16 {
                let crl = secondary_inverse_transform_quant_with(
                    crate::test_backend(),
                    KernelSelection::default(),
                    SecondaryQuant::Raster(&quant),
                    qz,
                    &p,
                    SecondaryOutput::Rows8(&mut cr),
                )
                .unwrap();
                let trl = secondary_inverse_transform_quant_with(
                    backend,
                    kernels,
                    SecondaryQuant::Raster(&quant),
                    qz,
                    &p,
                    SecondaryOutput::Rows8(&mut tr8),
                )
                .unwrap();
                assert_eq!((trl, tr8), (crl, cr));
            }
        }
    }
}
