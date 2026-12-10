// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4.1 2D inverse transform (matrix transform) core.

use fearless_simd::{Bytes as _, Simd, SimdBase as _, i32x4, i64x2};
use splot_core::simd::SimdBackend;

use crate::inverse_transform::InverseTransform1dType;
use crate::inverse_transform_2d_8bit::{Transform8, inverse_transform_2d_8bit_with};
use crate::{BitDepth, ReconError, Result};

const MAX_DIM: usize = 32;

const MIN_LOG2_DIM: u32 = 2;

const MAX_LOG2_DIM: u32 = 6;

/// AV2 § 7.15.4.1 per-dimension 1D transform selection for the non-lossless passes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InverseTransform2dDim {
    /// The § 7.15.2.3 inverse identity transform (the Table 7.1 `IDT` type).
    Identity,
    /// A § 7.15.2.1 kernel transform of the given type.
    Kernel(InverseTransform1dType),
}

/// Caller-resolved parameters for the AV2 § 7.15.4.1 2D matrix transform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InverseTransform2d {
    /// Original (unadjusted) transform width base-2 logarithm (`log2W`), 2..=6.
    pub log2_width: u32,
    /// Original (unadjusted) transform height base-2 logarithm (`log2H`), 2..=6.
    pub log2_height: u32,
    /// Whether the block is lossless (forces the Walsh-Hadamard transform).
    pub lossless: bool,
    /// Row (first pass) transform selection when not lossless.
    pub row_type: InverseTransform2dDim,
    /// Column (second pass) transform selection when not lossless.
    pub col_type: InverseTransform2dDim,
    /// Row-pass down-shift (`rowShift`).
    pub row_shift: u8,
    /// Column-pass down-shift (`colShift`).
    pub col_shift: u8,
    /// Active decoded bit depth.
    pub bit_depth: BitDepth,
}

#[cfg(test)]
pub(crate) fn inverse_transform_2d(
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
) -> Result<()> {
    inverse_transform_2d_with(crate::test_backend(), params, dequant, residual)
}

/// Applies the § 7.15.4.1 2D inverse transform using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn inverse_transform_2d_with(
    backend: SimdBackend,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
) -> Result<()> {
    let mut intermediate = [0i32; MAX_DIM * MAX_DIM];
    inverse_transform_2d_with_scratch_and_backend(
        backend,
        params,
        dequant,
        residual,
        &mut intermediate,
    )
}

#[derive(Clone, Copy)]
enum Transform2dStage {
    Walsh,
    Matrix(Transform8),
}

fn prepare_inverse_transform_2d(
    params: &InverseTransform2d,
    dequant_len: usize,
    residual_len: usize,
) -> Result<(usize, Transform2dStage)> {
    let (log2_w, log2_h) = (params.log2_width, params.log2_height);
    if !(MIN_LOG2_DIM..=MAX_LOG2_DIM).contains(&log2_w)
        || !(MIN_LOG2_DIM..=MAX_LOG2_DIM).contains(&log2_h)
        || (params.lossless && (log2_w != MIN_LOG2_DIM || log2_h != MIN_LOG2_DIM))
    {
        return Err(ReconError::InvalidParameter {
            context: "InvalidInverseTransform2dShape",
        });
    }

    let w = 1usize << log2_w.min(5);
    let h = 1usize << log2_h.min(5);
    let expected = w * h;
    if dequant_len > expected || !dequant_len.is_multiple_of(w) || residual_len != expected {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }

    let stage = if params.lossless {
        Transform2dStage::Walsh
    } else {
        Transform2dStage::Matrix(Transform8 {
            bit_depth: params.bit_depth,
            row: params.row_type,
            col: params.col_type,
            w,
            h,
            rescale: log2_w.abs_diff(log2_h) % 2 == 1,
            row_shift: params.row_shift,
            col_shift: params.col_shift,
            dequant: None,
        })
    };
    Ok((expected, stage))
}

#[inline]
pub(super) fn inverse_transform_2d_with_scratch_and_backend(
    backend: SimdBackend,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
    intermediate: &mut [i32; MAX_DIM * MAX_DIM],
) -> Result<()> {
    inverse_transform_2d_observed(backend, params, dequant, residual, intermediate, |_| {})
}

