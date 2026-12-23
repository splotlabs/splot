// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Forward 2D transform, the encoder inverse of the § 7.15.4 decoder transform.
//!
//! AV2 specifies only the inverse
//! ([`07-decoding-process.md`](../../../../docs/spec/av2/1.0.0/07-decoding-process.md)
//! `#s-7-15-4-1`). The decoder computes
//! `Residual = K_h^T * Dequant * K_w * r / 2^(rowShift + colShift)`, where `K_n`
//! is the § 7.15.2.1 kernel (row `j` is basis `j`), the § 7.15.2.3 identity
//! `get_identity_scale(log2n) * I`, and `r = 2896 / 4096` when
//! `|log2W - log2H|` is odd. The forward transform is that equation solved for
//! `Dequant`, so its output feeds the decoder's dequantized-coefficient scale:
//!
//! `Dequant = 2^(rowShift + colShift) / r * (K_h^-1)^T * X * K_w^-1`.
//!
//! Each `K_n` is read from `splot-recon`'s public inverse (one unit vector per
//! basis), so the forward kernels follow the decoder's own § 7.15.2.1 dispatch:
//! FDST and FDDT need no separate flip, every type at
//! length 4 other than DCT and ADST is FDST, and every type at length 32 is DCT.
//! The exact inverse `K_n^-1` (not `K_n^T`) is used because the integer kernels
//! are not exactly orthogonal; it is stored as
//! `round(K_n^-1 * 2^(12 + EXTRA_BITS) * n)`, about `K_n^T * 2^EXTRA_BITS`.
//!
//! A 64-sample side is transformed at 32: § 7.15.4 transforms at
//! `Adjusted_Tx_Size` and duplicates each residual sample, so the forward
//! transform sums each sample pair first and keeps only the 32 coefficients
//! the decoder reads (the AV2 form of the 64-point zero-out).
//!
//! Arithmetic is wrapping `i32` in both forms. With column L1 norms at most
//! `1.25 * 2^(6 + EXTRA_BITS + log2n)` (times `4096 / 2896` for the rescaled row
//! matrix, both checked by a test), residuals below `2^BitDepth`, and the
//! intermediate shift
//! `T1 = BitDepth + p + log2w + log2h + 2 * EXTRA_BITS + odd - 18` (`p` counts
//! the pair-summed sides), no sum leaves `i32`.

use std::sync::LazyLock;

use fearless_simd::{Simd, SimdBase, SimdCombine, SimdInt, SimdSplit, i32x4, i32x8};

use splot_recon::{
    BitDepth, InverseTransform1dType, InverseTransform2dDim, inverse_transform_1d, transform_shift,
    transpose4,
};

use super::{KernelBuffer, KernelError};

/// Extra fractional bits kept in the forward matrices.
const EXTRA_BITS: u32 = 6;

/// The largest adjusted transform side.
const MAX_DIM: usize = 32;

/// Matrix kinds: identity, then the five kernel types.
const KINDS: [InverseTransform2dDim; 6] = [
    InverseTransform2dDim::Identity,
    InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Fdst),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Ddtx),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Fddt),
];

/// Structural form of a 1D forward transform matrix, verified directly from
/// its rounded integer entries so every fast path matches `forward_scalar`
/// bit-for-bit.
#[derive(Debug)]
enum MatrixPlan {
    /// Diagonal matrix: `m[x * n + k] == scale` iff `x == k`, else `0`.
    Diagonal(i32),
    /// Recursively even/odd symmetric matrix of `levels` (`1..=log2n`) folding
    /// stages with packed per-level dot-product weights.
    Symmetric { levels: u32, weights: Box<[i32]> },
    /// General matrix with column-major weights (`transposed[k * n + x] = m[x * n + k]`).
    Dense { transposed: Box<[i32]> },
}

/// Precomputed 1D forward transform matrix and its verified execution plan.
#[derive(Debug)]
struct ForwardMatrix {
    raw: Box<[i32]>,
    plan: MatrixPlan,
}

/// Precomputed Q12 Givens `(cos, sin)` rotation pairs for fast DCT-II butterflies
/// (`M = 2, 4, 8, 16`, sliced at offsets `0..1`, `1..3`, `3..7`, `7..15`).
static GIVENS_ROT: LazyLock<[(i32, i32); 15]> = LazyLock::new(|| {
    let mut out = [(0, 0); 15];
    let mut idx = 0;
    for m in [2usize, 4, 8, 16] {
        let half = m >> 1;
        for n in 0..half {
            let angle = ((2 * n + 1) as f64) * core::f64::consts::PI / ((4 * m) as f64);
            out[idx] = (
                (angle.cos() * 4096.0).round() as i32,
                (angle.sin() * 4096.0).round() as i32,
            );
            idx += 1;
        }
    }
    out
});

/// Forward matrices, sample-major (`raw[x * n + k]` weights sample `x` into
/// coefficient `k`), indexed by [`matrix_index`].
static MATRICES: LazyLock<Vec<ForwardMatrix>> = LazyLock::new(|| {
    let mut out = Vec::with_capacity(KINDS.len() * 8);
    for kind in KINDS {
        for log2n in 2..=5 {
            for rescaled in [false, true] {
                let raw = forward_matrix(kind, log2n, rescaled);
                let plan = classify_matrix(&raw, 1usize << log2n, log2n);
                out.push(ForwardMatrix { raw, plan });
            }
        }
    }
    out
});

fn classify_matrix(m: &[i32], n: usize, log2n: u32) -> MatrixPlan {
    let scale = m[0];
    let diagonal = (0..n).all(|x| {
        (0..n).all(|k| {
            let expected = if x == k { scale } else { 0 };
            m[x * n + k] == expected
        })
    });
    if diagonal {
        return MatrixPlan::Diagonal(scale);
    }
    let levels = symmetric_levels(m, n, log2n);
    if levels > 0 {
        return MatrixPlan::Symmetric {
            levels,
            weights: pack_symmetric_weights(m, n, levels),
        };
    }
    let mut transposed = vec![0; n * n];
    for k in 0..n {
        for x in 0..n {
            transposed[k * n + x] = m[x * n + k];
        }
    }
    MatrixPlan::Dense {
        transposed: transposed.into_boxed_slice(),
    }
}

fn symmetric_levels(m: &[i32], n: usize, log2n: u32) -> u32 {
    let mut levels = 0;
    while levels < log2n {
        let len = n >> levels;
        let half = len >> 1;
        let step = 1usize << levels;
        let ok = (0..n).step_by(step).all(|k| {
            let odd = ((k >> levels) & 1) != 0;
            (0..half).all(|x| {
                let a = m[x * n + k];
                let b = m[(len - 1 - x) * n + k];
                if odd { a == b.wrapping_neg() } else { a == b }
            })
        });
        if !ok {
            break;
        }
        levels += 1;
    }
    levels
}

