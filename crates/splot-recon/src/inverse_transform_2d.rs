// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4.1 2D inverse transform (matrix transform) core.

use fearless_simd::{Bytes as _, Simd, SimdBase as _, i32x4, i64x2};
use splot_core::simd::SimdBackend;

use crate::inverse_transform::{InverseTransform1dType, Kernel1d, select_kernel};
use crate::inverse_transform_2d_8bit::{Transform8, inverse_transform_2d_8bit_with_kernels};
use crate::{BitDepth, KernelSelection, ReconError, Result};

const MAX_DIM: usize = 32;
const MIN_LOG2_DIM: u32 = 2;
const MAX_LOG2_DIM: u32 = 6;

/// AV2 § 7.15.4.1 per-dimension 1D transform selection for the non-lossless passes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InverseTransform2dDim {
    /// The § 7.15.2.3 inverse identity transform.
    Identity,
    /// A § 7.15.2.1 kernel transform.
    Kernel(InverseTransform1dType),
}

/// Caller-resolved parameters for the AV2 § 7.15.4.1 2D matrix transform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InverseTransform2d {
    /// Original transform width base-2 logarithm (`2..=6`).
    pub log2_width: u32,
    /// Original transform height base-2 logarithm (`2..=6`).
    pub log2_height: u32,
    /// Whether the block is lossless (Walsh-Hadamard).
    pub lossless: bool,
    /// Row-pass transform selection.
    pub row_type: InverseTransform2dDim,
    /// Column-pass transform selection.
    pub col_type: InverseTransform2dDim,
    /// Row-pass down-shift.
    pub row_shift: u8,
    /// Column-pass down-shift.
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
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn inverse_transform_2d_with(
    backend: SimdBackend,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
) -> Result<()> {
    inverse_transform_2d_with_scratch_and_backend(
        backend,
        params,
        dequant,
        residual,
        &mut [0i32; MAX_DIM * MAX_DIM],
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
    let (w, h) = (1usize << log2_w.min(5), 1usize << log2_h.min(5));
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

/// Matrix columns used to compute one output of the two § 7.15.4.1 DCT passes.
#[derive(Debug, Eq, PartialEq)]
pub struct DctWeights {
    /// Horizontal weights in coefficient order. Only the first width entries apply.
    pub horizontal: [i32; MAX_DIM],
    /// Vertical weights in row order. Only the first height entries apply.
    pub vertical: [i32; MAX_DIM],
    /// Whether the row pass first applies `Round2(2896 * Dequant, 12)`.
    pub rescale: bool,
}

fn dct_weights(len: usize, output: usize) -> Option<[i32; MAX_DIM]> {
    fn column<const N: usize>(kernel: &[[i32; N]; N], output: usize) -> [i32; MAX_DIM] {
        let mut weights = [0; MAX_DIM];
        for (weight, row) in weights.iter_mut().zip(kernel) {
            *weight = row[output];
        }
        weights
    }
    if output >= len {
        return None;
    }
    match select_kernel(len, InverseTransform1dType::Dct)? {
        Kernel1d::N4(k) => Some(column(k, output)),
        Kernel1d::N8(k, false) => Some(column(k, output)),
        Kernel1d::N16(k, false) => Some(column(k, output)),
        Kernel1d::N32(k) => Some(column(k, output)),
        _ => None,
    }
}

impl crate::InverseTransform2dOuter {
    /// Computes a lossy DCT residual from a full raster grid, writing the first pass to `rows` and returning weights for `(x, y)`.
    pub fn inverse_dct_with_rows(
        &self,
        backend: SimdBackend,
        dequant: &[i32],
        residual: &mut [i32],
        rows: &mut [i32; MAX_DIM * MAX_DIM],
        x: usize,
        y: usize,
    ) -> Option<DctWeights> {
        let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
        if self.log2_width > 5
            || self.log2_height > 5
            || self.row_type != dct
            || self.col_type != dct
            || self.dpcm.is_some()
            || self.plane_tx_type_is_idtx
            || crate::transform_params::transform_shift(self.log2_width, self.log2_height).ok()?
                != (self.row_shift, self.col_shift)
            || dequant.len() != residual.len()
        {
            return None;
        }
        let (_, Transform2dStage::Matrix(t)) =
            prepare_inverse_transform_2d(&self.inner(), dequant.len(), residual.len()).ok()?
        else {
            return None;
        };
        let weights = DctWeights {
            horizontal: dct_weights(t.w, x)?,
            vertical: dct_weights(t.h, y)?,
            rescale: t.rescale,
        };
        crate::inverse_transform_2d_8bit::run(
            backend,
            t,
            (dequant, t.w, false),
            residual,
            rows,
            true,
        )
        .then_some(weights)
    }
}

#[inline]
pub(super) fn inverse_transform_2d_with_scratch_and_backend(
    backend: SimdBackend,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
    intermediate: &mut [i32; MAX_DIM * MAX_DIM],
) -> Result<()> {
    inverse_transform_2d_with_scratch_and_backend_kernels(
        backend,
        KernelSelection::default(),
        params,
        dequant,
        residual,
        intermediate,
    )
}

#[inline]
pub(super) fn inverse_transform_2d_with_scratch_and_backend_kernels(
    backend: SimdBackend,
    kernels: KernelSelection,
    params: &InverseTransform2d,
    dequant: &[i32],
    residual: &mut [i32],
    intermediate: &mut [i32; MAX_DIM * MAX_DIM],
) -> Result<()> {
    let (expected, stage) = prepare_inverse_transform_2d(params, dequant.len(), residual.len())?;
    let Transform2dStage::Matrix(transform) = stage else {
        splot_core::with_simd!(backend, simd => walsh_hadamard_4x4(simd, dequant, residual));
        return Ok(());
    };
    if inverse_transform_2d_8bit_with_kernels(
        backend,
        kernels,
        transform,
        dequant,
        residual,
        intermediate,
    ) {
        return Ok(());
    }
    Err(ReconError::BufferLengthMismatch {
        expected,
        actual: residual.len(),
    })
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

#[expect(
    clippy::many_single_char_names,
    reason = "the variables of AV2 § 7.15.2.2"
)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform_reference::{reference_transform_2d, round2_2896};
    use BitDepth::{Eight as B8, Ten as B10};
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    use InverseTransform2dDim::{Identity as Id, Kernel as K};
    use inverse_transform_2d as tx2d;

    fn mk(
        lw: u32,
        lh: u32,
        ll: bool,
        (rt, ct): (InverseTransform2dDim, InverseTransform2dDim),
        (rs, cs): (u8, u8),
        bd: BitDepth,
    ) -> InverseTransform2d {
        InverseTransform2d {
            log2_width: lw,
            log2_height: lh,
            lossless: ll,
            row_type: rt,
            col_type: ct,
            row_shift: rs,
            col_shift: cs,
            bit_depth: bd,
        }
    }

    #[test]
    fn observed_dct_rows_feed_the_reference_residual() {
        let backend = crate::test_backend();
        let mut rows = [i32::MIN; MAX_DIM * MAX_DIM];
        for (lw, lh) in (2..=5).flat_map(|w| (2..=5).map(move |h| (w, h))) {
            let (w, h) = (1usize << lw, 1usize << lh);
            for depth in [BitDepth::Eight, BitDepth::Ten] {
                let p =
                    crate::InverseTransform2dOuter::resolve(0, lw, lh, false, false, depth, None)
                        .unwrap();
                let bound = 1 << (depth.bits() + 7);
                let mut input = vec![0; w * h];
                input[0] = -517;
                let mut output = vec![0; w * h];
                let mut expected = vec![0; w * h];
                for dense in [false, true] {
                    if dense {
                        for (i, v) in input.iter_mut().enumerate() {
                            *v = [-bound, bound - 1, 0, 3, -224][i % 5];
                        }
                    }
                    let weights = p
                        .inverse_dct_with_rows(
                            backend,
                            &input,
                            &mut output,
                            &mut rows,
                            w - 1,
                            h - 2,
                        )
                        .unwrap();
                    reference_transform_2d(&p.inner(), &input, &mut expected);
                    assert_eq!(output, expected);
                    let dot = |values: &[i32], kernel: &[i32], shift: u8| {
                        let sum: i64 = values
                            .iter()
                            .zip(kernel)
                            .map(|(&v, &k)| i64::from(v) * i64::from(k))
                            .sum();
                        ((sum + (1 << (shift - 1))) >> shift) as i32
                    };
                    let mut column = Vec::new();
                    for (row, scratch) in input.chunks_exact(w).zip(rows.chunks_exact(w)) {
                        let scaled: Vec<_> = row
                            .iter()
                            .map(|&v| if weights.rescale { round2_2896(v) } else { v })
                            .collect();
                        let value =
                            dot(&scaled, &weights.horizontal, p.row_shift).clamp(-bound, bound - 1);
                        assert_eq!(scratch[w - 1], value);
                        column.push(value);
                    }
                    let limit = 1 << depth.bits();
                    assert_eq!(
                        output[(h - 2) * w + w - 1],
                        dot(&column, &weights.vertical, p.col_shift).clamp(-limit, limit - 1)
                    );
                }
                assert!(
                    p.inverse_dct_with_rows(backend, &input, &mut output, &mut rows, w, 0)
                        .is_none()
                );
                assert!(
                    p.inverse_dct_with_rows(backend, &input[..w], &mut output, &mut rows, 0, 0)
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn lossless_rescale_and_validation_invariants() {
        let (mut dq, mut out) = ([0i32; 16], [0i32; 16]);
        dq[0] = 128;
        tx2d(
            &mk(2, 2, false, (K(Dct), K(Dct)), (7, 10), B8),
            &dq,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, [4; 16]);
        dq[0] = 64;
        let llp = mk(2, 2, true, (K(Dct), K(Dct)), (0, 0), B8);
        tx2d(&llp, &dq, &mut out).unwrap();
        assert_eq!(out, [2; 16]);
        let mut st = 0x005e_ed0f_ab1e_u64;
        for trial in 0..16 {
            for slot in &mut dq {
                let r = crate::lcg_next(&mut st);
                *slot = if trial % 2 == 0 {
                    [i32::MIN, i32::MAX, 1 << 17, -(1 << 17) - 1][(r % 4) as usize]
                } else {
                    (r % 512) as i32 - 256
                };
            }
            for coded in [0, 4, 12, 16] {
                let (mut full, mut exp, mut got) = ([0; 16], [0; 16], [i32::MIN; 16]);
                full[..coded].copy_from_slice(&dq[..coded]); // splot-copy-ok: test input setup
                reference_transform_2d(&llp, &full, &mut exp);
                tx2d(&llp, &dq[..coded], &mut got).unwrap();
                assert_eq!(got, exp);
            }
        }
        let (mut dq64, mut pre, mut o64, mut opre) = ([0; 1024], [0; 1024], [0; 1024], [0; 1024]);
        (dq64[0], pre[0]) = (4096, round2_2896(4096));
        tx2d(
            &mk(6, 5, false, (K(Dct), K(Dct)), (6, 12), B8),
            &dq64,
            &mut o64,
        )
        .unwrap();
        tx2d(
            &mk(5, 5, false, (K(Dct), K(Dct)), (6, 12), B8),
            &pre,
            &mut opre,
        )
        .unwrap();
        assert_eq!(o64, opre);
        for (lw, lh, ll, n) in [(7, 2, false, 16), (3, 2, true, 32), (2, 2, false, 15)] {
            assert!(
                tx2d(
                    &mk(lw, lh, ll, (K(Dct), K(Dct)), (0, 0), B8),
                    &vec![0; n],
                    &mut vec![0; n.next_multiple_of(16)]
                )
                .is_err()
            );
        }
        let types = [Id, K(Dct), K(Adst), K(Fdst), K(Ddtx), K(Fddt)];
        let shifts = [(1u8, 20u8), (5, 12), (0, 31), (40, 0), (5, 255)];
        for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 3), (4, 4), (5, 3), (5, 5)] {
            let (bw, bh) = (1usize << lw, 1usize << lh);
            for (ti, &rt) in types.iter().enumerate() {
                let prm = mk(
                    lw,
                    lh,
                    false,
                    (rt, types[(ti + 2) % 6]),
                    shifts[ti % 5],
                    if ti % 2 == 0 { B8 } else { B10 },
                );
                for pat in 0..4 {
                    let dq: Vec<i32> = (0..bw * bh)
                        .map(|i| match pat {
                            0 => 0,
                            1 => (1 << 17) - 1,
                            2 => {
                                if i % 2 == 0 {
                                    -(1 << 17)
                                } else {
                                    (1 << 17) - 1
                                }
                            }
                            _ => (crate::lcg_next(&mut st) % (1 << 15)) as i32 - (1 << 14),
                        })
                        .collect();
                    let rows = dq.iter().rposition(|&c| c != 0).map_or(0, |i| i / bw + 1);
                    let (mut got, mut exp, mut scr) = (
                        vec![i32::MIN; bw * bh],
                        vec![0; bw * bh],
                        [i32::MAX; MAX_DIM * MAX_DIM],
                    );
                    inverse_transform_2d_with_scratch_and_backend(
                        crate::test_backend(),
                        &prm,
                        &dq[..rows * bw],
                        &mut got,
                        &mut scr,
                    )
                    .unwrap();
                    reference_transform_2d(&prm, &dq, &mut exp);
                    assert_eq!(got, exp);
                }
            }
        }
    }
}