#[inline]
pub(super) fn inverse_transform_2d_observed(
    backend: SimdBackend,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
    intermediate: &mut [i32; MAX_DIM * MAX_DIM],
    mut observe: impl FnMut(&'static str),
) -> Result<()> {
    let (expected, stage) = prepare_inverse_transform_2d(params, dequant.len(), residual.len())?;
    match stage {
        Transform2dStage::Walsh => {
            splot_core::with_simd!(backend, simd => walsh_hadamard_4x4(simd, dequant, residual));
            observe("shared-walsh");
            Ok(())
        }
        Transform2dStage::Matrix(transform) => {
            if inverse_transform_2d_8bit_with(
                backend,
                transform,
                dequant,
                residual,
                intermediate,
                observe,
            ) {
                return Ok(());
            }
            Err(ReconError::BufferLengthMismatch {
                expected,
                actual: residual.len(),
            })
        }
    }
}

#[inline]
fn walsh_hadamard_4x4<S: Simd>(simd: S, dequant: &[i32], residual: &mut [i32]) {
    let row = |r: usize| {
        dequant
            .get(4 * r..4 * r + 4)
            .map_or(i32x4::splat(simd, 0), |v| i32x4::from_slice(simd, v))
    };
    let columns = transpose_4x4(simd, [row(0), row(1), row(2), row(3)]);
    let rows = walsh_hadamard_lanes(simd, columns, 3);
    let out = walsh_hadamard_lanes(simd, transpose_4x4(simd, rows), 0);
    for (dst, v) in residual.chunks_exact_mut(4).zip(out) {
        v.store_slice(dst);
    }
}

#[expect(clippy::many_single_char_names)]
#[inline]
fn walsh_hadamard_lanes<S: Simd>(simd: S, src: [i32x4<S>; 4], shift: u32) -> [i32x4<S>; 4] {
    let bound = 1 << 17;
    let [mut a, mut c, mut d, mut b] = src.map(|v| {
        v.max(i32x4::splat(simd, -bound))
            .min(i32x4::splat(simd, bound - 1))
            >> shift
    });
    a += c;
    d -= b;
    let e = (a - d) >> 1;
    b = e - b;
    c = e - c;
    a -= b;
    d += c;
    [a, b, c, d]
}

#[inline]
fn transpose_4x4<S: Simd>(simd: S, [r0, r1, r2, r3]: [i32x4<S>; 4]) -> [i32x4<S>; 4] {
    let pairs = |a: i32x4<S>, b: i32x4<S>| -> (i64x2<S>, i64x2<S>) {
        (
            simd.zip_low_i32x4(a, b).bitcast(),
            simd.zip_high_i32x4(a, b).bitcast(),
        )
    };
    let ((low01, high01), (low23, high23)) = (pairs(r0, r1), pairs(r2, r3));
    [
        simd.zip_low_i64x2(low01, low23).bitcast(),
        simd.zip_high_i64x2(low01, low23).bitcast(),
        simd.zip_low_i64x2(high01, high23).bitcast(),
        simd.zip_high_i64x2(high01, high23).bitcast(),
    ]
}

#[cfg(any(test, feature = "test-oracle"))]
use crate::inverse_transform::{inverse_identity_transform, inverse_walsh_hadamard};

#[cfg(any(test, feature = "test-oracle"))]
#[expect(clippy::too_many_arguments)]
fn run_1d(
    src: &[i32],
    out: &mut [i32],
    lossless: bool,
    dim: InverseTransform2dDim,
    shift: u8,
    col_tx: bool,
    log2_size: u32,
    bit_depth: BitDepth,
) -> Result<()> {
    if lossless {
        let walsh =
            inverse_walsh_hadamard([src[0], src[1], src[2], src[3]], if col_tx { 0 } else { 3 });
        out.copy_from_slice(&walsh); // splot-copy-ok: test oracle output row
        return Ok(());
    }
    let scale = match log2_size {
        2 => 128,
        3 => 181,
        4 => 256,
        _ => 362,
    };
    match dim {
        InverseTransform2dDim::Identity => {
            inverse_identity_transform(src, scale, shift, col_tx, bit_depth, out)
        }
        InverseTransform2dDim::Kernel(t) => {
            reference_matrix_pass(src, out, t, (shift, col_tx, bit_depth))
        }
    }
}

#[cfg(any(test, feature = "test-oracle"))]
fn reference_matrix_pass(
    src: &[i32],
    out: &mut [i32],
    tx: InverseTransform1dType,
    shift: (u8, bool, BitDepth),
) -> Result<()> {
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    use splot_tables::tables::transform_1d::*;

    match (src.len(), tx) {
        (4, Dct) => reference_matrix(src, out, &DCT_KERNEL4, false, shift),
        (4, Adst) => reference_matrix(src, out, &ADST_KERNEL4, false, shift),
        (4, Fdst | Ddtx | Fddt) => reference_matrix(src, out, &FDST_KERNEL4, false, shift),
        (8, Dct) => reference_matrix(src, out, &DCT_KERNEL8, false, shift),
        (8, Adst) => reference_matrix(src, out, &ADST_KERNEL8, false, shift),
        (8, Fdst) => reference_matrix(src, out, &FDST_KERNEL8, false, shift),
        (8, Ddtx | Fddt) => reference_matrix(src, out, &DDTX_KERNEL8, tx == Fddt, shift),
        (16, Dct) => reference_matrix(src, out, &DCT_KERNEL16, false, shift),
        (16, Adst) => reference_matrix(src, out, &ADST_KERNEL16, false, shift),
        (16, Fdst) => reference_matrix(src, out, &FDST_KERNEL16, false, shift),
        (16, Ddtx | Fddt) => reference_matrix(src, out, &DDTX_KERNEL16, tx == Fddt, shift),
        (32, _) => reference_matrix(src, out, &DCT_KERNEL32, false, shift),
        _ => {
            return Err(ReconError::InvalidParameter {
                context: "InvalidInverseTransformSize",
            });
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-oracle"))]
fn reference_matrix<const N: usize>(
    src: &[i32],
    out: &mut [i32],
    matrix: &[[i32; N]; N],
    reversed: bool,
    (shift, col_pass, depth): (u8, bool, BitDepth),
) {
    let input_bound = 1 << (depth.bits() + 7);
    let output_bound = if col_pass {
        1 << depth.bits()
    } else {
        i64::from(input_bound)
    };
    let shift = shift.min(31);
    let rounding = if shift == 0 { 0 } else { 1i64 << (shift - 1) };
    for (column, dst) in out.iter_mut().take(N).enumerate() {
        let col = if reversed { N - 1 - column } else { column };
        let sum: i64 = src
            .iter()
            .zip(matrix)
            .map(|(&input, row)| {
                i64::from(input.clamp(-input_bound, input_bound - 1)) * i64::from(row[col])
            })
            .sum();
        *dst = ((sum + rounding) >> shift).clamp(-output_bound, output_bound - 1) as i32;
    }
}

#[cfg(any(test, feature = "test-oracle"))]
fn round2_2896(x: i32) -> i32 {
    x.wrapping_mul(2896).wrapping_add(1 << 11) >> 12
}

#[cfg(any(test, feature = "test-oracle"))]
pub(super) fn reference_transform_2d(
    p: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
    inter: &mut [i32; MAX_DIM * MAX_DIM],
) -> Result<()> {
    let (w, h) = (
        1usize << p.log2_width.min(5),
        1usize << p.log2_height.min(5),
    );
    let odd = p.log2_width.abs_diff(p.log2_height) % 2 == 1;
    let (mut bi, mut bo) = ([0i32; MAX_DIM], [0i32; MAX_DIM]);
    for (dr, ir) in dequant
        .chunks_exact(w)
        .zip(inter.chunks_exact_mut(w))
        .take(h)
    {
        for (s, &c) in bi.iter_mut().zip(dr) {
            *s = if odd { round2_2896(c) } else { c };
        }
        run_1d(
            &bi[..w],
            ir,
            p.lossless,
            p.row_type,
            p.row_shift,
            false,
            p.log2_width,
            p.bit_depth,
        )?;
    }
    for j in 0..w {
        for i in 0..h {
            bi[i] = inter[i * w + j];
        }
        run_1d(
            &bi[..h],
            &mut bo[..h],
            p.lossless,
            p.col_type,
            p.col_shift,
            true,
            p.log2_height,
            p.bit_depth,
        )?;
        for i in 0..h {
            residual[i * w + j] = bo[i];
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[expect(clippy::too_many_arguments)]
    fn mk(
        log2_width: u32,
        log2_height: u32,
        lossless: bool,
        row_type: InverseTransform2dDim,
        col_type: InverseTransform2dDim,
        row_shift: u8,
        col_shift: u8,
        bit_depth: BitDepth,
    ) -> InverseTransform2d {
        InverseTransform2d {
            log2_width,
            log2_height,
            lossless,
            row_type,
            col_type,
            row_shift,
            col_shift,
            bit_depth,
        }
    }

    #[test]
    fn lossless_rescale_and_validation_invariants() {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        let mut dq = [0i32; 16];
        dq[0] = 128;
        let mut out = [0i32; 16];
        inverse_transform_2d(
            &mk(2, 2, false, dct, dct, 7, 10, BitDepth::Eight),
            &dq,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, [4; 16]);
        dq[0] = 64;
        inverse_transform_2d(
            &mk(2, 2, true, dct, dct, 0, 0, BitDepth::Eight),
            &dq,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, [2; 16]);

        let mut state = 0x005e_ed0f_ab1e_u64;
        for trial in 0..200 {
            let mut dq = [0i32; 16];
            for s in &mut dq {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *s = match trial % 4 {
                    0 => [i32::MIN, i32::MAX, 1 << 17, -(1 << 17) - 1][(state % 4) as usize],
                    1 => (state % (1 << 18)) as i32 - (1 << 17),
                    _ => (state % 512) as i32 - 256,
                };
            }
            let p = mk(2, 2, true, dct, dct, 0, 0, BitDepth::Eight);
            for coded in [16, 12, 8, 4, 0] {
                let (mut full, mut exp, mut got, mut scr) =
                    ([0; 16], [0; 16], [i32::MIN; 16], [0; MAX_DIM * MAX_DIM]);
                full[..coded].copy_from_slice(&dq[..coded]); // splot-copy-ok: test coded-row prefix
                reference_transform_2d(&p, &full, &mut exp, &mut scr).unwrap();
                inverse_transform_2d(&p, &dq[..coded], &mut got).unwrap();
                assert_eq!(got, exp);
            }
        }

        let (mut dq64, mut pre, mut o64, mut opre, mut oraw) =
            ([0i32; 1024], [0i32; 1024], [0; 1024], [0; 1024], [0; 1024]);
        (dq64[0], pre[0]) = (4096, round2_2896(4096));
        inverse_transform_2d(
            &mk(6, 5, false, dct, dct, 6, 12, BitDepth::Eight),
            &dq64,
            &mut o64,
        )
        .unwrap();
        inverse_transform_2d(
            &mk(5, 5, false, dct, dct, 6, 12, BitDepth::Eight),
            &pre,
            &mut opre,
        )
        .unwrap();
        inverse_transform_2d(
            &mk(5, 5, false, dct, dct, 6, 12, BitDepth::Eight),
            &dq64,
            &mut oraw,
        )
        .unwrap();
        assert_eq!(o64, opre);
        assert_ne!(o64, oraw);

        assert!(matches!(
            inverse_transform_2d(
                &mk(7, 2, false, dct, dct, 0, 0, BitDepth::Eight),
                &[0; 16],
                &mut [0; 16]
            ),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            inverse_transform_2d(
                &mk(3, 2, true, dct, dct, 0, 0, BitDepth::Eight),
                &[0; 32],
                &mut [0; 32]
            ),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            inverse_transform_2d(
                &mk(2, 2, false, dct, dct, 0, 0, BitDepth::Eight),
                &[0; 15],
                &mut [0; 16]
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }

    #[test]
    fn lane_form_matches_reference_across_shapes_types_shifts_and_patterns() {
        use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
        let types = [
            InverseTransform2dDim::Identity,
            InverseTransform2dDim::Kernel(Dct),
            InverseTransform2dDim::Kernel(Adst),
            InverseTransform2dDim::Kernel(Fdst),
            InverseTransform2dDim::Kernel(Ddtx),
            InverseTransform2dDim::Kernel(Fddt),
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |range: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % u64::from(range)) as i32
        };
        let shifts = [
            (1u8, 20u8),
            (20, 1),
            (5, 12),
            (12, 4),
            (0, 31),
            (40, 0),
            (5, 255),
        ];
        for (lw, lh) in (2..=5u32).flat_map(|w| (2..=5u32).map(move |h| (w, h))) {
            let (w, h) = (1usize << lw, 1usize << lh);
            for (rt, ct) in types.into_iter().flat_map(|r| types.map(|c| (r, c))) {
                for &(rs, cs) in &shifts {
                    for bd in [BitDepth::Eight, BitDepth::Ten] {
                        for pat in 0..6 {
                            let mut dq = vec![0i32; w * h];
                            let spot = next((w * h) as u32) as usize;
                            for (i, s) in dq.iter_mut().enumerate() {
                                *s = match pat {
                                    0 => [(1 << 17) - 1, -(1 << 17), 32767, -32768][i % 4],
                                    1 if (i / w) % 3 != 2 && next(4) == 0 => {
                                        next(1 << 15) - (1 << 14)
                                    }
                                    2 if i == spot => next(1 << 16) - (1 << 15),
                                    3 if i == 0 => [40_000, -517, 3][usize::from(rs) % 3],
                                    4 if i % w == 0 => next(1 << 12) - (1 << 11),
                                    _ => 0,
                                };
                            }
                            let p = mk(lw, lh, false, rt, ct, rs, cs, bd);
                            let rows = dq.iter().rposition(|&c| c != 0).map_or(0, |i| i / w + 1);
                            let (mut got, mut exp, mut scr) = (
                                vec![i32::MIN; w * h],
                                vec![0; w * h],
                                [i32::MAX; MAX_DIM * MAX_DIM],
                            );
                            inverse_transform_2d_with_scratch_and_backend(
                                crate::test_backend(),
                                &p,
                                &dq[..rows * w],
                                &mut got,
                                &mut scr,
                            )
                            .unwrap();
                            reference_transform_2d(&p, &dq, &mut exp, &mut scr).unwrap();
                            assert_eq!(
                                got, exp,
                                "{w}x{h} {rt:?} {ct:?} {rs}/{cs} {bd:?} pat {pat}"
                            );
                        }
                    }
                }
            }
        }
    }
}