/// Packs per-level weights for in-place folding: level `l` stores odd
/// differences at `vals[half..len]` in reverse `x` order (`vals[len - 1 - x]`),
/// so its weights are stored in reverse `x` order to match sequential loads.
fn pack_symmetric_weights(m: &[i32], n: usize, levels: u32) -> Box<[i32]> {
    let mut weights = Vec::new();
    for l in 0..levels {
        let half = n >> (l + 1);
        for j in 0..half {
            let k = (2 * j + 1) << l;
            for y in 0..half {
                weights.push(m[(half - 1 - y) * n + k]);
            }
        }
    }
    let rem = n >> levels;
    for j in 0..rem {
        let k = j << levels;
        for x in 0..rem {
            weights.push(m[x * n + k]);
        }
    }
    weights.into_boxed_slice()
}

fn matrix_index(kind: InverseTransform2dDim, log2n: u32, rescaled: bool) -> usize {
    let kind = KINDS.iter().position(|&k| k == kind).unwrap_or(0);
    kind * 8 + (log2n as usize - 2) * 2 + usize::from(rescaled)
}

/// § 7.15.4.1 `get_identity_scale( log2Sz )`.
fn identity_scale(log2n: u32) -> f64 {
    match log2n {
        2 => 128.0,
        3 => 181.0,
        4 => 256.0,
        _ => 362.0,
    }
}

/// The decoder matrix `K_n` (row `j` is the inverse of a unit coefficient `j`).
fn inverse_matrix(kind: InverseTransform2dDim, log2n: u32) -> Vec<f64> {
    let n = 1usize << log2n;
    let mut k = vec![0.0; n * n];
    for (j, row) in k.chunks_exact_mut(n).enumerate() {
        match kind {
            InverseTransform2dDim::Identity => row[j] = identity_scale(log2n),
            InverseTransform2dDim::Kernel(tx_type) => {
                let mut unit = [0i32; MAX_DIM];
                unit[j] = 1;
                let mut basis = [0i32; MAX_DIM];
                if inverse_transform_1d(
                    &unit[..n],
                    tx_type,
                    0,
                    false,
                    BitDepth::Eight,
                    &mut basis[..n],
                )
                .is_ok()
                {
                    for (slot, &value) in row.iter_mut().zip(&basis) {
                        *slot = f64::from(value);
                    }
                }
            }
        }
    }
    k
}

/// Gauss-Jordan inverse of the `n x n` row-major matrix `a`, or zeros if `a` is
/// singular (no AV2 kernel is).
fn invert(mut a: Vec<f64>, n: usize) -> Vec<f64> {
    let mut inv = vec![0.0; n * n];
    for i in 0..n {
        inv[i * n + i] = 1.0;
    }
    for col in 0..n {
        let pivot = (col..n).max_by(|&p, &q| a[p * n + col].abs().total_cmp(&a[q * n + col].abs()));
        let Some(pivot) = pivot.filter(|&p| a[p * n + col] != 0.0) else {
            return vec![0.0; n * n];
        };
        for j in 0..n {
            a.swap(col * n + j, pivot * n + j);
            inv.swap(col * n + j, pivot * n + j);
        }
        let scale = a[col * n + col];
        for j in 0..n {
            a[col * n + j] /= scale;
            inv[col * n + j] /= scale;
        }
        for row in (0..n).filter(|&row| row != col) {
            let factor = a[row * n + col];
            for j in 0..n {
                a[row * n + j] -= factor * a[col * n + j];
                inv[row * n + j] -= factor * inv[col * n + j];
            }
        }
    }
    inv
}

fn forward_matrix(kind: InverseTransform2dDim, log2n: u32, rescaled: bool) -> Box<[i32]> {
    let n = 1usize << log2n;
    let rescale = if rescaled { 4096.0 / 2896.0 } else { 1.0 };
    let scale = f64::from(1u32 << (12 + EXTRA_BITS)) * n as f64 * rescale;
    invert(inverse_matrix(kind, log2n), n)
        .iter()
        .map(|v| (v * scale).round() as i32)
        .collect()
}

/// A validated forward 2D transform: the encoder inverse of one § 7.15.4.1
/// inverse transform with the same shape and 1D types.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ForwardTransform2d {
    log2_width: u32,
    log2_height: u32,
    pair_width: bool,
    pair_height: bool,
    dct_dct: bool,
    row: &'static ForwardMatrix,
    col: &'static ForwardMatrix,
    row_shift: u32,
    col_shift: u32,
}

impl ForwardTransform2d {
    /// The forward transform for an original `2^log2_width x 2^log2_height`
    /// block whose decoder pass types are `row_type` / `col_type` (the
    /// § 7.15.4.1 `get_transform_1d_type` results) at `bit_depth`.
    ///
    /// # Errors
    /// Returns [`KernelError::InvalidTransformShape`] if the shape is not one of
    /// the AV2 `TX_SIZES_ALL` shapes.
    #[inline(always)]
    pub(crate) fn new(
        log2_width: u32,
        log2_height: u32,
        row_type: InverseTransform2dDim,
        col_type: InverseTransform2dDim,
        bit_depth: BitDepth,
    ) -> Result<Self, KernelError> {
        let (row_shift, col_shift) = transform_shift(log2_width, log2_height).map_err(|_| {
            KernelError::InvalidTransformShape {
                log2_width,
                log2_height,
            }
        })?;
        let (lw, lh) = (log2_width.min(5), log2_height.min(5));
        let pairs = u32::from(log2_width > 5) + u32::from(log2_height > 5);
        let odd = log2_width.abs_diff(log2_height) % 2 == 1;
        let total =
            24 + lw + lh + pairs + 2 * EXTRA_BITS - u32::from(row_shift) - u32::from(col_shift);
        let bits = u32::from(bit_depth.bits()) + pairs + lw + lh + 2 * EXTRA_BITS + u32::from(odd);
        let row_shift = bits.saturating_sub(18);
        let dct_dct = matches!(
            (row_type, col_type),
            (
                InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
                InverseTransform2dDim::Kernel(InverseTransform1dType::Dct)
            )
        );
        Ok(Self {
            log2_width: lw,
            log2_height: lh,
            pair_width: log2_width > 5,
            pair_height: log2_height > 5,
            dct_dct,
            row: &MATRICES[matrix_index(row_type, lw, odd)],
            col: &MATRICES[matrix_index(col_type, lh, false)],
            row_shift,
            col_shift: total - row_shift,
        })
    }

    #[inline]
    pub(crate) const fn is_dct_dct(&self) -> bool {
        self.dct_dct
    }

    /// Fast O(N log N) integer butterfly forward transform for `DctDct` blocks,
    /// falling back to [`forward_simd`] when non-DCT or `<= 8x8`.
    pub(crate) fn forward_fast_dct(
        &self,
        residual: &[i32],
        coeffs: &mut [i32],
    ) -> Result<(), KernelError> {
        if !self.dct_dct || (self.coeff_width() <= 8 && self.coeff_height() <= 8) {
            return forward_simd(self, residual, coeffs);
        }
        let len = self.coeff_width() * self.coeff_height();
        if len <= 256 {
            let mut scratch = [0i32; 512];
            self.forward_fast_dct_with_scratch(residual, coeffs, &mut scratch)
        } else {
            let mut scratch = [0i32; 2048];
            self.forward_fast_dct_with_scratch(residual, coeffs, &mut scratch)
        }
    }

    pub(crate) fn forward_fast_dct_in(
        &self,
        residual: &[i32],
        coeffs: &mut [i32],
        scratch: Option<&mut Vec<i32>>,
    ) -> Result<(), KernelError> {
        let Some(buf) = scratch else {
            return self.forward_fast_dct(residual, coeffs);
        };
        if buf.len() < coeffs.len() * 2 {
            buf.resize(coeffs.len() * 2, 0);
        }
        self.forward_fast_dct_with_scratch(residual, coeffs, buf)
    }

    pub(crate) fn forward_fast_dct_with_scratch(
        &self,
        residual: &[i32],
        coeffs: &mut [i32],
        scratch: &mut [i32],
    ) -> Result<(), KernelError> {
        if !self.dct_dct || (self.coeff_width() <= 8 && self.coeff_height() <= 8) {
            return forward_simd(self, residual, coeffs);
        }
        self.check_buffers(residual, coeffs)?;
        let len = self.coeff_width() * self.coeff_height();
        let (tmp, pair_buf) = scratch.split_at_mut(len);
        if self.pairs_samples() {
            pair_sum_simd(self, residual, &mut pair_buf[..len]);
            super::encode_simd!(simd => forward_fast_dct_2d(simd, self, &pair_buf[..len], tmp, coeffs));
        } else {
            super::encode_simd!(simd => forward_fast_dct_2d(simd, self, residual, tmp, coeffs));
        }
        Ok(())
    }

    #[inline]
    pub(super) const fn pairs_samples(&self) -> bool {
        self.pair_width || self.pair_height
    }

    /// The coefficient block width (`Min(32, Tx_Width)`).
    pub(crate) fn coeff_width(&self) -> usize {
        1 << self.log2_width
    }

    /// The coefficient block height (`Min(32, Tx_Height)`).
    pub(crate) fn coeff_height(&self) -> usize {
        1 << self.log2_height
    }

    /// The residual block length (`Tx_Width * Tx_Height`).
    pub(crate) fn residual_len(&self) -> usize {
        (self.coeff_width() * self.coeff_height())
            << (u32::from(self.pair_width) + u32::from(self.pair_height))
    }

    /// Validates the buffer lengths against this transform's shape.
    fn check_buffers(&self, residual: &[i32], coeffs: &[i32]) -> Result<(), KernelError> {
        let (w, h) = (self.coeff_width(), self.coeff_height());
        if residual.len() != self.residual_len() {
            return Err(KernelError::buffer_length(
                KernelBuffer::Residual,
                self.residual_len(),
                residual.len(),
            ));
        }
        if coeffs.len() != w * h {
            return Err(KernelError::buffer_length(
                KernelBuffer::Coeffs,
                w * h,
                coeffs.len(),
            ));
        }
        Ok(())
    }

    /// Validates the buffers and returns the transform input: `residual`, or
    /// its `pair_sum` in `scratch` (filled only then) when a side is 64.
    #[cfg(test)]
    fn input<'a>(
        &self,
        residual: &'a [i32],
        coeffs: &[i32],
        scratch: &'a mut Option<[i32; MAX_DIM * MAX_DIM]>,
        pair_sum: fn(&Self, &[i32], &mut [i32]),
    ) -> Result<&'a [i32], KernelError> {
        self.check_buffers(residual, coeffs)?;
        if !self.pair_width && !self.pair_height {
            return Ok(residual);
        }
        let out =
            &mut scratch.insert([0; MAX_DIM * MAX_DIM])[..self.coeff_width() * self.coeff_height()];
        pair_sum(self, residual, out);
        Ok(out)
    }
}

/// Sums each residual sample pair along every 64-sample side into the
/// `coeff_width x coeff_height` block `out`.
#[cfg(test)]
fn pair_sum_scalar(tx: &ForwardTransform2d, residual: &[i32], out: &mut [i32]) {
    let w = tx.coeff_width();
    let px = usize::from(tx.pair_width);
    let py = usize::from(tx.pair_height);
    let stride = w << px;
    for (y, row) in out.chunks_exact_mut(w).enumerate() {
        for (x, slot) in row.iter_mut().enumerate() {
            let mut sum = 0i32;
            for dy in 0..=py {
                for dx in 0..=px {
                    sum = sum.wrapping_add(residual[((y << py) + dy) * stride + (x << px) + dx]);
                }
            }
            *slot = sum;
        }
    }
}

/// Sums row pairs directly when only the height is 64. A 64-sample width
/// also requires adding the even and odd columns.
fn pair_sum_simd(tx: &ForwardTransform2d, residual: &[i32], out: &mut [i32]) {
    let w = tx.coeff_width();
    let h = tx.coeff_height();
    let stride = w << usize::from(tx.pair_width);
    if splot_recon::encode_v4::misc::pair_sum_v4(
        crate::simd_backend(),
        stride,
        (w, h),
        (tx.pair_width, tx.pair_height),
        residual,
        out,
    ) {
        return;
    }
    super::encode_simd!(simd => pair_sum_kernel(simd, tx, residual, out));
}

/// Adds corresponding columns of each source row pair into one output row.
#[inline]
fn sum_row_pairs<S: Simd, V: SimdInt<S, Element = i32>, const W: usize, const L: usize>(
    simd: S,
    residual: &[i32],
    out: &mut [i32],
) {
    let source_rows = residual.as_chunks::<W>().0;
    for ([top, bottom], dst) in source_rows
        .as_chunks::<2>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<W>().0)
    {
        for ((a, b), d) in top
            .as_chunks::<L>()
            .0
            .iter()
            .zip(bottom.as_chunks::<L>().0)
            .zip(dst.as_chunks_mut::<L>().0)
        {
            (V::from_slice(simd, a) + V::from_slice(simd, b)).store_slice(d);
        }
    }
}

#[inline]
fn pair_sum_kernel<S: Simd>(simd: S, tx: &ForwardTransform2d, residual: &[i32], out: &mut [i32]) {
    if !tx.pair_width {
        return match tx.log2_width {
            2 => sum_row_pairs::<S, i32x4<S>, 4, 4>(simd, residual, out),
            3 => sum_row_pairs::<S, i32x8<S>, 8, 8>(simd, residual, out),
            4 => sum_row_pairs::<S, i32x8<S>, 16, 8>(simd, residual, out),
            _ => sum_row_pairs::<S, i32x8<S>, 32, 8>(simd, residual, out),
        };
    }
    if tx.pair_height {
        sum_column_pairs::<S, 2>(simd, residual, out);
    } else {
        sum_column_pairs::<S, 1>(simd, residual, out);
    }
}

/// Reduces the adjacent columns of a 64-wide row, also adding the second
/// source row when the height is 64.
#[inline]
fn sum_column_pairs<S: Simd, const ROWS: usize>(simd: S, residual: &[i32], out: &mut [i32]) {
    let source_rows = residual.as_chunks::<64>().0;
    for (rows, dst) in source_rows
        .as_chunks::<ROWS>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<32>().0)
    {
        for (i, dst) in dst.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let at = i * 16;
            let load = |offset| {
                let first = i32x8::from_slice(simd, &rows[0][offset..offset + 8]);
                if ROWS == 2 {
                    first + i32x8::from_slice(simd, &rows[1][offset..offset + 8])
                } else {
                    first
                }
            };
            let (even, odd) = load(at).deinterleave(load(at + 8));
            (even + odd).store_slice(dst);
        }
    }
}

#[cfg(test)]
fn round_shift(value: i32, shift: u32) -> i32 {
    if shift == 0 {
        value
    } else {
        value.wrapping_add(1 << (shift - 1)) >> shift
    }
}

#[cfg(test)]
pub(super) fn forward_scalar(
    tx: &ForwardTransform2d,
    residual: &[i32],
    coeffs: &mut [i32],
) -> Result<(), KernelError> {
    let mut scratch = None;
    let input = tx.input(residual, coeffs, &mut scratch, pair_sum_scalar)?;
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    let mut tmp = [0i32; MAX_DIM * MAX_DIM];
    for (x_row, t_row) in input.chunks_exact(w).zip(tmp.chunks_exact_mut(w)) {
        for (k, slot) in t_row.iter_mut().enumerate() {
            let mut sum = 0i32;
            for (x, &sample) in x_row.iter().enumerate() {
                sum = sum.wrapping_add(sample.wrapping_mul(tx.row.raw[x * w + k]));
            }
            *slot = round_shift(sum, tx.row_shift);
        }
    }
    for (i, c_row) in coeffs.chunks_exact_mut(w).enumerate() {
        for (k, slot) in c_row.iter_mut().enumerate() {
            let mut sum = 0i32;
            for y in 0..h {
                sum = sum.wrapping_add(tx.col.raw[y * h + i].wrapping_mul(tmp[y * w + k]));
            }
            *slot = round_shift(sum, tx.col_shift);
        }
    }
    Ok(())
}

std::thread_local! {
    /// Pair-sum scratch buffer for 64-sided forward transforms, kept off the
    /// stack of common 4x4..32x32 calls.
    static PAIR_SCRATCH: core::cell::Cell<Vec<i32>> = const { core::cell::Cell::new(Vec::new()) };
    /// Symmetric-transform scratch buffer reused across calls without zeroing.
    static SYM_SCRATCH: core::cell::Cell<Vec<i32>> = const { core::cell::Cell::new(Vec::new()) };
}

pub(super) fn forward_simd(
    tx: &ForwardTransform2d,
    residual: &[i32],
    coeffs: &mut [i32],
) -> Result<(), KernelError> {
    tx.check_buffers(residual, coeffs)?;
    if tx.pairs_samples() {
        forward_paired_simd(tx, residual, coeffs);
    } else {
        super::encode_simd!(simd => forward_kernel(simd, tx, residual, coeffs));
    }
    Ok(())
}

fn forward_paired_simd(tx: &ForwardTransform2d, residual: &[i32], coeffs: &mut [i32]) {
    let mut scratch = PAIR_SCRATCH.take();
    let len = tx.coeff_width() * tx.coeff_height();
    if scratch.len() < len {
        scratch.resize(len, 0);
    }
    pair_sum_simd(tx, residual, &mut scratch[..len]);
    super::encode_simd!(simd => forward_kernel(simd, tx, &scratch[..len], coeffs));
    PAIR_SCRATCH.set(scratch);
}

#[inline]
const fn round_offset(shift: u32) -> i32 {
    if shift == 0 { 0 } else { 1 << (shift - 1) }
}

/// Output placement and rounding shift for one 1D weighted block.
#[derive(Clone, Copy)]
struct BlockOut {
    base: usize,
    step: usize,
    round: i32,
    shift: u32,
}

impl BlockOut {
    #[inline]
    const fn new(base: usize, step: usize, round: i32, shift: u32) -> Self {
        Self {
            base,
            step,
            round,
            shift,
        }
    }
}

#[inline]
fn dot_fixed<S: Simd, V: SimdInt<S, Element = i32>, const N: usize, const M: usize>(
    xs: &[V; M],
    weights: [&[i32; M]; N],
) -> [V; N] {
    let mut acc_a: [V; N] = core::array::from_fn(|j| xs[0] * weights[j][0]);
    if M >= 8 {
        let mut acc_b: [V; N] = core::array::from_fn(|j| xs[1] * weights[j][1]);
        let mut i = 2;
        while i + 1 < M {
            let xa = xs[i];
            let xb = xs[i + 1];
            for j in 0..N {
                acc_a[j] += xa * weights[j][i];
                acc_b[j] += xb * weights[j][i + 1];
            }
            i += 2;
        }
        if i < M {
            let x = xs[i];
            for j in 0..N {
                acc_a[j] += x * weights[j][i];
            }
        }
        return core::array::from_fn(|j| acc_a[j] + acc_b[j]);
    }
    let mut i = 1;
    while i < M {
        let x = xs[i];
        for j in 0..N {
            acc_a[j] += x * weights[j][i];
        }
        i += 1;
    }
    acc_a
}

#[inline]
fn apply_fixed<S: Simd, V: SimdInt<S, Element = i32>, const M: usize>(
    xs: &[V; M],
    weights: &[i32],
    out: &mut [V],
    spec: BlockOut,
) {
    let rows = weights.as_chunks::<M>().0;
    let mut k = spec.base;
    if M <= 8 {
        let (quads, rest) = rows.as_chunks::<4>();
        for [w0, w1, w2, w3] in quads {
            let [acc0, acc1, acc2, acc3] = dot_fixed(xs, [w0, w1, w2, w3]);
            let last = k + spec.step * 3;
            if let Some(slice) = out.get_mut(..=last) {
                slice[k] = (acc0 + spec.round) >> spec.shift;
                slice[k + spec.step] = (acc1 + spec.round) >> spec.shift;
                slice[k + spec.step * 2] = (acc2 + spec.round) >> spec.shift;
                slice[last] = (acc3 + spec.round) >> spec.shift;
            } else {
                if let Some(slot) = out.get_mut(k) {
                    *slot = (acc0 + spec.round) >> spec.shift;
                }
                if let Some(slot) = out.get_mut(k + spec.step) {
                    *slot = (acc1 + spec.round) >> spec.shift;
                }
                if let Some(slot) = out.get_mut(k + spec.step * 2) {
                    *slot = (acc2 + spec.round) >> spec.shift;
                }
            }
            k += spec.step * 4;
        }
        for [w0, w1] in rest.as_chunks::<2>().0 {
            let [acc0, acc1] = dot_fixed(xs, [w0, w1]);
            if let Some(slot) = out.get_mut(k) {
                *slot = (acc0 + spec.round) >> spec.shift;
            }
            if let Some(slot) = out.get_mut(k + spec.step) {
                *slot = (acc1 + spec.round) >> spec.shift;
            }
            k += spec.step * 2;
        }
    } else {
        for [w0, w1] in rows.as_chunks::<2>().0 {
            let [acc0, acc1] = dot_fixed(xs, [w0, w1]);
            if let Some(slot) = out.get_mut(k) {
                *slot = (acc0 + spec.round) >> spec.shift;
            }
            if let Some(slot) = out.get_mut(k + spec.step) {
                *slot = (acc1 + spec.round) >> spec.shift;
            }
            k += spec.step * 2;
        }
    }
}

/// Applies one dense weight block of side `xs.len()` to `xs`, storing rounded
/// results into `out` according to `spec`.
#[inline]
fn apply_weighted_block<S: Simd, V: SimdInt<S, Element = i32>>(
    simd: S,
    xs: &[V],
    weights: &[i32],
    out: &mut [V],
    spec: BlockOut,
) {
    let m = xs.len();
    match m {
        1 => {
            if let (Some(&x0), Some(&w0), Some(slot)) =
                (xs.first(), weights.first(), out.get_mut(spec.base))
            {
                *slot = (x0 * w0 + spec.round) >> spec.shift;
            }
        }
        2 => {
            if let Ok(a) = <&[V; 2]>::try_from(xs) {
                apply_fixed(a, weights, out, spec);
            }
        }
        4 => {
            if let Ok(a) = <&[V; 4]>::try_from(xs) {
                apply_fixed(a, weights, out, spec);
            }
        }
        8 => {
            if let Ok(a) = <&[V; 8]>::try_from(xs) {
                apply_fixed(a, weights, out, spec);
            }
        }
        16 => {
            if let Ok(a) = <&[V; 16]>::try_from(xs) {
                apply_fixed(a, weights, out, spec);
            }
        }
        32 => {
            if let Ok(a) = <&[V; 32]>::try_from(xs) {
                apply_fixed(a, weights, out, spec);
            }
        }
        _ => {
            for (j, w) in weights.chunks_exact(m).enumerate() {
                let mut acc = V::splat(simd, 0);
                for (&x, &coeff) in xs.iter().zip(w) {
                    acc += x * coeff;
                }
                if let Some(slot) = out.get_mut(spec.base + j * spec.step) {
                    *slot = (acc + spec.round) >> spec.shift;
                }
            }
        }
    }
}

/// Straight-line 4-point recursive even/odd symmetric 1D transform.
#[inline]
fn transform_1d_sym4<S: Simd, V: SimdInt<S, Element = i32>>(
    vals: &[V; 4],
    w: &[i32; 6],
    out: &mut [V; 4],
    round: i32,
    shift: u32,
) {
    let (e0, o0) = (vals[0] + vals[3], vals[0] - vals[3]);
    let (e1, o1) = (vals[1] + vals[2], vals[1] - vals[2]);
    out[0] = ((e0 + e1) * w[5] + round) >> shift;
    out[1] = (o1 * w[0] + o0 * w[1] + round) >> shift;
    out[2] = ((e0 - e1) * w[4] + round) >> shift;
    out[3] = (o1 * w[2] + o0 * w[3] + round) >> shift;
}

/// Recursive in-place even/odd symmetric 1D transform across parallel lanes.
#[inline]
fn transform_1d_symmetric<S: Simd, V: SimdInt<S, Element = i32>>(
    simd: S,
    vals: &mut [V],
    out: &mut [V],
    levels: u32,
    weights: &[i32],
    round: i32,
    shift: u32,
) {
    if levels == 2
        && let (Ok(v4), Ok(w6), Ok(o4)) = (
            <&[V; 4]>::try_from(&*vals),
            <&[i32; 6]>::try_from(weights),
            <&mut [V; 4]>::try_from(&mut *out),
        )
    {
        return transform_1d_sym4(v4, w6, o4, round, shift);
    }
    let n = vals.len();
    let mut w_off = 0;
    for l in 0..levels {
        let len = n >> l;
        let half = len >> 1;
        for x in 0..half {
            let (a, b) = (vals[x], vals[len - 1 - x]);
            vals[x] = a + b;
            vals[len - 1 - x] = a - b;
        }
        let block_len = half * half;
        if let Some(w) = weights.get(w_off..w_off + block_len) {
            let spec = BlockOut::new(1 << l, 2 << l, round, shift);
            apply_weighted_block(simd, &vals[half..len], w, out, spec);
        }
        w_off += block_len;
    }
    let rem = n >> levels;
    if let Some(w) = weights.get(w_off..w_off + rem * rem) {
        let spec = BlockOut::new(0, 1 << levels, round, shift);
        apply_weighted_block(simd, &vals[..rem], w, out, spec);
    }
}

/// Applies one 1D forward matrix across `vals` into `out` using the matrix's
/// verified diagonal, symmetric, or dense plan.
#[inline]
fn transform_1d<S: Simd, V: SimdInt<S, Element = i32>>(
    simd: S,
    matrix: &ForwardMatrix,
    vals: &mut [V],
    out: &mut [V],
    round: i32,
    shift: u32,
) {
    match &matrix.plan {
        MatrixPlan::Diagonal(scale) => {
            let scale = *scale;
            for (dst, &src) in out.iter_mut().zip(vals.iter()) {
                *dst = (src * scale + round) >> shift;
            }
        }
        MatrixPlan::Symmetric { levels, weights } => {
            transform_1d_symmetric(simd, vals, out, *levels, weights, round, shift);
        }
        MatrixPlan::Dense { transposed } => {
            apply_weighted_block(
                simd,
                vals,
                transposed,
                out,
                BlockOut::new(0, 1, round, shift),
            );
        }
    }
}

/// Runs `f` with two stack vector buffers sized to `len` (`4, 8, 16, 32`) to
/// avoid zero-initializing unused `MAX_DIM` lanes on small blocks.
#[inline]
fn with_vec_pair<S: Simd, V: SimdInt<S, Element = i32>>(
    simd: S,
    len: usize,
    f: impl FnOnce(&mut [V], &mut [V]),
) {
    let z = V::splat(simd, 0);
    match len {
        4 => f(&mut [z; 4], &mut [z; 4]),
        8 => f(&mut [z; 8], &mut [z; 8]),
        16 => f(&mut [z; 16], &mut [z; 16]),
        _ => f(&mut [z; MAX_DIM][..len], &mut [z; MAX_DIM][..len]),
    }
}

#[inline]
fn load_block4<S: Simd>(simd: S, rows: &[i32], w: usize, col: usize) -> [i32x4<S>; 4] {
    transpose4(core::array::from_fn(|r| {
        i32x4::from_slice(simd, &rows[r * w + col..r * w + col + 4])
    }))
}

#[inline]
fn store_block4<S: Simd>(cols: [i32x4<S>; 4], rows: &mut [i32], w: usize, col: usize) {
    for (r, v) in transpose4(cols).into_iter().enumerate() {
        v.store_slice(&mut rows[r * w + col..r * w + col + 4]);
    }
}

#[inline]
fn transpose8<S: Simd>(rows: [i32x8<S>; 8]) -> [i32x8<S>; 8] {
    let s = rows.map(SimdSplit::split);
    let tl = transpose4([s[0].0, s[1].0, s[2].0, s[3].0]);
    let tr = transpose4([s[0].1, s[1].1, s[2].1, s[3].1]);
    let bl = transpose4([s[4].0, s[5].0, s[6].0, s[7].0]);
    let br = transpose4([s[4].1, s[5].1, s[6].1, s[7].1]);
    core::array::from_fn(|i| {
        if i < 4 {
            tl[i].combine(bl[i])
        } else {
            tr[i - 4].combine(br[i - 4])
        }
    })
}

/// Register-resident square 2D forward transform for 4x4 and 8x8 blocks with a
/// symmetric row matrix.
#[inline]
fn forward_square_in_reg<S: Simd, V: SimdInt<S, Element = i32>, const N: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    coeffs: &mut [i32],
    transpose: fn([V; N]) -> [V; N],
) {
    let (row_round, col_round) = (round_offset(tx.row_shift), round_offset(tx.col_shift));
    let mut rows = transpose(core::array::from_fn(|r| {
        V::from_slice(simd, &input[r * N..r * N + N])
    }));
    let mut mid = [V::splat(simd, 0); N];
    transform_1d(simd, tx.row, &mut rows, &mut mid, row_round, tx.row_shift);
    let mut cols = transpose(mid);
    let mut out = [V::splat(simd, 0); N];
    transform_1d(simd, tx.col, &mut cols, &mut out, col_round, tx.col_shift);
    for (dst, v) in coeffs.chunks_exact_mut(N).zip(out) {
        v.store_slice(dst);
    }
}

#[inline]
fn row_pass_symmetric<S: Simd, V: SimdInt<S, Element = i32>, const L: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    dst: &mut [i32],
    col_diag: Option<i32>,
    load: impl Fn(S, &[i32], usize, &mut [V]),
    store: impl Fn(&[V], &mut [i32], usize),
) {
    let w = tx.coeff_width();
    let (row_round, col_round) = (round_offset(tx.row_shift), round_offset(tx.col_shift));
    with_vec_pair::<S, V>(simd, w, |vals, out| {
        for (in_strip, out_strip) in input.chunks_exact(L * w).zip(dst.chunks_exact_mut(L * w)) {
            load(simd, in_strip, w, vals);
            transform_1d(simd, tx.row, vals, out, row_round, tx.row_shift);
            if let Some(scale) = col_diag {
                for v in out.iter_mut() {
                    *v = (*v * scale + col_round) >> tx.col_shift;
                }
            }
            store(out, out_strip, w);
        }
    });
}

#[inline]
fn run_symmetric_row<S: Simd>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    dst: &mut [i32],
    col_diag: Option<i32>,
) {
    if tx.coeff_height() == 4 || tx.coeff_width() >= 32 {
        row_pass_symmetric::<S, i32x4<S>, 4>(
            simd,
            tx,
            input,
            dst,
            col_diag,
            |s, rows, w, out| {
                for (c, slot) in out.chunks_exact_mut(4).enumerate() {
                    slot.copy_from_slice(&load_block4(s, rows, w, c * 4));
                }
            },
            |src, rows, w| {
                for (c, cols) in src.as_chunks::<4>().0.iter().enumerate() {
                    store_block4(*cols, rows, w, c * 4);
                }
            },
        );
    } else {
        row_pass_symmetric::<S, i32x8<S>, 8>(
            simd,
            tx,
            input,
            dst,
            col_diag,
            |s, rows, w, out| {
                let (top, bot) = rows.split_at(4 * w);
                for (c, slot) in out.chunks_exact_mut(4).enumerate() {
                    let (a, b) = (load_block4(s, top, w, c * 4), load_block4(s, bot, w, c * 4));
                    for k in 0..4 {
                        slot[k] = a[k].combine(b[k]);
                    }
                }
            },
            |src, rows, w| {
                let (top, bot) = rows.split_at_mut(4 * w);
                for (c, cols) in src.as_chunks::<4>().0.iter().enumerate() {
                    let split = cols.map(SimdSplit::split);
                    store_block4(split.map(|(lo, _)| lo), top, w, c * 4);
                    store_block4(split.map(|(_, hi)| hi), bot, w, c * 4);
                }
            },
        );
    }
}

/// Runs the column pass across each `L`-column strip after `fill_strip` fills
/// the `h` row vectors for that strip.
#[inline]
fn run_col_strips<S: Simd, V: SimdInt<S, Element = i32>, const L: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    coeffs: &mut [i32],
    fill_strip: impl Fn(usize, &mut [V]),
) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    let col_round = round_offset(tx.col_shift);
    with_vec_pair::<S, V>(simd, h, |col_in, col_out| {
        for strip in (0..w).step_by(L) {
            fill_strip(strip, col_in);
            transform_1d(simd, tx.col, col_in, col_out, col_round, tx.col_shift);
            for (out_row, &v) in coeffs.chunks_exact_mut(w).zip(col_out.iter()) {
                v.store_slice(&mut out_row[strip..strip + L]);
            }
        }
    });
}

#[inline]
fn col_pass_tmp<S: Simd, V: SimdInt<S, Element = i32>, const L: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    tmp: &[i32],
    coeffs: &mut [i32],
) {
    let w = tx.coeff_width();
    run_col_strips::<S, V, L>(simd, tx, coeffs, |strip, col_in| {
        for (slot, row) in col_in.iter_mut().zip(tmp.chunks_exact(w)) {
            *slot = V::from_slice(simd, &row[strip..strip + L]);
        }
    });
}

#[inline]
fn forward_symmetric_with_tmp<S: Simd>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    tmp: &mut [i32],
    coeffs: &mut [i32],
) {
    run_symmetric_row(simd, tx, input, tmp, None);
    if tx.coeff_width() == 4 || tx.coeff_height() >= 32 {
        col_pass_tmp::<S, i32x4<S>, 4>(simd, tx, tmp, coeffs);
    } else {
        col_pass_tmp::<S, i32x8<S>, 8>(simd, tx, tmp, coeffs);
    }
}

#[inline]
fn forward_kernel<S: Simd>(simd: S, tx: &ForwardTransform2d, input: &[i32], coeffs: &mut [i32]) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    if let (MatrixPlan::Diagonal(rs), MatrixPlan::Diagonal(cs)) = (&tx.row.plan, &tx.col.plan) {
        let (row_round, col_round) = (round_offset(tx.row_shift), round_offset(tx.col_shift));
        for (src, dst) in input.chunks_exact(8).zip(coeffs.chunks_exact_mut(8)) {
            let v = (i32x8::from_slice(simd, src) * *rs + row_round) >> tx.row_shift;
            ((v * *cs + col_round) >> tx.col_shift).store_slice(dst);
        }
        return;
    }
    if matches!(tx.row.plan, MatrixPlan::Symmetric { .. }) {
        if w == 4 && h == 4 {
            return forward_square_in_reg::<S, i32x4<S>, 4>(simd, tx, input, coeffs, transpose4);
        }
        if w == 8 && h == 8 {
            return forward_square_in_reg::<S, i32x8<S>, 8>(simd, tx, input, coeffs, transpose8);
        }
        if let MatrixPlan::Diagonal(scale) = tx.col.plan {
            return run_symmetric_row(simd, tx, input, coeffs, Some(scale));
        }
        let mut tmp = SYM_SCRATCH.take();
        if tmp.len() < w * h {
            tmp.resize(MAX_DIM * MAX_DIM, 0);
        }
        forward_symmetric_with_tmp(simd, tx, input, &mut tmp[..w * h], coeffs);
        SYM_SCRATCH.set(tmp);
        return;
    }
    if w == 4 {
        forward_lanes::<S, i32x4<S>, 4>(simd, tx, input, coeffs);
    } else {
        forward_lanes::<S, i32x8<S>, 8>(simd, tx, input, coeffs);
    }
}

/// Both passes over each `L`-column strip for diagonal or dense row matrices,
/// followed by the verified 1D column plan on the `h` row vectors.
#[inline]
fn forward_lanes<S: Simd, V: SimdInt<S, Element = i32>, const L: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    coeffs: &mut [i32],
) {
    let w = tx.coeff_width();
    let row_round = round_offset(tx.row_shift);
    run_col_strips::<S, V, L>(simd, tx, coeffs, |strip, tmp| {
        if let MatrixPlan::Diagonal(scale) = tx.row.plan {
            for (slot, x_row) in tmp.iter_mut().zip(input.chunks_exact(w)) {
                *slot = (V::from_slice(simd, &x_row[strip..strip + L]) * scale + row_round)
                    >> tx.row_shift;
            }
        } else {
            for (slot, x_row) in tmp.iter_mut().zip(input.chunks_exact(w)) {
                let mut acc = V::splat(simd, 0);
                for (&sample, m_row) in x_row.iter().zip(tx.row.raw.chunks_exact(w)) {
                    acc += V::from_slice(simd, &m_row[strip..strip + L]) * sample;
                }
                *slot = (acc + row_round) >> tx.row_shift;
            }
        }
    });
}

/// The lossless forward transform of a row-major 4x4 `residual` into the
/// `levels` that the § 7.15.2.2 inverse Walsh-Hadamard transform (rows with
/// shift 3, then columns) maps back to `residual` exactly at `base_q_idx` 0,
/// where § 7.14.4 dequantizes a level `l` to `8 * l`. Each 1D pass undoes the
/// lifting steps of the inverse in reverse order. With a `dpcm` direction it
/// transforms the differences to the previous sample along it, which the
/// § 7.14.4 cumulative sum after the inverse transform maps back.
pub(crate) fn forward_lossless_4x4(
    residual: &[i32; 16],
    dpcm: Option<splot_recon::DpcmDirection>,
) -> [i32; 16] {
    super::encode_simd!(simd => walsh_hadamard_kernel(simd, residual, dpcm))
}

/// [`forward_lossless_4x4`]: the column pass runs on the four row vectors at
/// once, the row pass on their transpose.
#[inline]
fn walsh_hadamard_kernel<S: Simd>(
    simd: S,
    residual: &[i32; 16],
    dpcm: Option<splot_recon::DpcmDirection>,
) -> [i32; 16] {
    let fwd = |[r0, r1, r2, r3]: [i32x4<S>; 4]| {
        let (a, d) = (r0 + r1, r3 - r2);
        let e = (a - d) >> 1;
        let (s1, s3) = (e - r2, e - r1);
        [a - s1, s1, d + s3, s3]
    };
    let down = |[r0, r1, r2, r3]: [i32x4<S>; 4]| [r0, r1 - r0, r2 - r1, r3 - r2];
    let mut rows = core::array::from_fn(|r| i32x4::from_slice(simd, &residual[4 * r..4 * r + 4]));
    rows = match dpcm {
        None => rows,
        Some(splot_recon::DpcmDirection::Vertical) => down(rows),
        Some(splot_recon::DpcmDirection::Horizontal) => transpose4(down(transpose4(rows))),
    };
    let out = transpose4(fwd(transpose4(fwd(rows))));
    let mut levels = [0; 16];
    for (dst, v) in levels.chunks_exact_mut(4).zip(out) {
        v.store_slice(dst);
    }
    levels
}

#[inline]
fn dct_ii_4<S: Simd, V: SimdInt<S, Element = i32>>(v: &mut [V], rot: &[(i32, i32); 15]) {
    let e0 = v[0] + v[3];
    let e1 = v[1] + v[2];
    let d0 = v[0] - v[3];
    let d1 = v[1] - v[2];
    let (c, s) = rot[0];
    v[0] = e0 + e1;
    v[2] = ((e0 - e1) * 2896 + 2048) >> 12;
    v[1] = (d0 * c + d1 * s + 2048) >> 12;
    v[3] = (d0 * s - d1 * c + 2048) >> 12;
}

#[inline]
fn dct_ii_8_core<S: Simd, V: SimdInt<S, Element = i32> + core::ops::Neg<Output = V>>(
    mut v: [V; 8],
    rot: &[(i32, i32); 15],
) -> [V; 8] {
    for i in 0..4 {
        let (a, b) = (v[i], v[7 - i]);
        v[i] = a + b;
        v[7 - i] = a - b;
    }
    dct_ii_4(&mut v[..4], rot);
    let (c0, s0) = rot[1];
    let p0 = (v[7] * c0 + v[4] * s0 + 2048) >> 12;
    let q0 = (v[4] * c0 - v[7] * s0 + 2048) >> 12;
    let (c1, s1) = rot[2];
    let p1 = (v[6] * c1 + v[5] * s1 + 2048) >> 12;
    let q1 = -((v[5] * c1 - v[6] * s1 + 2048) >> 12);
    let (op0, op1) = (p0 + p1, ((p0 - p1) * 2896 + 2048) >> 12);
    let (oq0, oq1) = (q0 + q1, ((q0 - q1) * 2896 + 2048) >> 12);
    [v[0], op0, v[1], op1 - oq1, v[2], op1 + oq1, v[3], -oq0]
}

#[inline]
fn dct_ii_16_core<S: Simd, V: SimdInt<S, Element = i32> + core::ops::Neg<Output = V>>(
    vals: &mut [V],
    rot: &[(i32, i32); 15],
) -> [V; 16] {
    for i in 0..8 {
        let (left, right) = (vals[i], vals[15 - i]);
        vals[i] = left + right;
        vals[15 - i] = left - right;
    }
    let even = dct_ii_8_core(
        [
            vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], vals[6], vals[7],
        ],
        rot,
    );
    let mut odd_p = [vals[0]; 4];
    let mut odd_q = [vals[0]; 4];
    for k in 0..4 {
        let (d0, d1) = (vals[15 - k], vals[8 + k]);
        let (cos, sin) = rot[3 + k];
        odd_p[k] = (d0 * cos + d1 * sin + 2048) >> 12;
        let qk = (d1 * cos - d0 * sin + 2048) >> 12;
        odd_q[k] = if (k & 1) != 0 { -qk } else { qk };
    }
    dct_ii_4(&mut odd_p, rot);
    dct_ii_4(&mut odd_q, rot);
    [
        even[0],
        odd_p[0],
        even[1],
        odd_p[1] - odd_q[3],
        even[2],
        odd_p[1] + odd_q[3],
        even[3],
        odd_p[2] - odd_q[2],
        even[4],
        odd_p[2] + odd_q[2],
        even[5],
        odd_p[3] - odd_q[1],
        even[6],
        odd_p[3] + odd_q[1],
        even[7],
        -odd_q[0],
    ]
}

#[inline]
fn dct_ii_32_scaled<S: Simd, V: SimdInt<S, Element = i32> + core::ops::Neg<Output = V>>(
    vals: &mut [V],
    out: &mut [V],
    dc_scale: i32,
    ac_scale: i32,
    round: i32,
    shift: u32,
    rot: &[(i32, i32); 15],
) {
    for i in 0..16 {
        let (left, right) = (vals[i], vals[31 - i]);
        vals[i] = left + right;
        vals[31 - i] = left - right;
    }
    let even = dct_ii_16_core(&mut vals[..16], rot);
    let mut odd_p = [vals[0]; 8];
    let mut odd_q = [vals[0]; 8];
    for k in 0..8 {
        let (d0, d1) = (vals[31 - k], vals[16 + k]);
        let (cos, sin) = rot[7 + k];
        odd_p[k] = (d0 * cos + d1 * sin + 2048) >> 12;
        let qk = (d1 * cos - d0 * sin + 2048) >> 12;
        odd_q[k] = if (k & 1) != 0 { -qk } else { qk };
    }
    let odd_p = dct_ii_8_core(odd_p, rot);
    let odd_q = dct_ii_8_core(odd_q, rot);
    out[0] = (even[0] * dc_scale + round) >> shift;
    for i in 1..16 {
        out[2 * i] = (even[i] * ac_scale + round) >> shift;
    }
    out[1] = (odd_p[0] * ac_scale + round) >> shift;
    for idx in 1..8 {
        let qm = odd_q[8 - idx];
        out[4 * idx - 1] = ((odd_p[idx] - qm) * ac_scale + round) >> shift;
        out[4 * idx + 1] = ((odd_p[idx] + qm) * ac_scale + round) >> shift;
    }
    out[31] = ((-odd_q[0]) * ac_scale + round) >> shift;
}

#[inline]
fn fast_dct_1d<S: Simd, V: SimdInt<S, Element = i32> + core::ops::Neg<Output = V>>(
    simd: S,
    matrix: &ForwardMatrix,
    vals: &mut [V],
    out: &mut [V],
    round: i32,
    shift: u32,
    rot: &[(i32, i32); 15],
) {
    let n = vals.len();
    if n <= 8 {
        transform_1d(simd, matrix, vals, out, round, shift);
        return;
    }
    let dc_scale = matrix.raw[0];
    let ac_scale = ((i64::from(dc_scale) * 5793 + 2048) >> 12) as i32;
    if n == 16 {
        let d = dct_ii_16_core(vals, rot);
        out[0] = (d[0] * dc_scale + round) >> shift;
        for (dst, &src) in out[1..16].iter_mut().zip(&d[1..16]) {
            *dst = (src * ac_scale + round) >> shift;
        }
        return;
    }
    dct_ii_32_scaled(vals, out, dc_scale, ac_scale, round, shift, rot);
}

#[inline]
fn forward_fast_dct_2d_with_tmp<S: Simd, const N: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    tmp_slice: &mut [i32],
    coeffs: &mut [i32],
) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    let rot = &*GIVENS_ROT;
    let (row_round, col_round) = (round_offset(tx.row_shift), round_offset(tx.col_shift));
    if h >= 8 {
        let mut row_vals = [i32x8::splat(simd, 0); N];
        let mut row_out = [i32x8::splat(simd, 0); N];
        for (in_strip, out_strip) in input
            .chunks_exact(8 * w)
            .zip(tmp_slice.chunks_exact_mut(8 * w))
        {
            let (in_top, in_bot) = in_strip.split_at(4 * w);
            for (c, slot) in row_vals[..w].chunks_exact_mut(4).enumerate() {
                let (a, b) = (
                    load_block4(simd, in_top, w, c * 4),
                    load_block4(simd, in_bot, w, c * 4),
                );
                for k in 0..4 {
                    slot[k] = a[k].combine(b[k]);
                }
            }
            fast_dct_1d(
                simd,
                tx.row,
                &mut row_vals[..w],
                &mut row_out[..w],
                row_round,
                tx.row_shift,
                rot,
            );
            let (out_top, out_bot) = out_strip.split_at_mut(4 * w);
            for (c, cols) in row_out[..w].as_chunks::<4>().0.iter().enumerate() {
                let split = cols.map(SimdSplit::split);
                store_block4(split.map(|(lo, _)| lo), out_top, w, c * 4);
                store_block4(split.map(|(_, hi)| hi), out_bot, w, c * 4);
            }
        }
    } else {
        let mut row_vals = [i32x4::splat(simd, 0); N];
        let mut row_out = [i32x4::splat(simd, 0); N];
        for (in_strip, out_strip) in input
            .chunks_exact(4 * w)
            .zip(tmp_slice.chunks_exact_mut(4 * w))
        {
            for (c, slot) in row_vals[..w].chunks_exact_mut(4).enumerate() {
                slot.copy_from_slice(&load_block4(simd, in_strip, w, c * 4));
            }
            fast_dct_1d(
                simd,
                tx.row,
                &mut row_vals[..w],
                &mut row_out[..w],
                row_round,
                tx.row_shift,
                rot,
            );
            for (c, cols) in row_out[..w].as_chunks::<4>().0.iter().enumerate() {
                store_block4(*cols, out_strip, w, c * 4);
            }
        }
    }
    if w >= 8 {
        let mut col_vals = [i32x8::splat(simd, 0); N];
        let mut col_out = [i32x8::splat(simd, 0); N];
        for strip in (0..w).step_by(8) {
            for (slot, row) in col_vals[..h].iter_mut().zip(tmp_slice.chunks_exact(w)) {
                *slot = i32x8::from_slice(simd, &row[strip..strip + 8]);
            }
            fast_dct_1d(
                simd,
                tx.col,
                &mut col_vals[..h],
                &mut col_out[..h],
                col_round,
                tx.col_shift,
                rot,
            );
            for (out_row, &v) in coeffs.chunks_exact_mut(w).zip(&col_out[..h]) {
                v.store_slice(&mut out_row[strip..strip + 8]);
            }
        }
    } else {
        let mut col_vals = [i32x4::splat(simd, 0); N];
        let mut col_out = [i32x4::splat(simd, 0); N];
        for strip in (0..w).step_by(4) {
            for (slot, row) in col_vals[..h].iter_mut().zip(tmp_slice.chunks_exact(w)) {
                *slot = i32x4::from_slice(simd, &row[strip..strip + 4]);
            }
            fast_dct_1d(
                simd,
                tx.col,
                &mut col_vals[..h],
                &mut col_out[..h],
                col_round,
                tx.col_shift,
                rot,
            );
            for (out_row, &v) in coeffs.chunks_exact_mut(w).zip(&col_out[..h]) {
                v.store_slice(&mut out_row[strip..strip + 4]);
            }
        }
    }
}

#[inline]
fn forward_fast_dct_2d<S: Simd>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    tmp: &mut [i32],
    coeffs: &mut [i32],
) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    if w <= 16 && h <= 16 {
        forward_fast_dct_2d_with_tmp::<S, 16>(simd, tx, input, tmp, coeffs);
    } else {
        forward_fast_dct_2d_with_tmp::<S, 32>(simd, tx, input, tmp, coeffs);
    }
}

#[cfg(test)]
#[path = "forward_transform_tests.rs"]
mod tests;
