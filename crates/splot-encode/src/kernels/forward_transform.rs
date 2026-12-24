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

use fearless_simd::{Simd, SimdBase, SimdCombine, SimdInt, SimdInto as _, SimdSplit, i32x4, i32x8};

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
    /// DCT matrix, even/odd symmetric at each length down to 2, with packed
    /// per-level dot-product weights.
    Symmetric { weights: Weights },
    /// General matrix with column-major weights (`transposed[k * n + x] = m[x * n + k]`).
    Dense { transposed: Weights },
}

/// The weights of dot products, one after the other.
#[derive(Debug)]
struct Weights {
    each: Box<[i32]>,
    /// Two weights in each entry, in 16 bits each, for [`Lanes::pair_dot`].
    #[cfg(target_arch = "x86_64")]
    pairs: Box<[i32]>,
}

impl From<Vec<i32>> for Weights {
    fn from(each: Vec<i32>) -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            pairs: (each.chunks(2))
                .map(|w| w[0] & 0xffff | w.get(1).map_or(0, |w| w << 16))
                .collect(),
            each: each.into(),
        }
    }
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
            let n = 1usize << log2n;
            let matrix = invert(inverse_matrix(kind, log2n), n);
            for rescale in [1.0, 4096.0 / 2896.0] {
                let scale = f64::from(1u32 << (12 + EXTRA_BITS)) * n as f64 * rescale;
                let raw: Box<[i32]> = matrix.iter().map(|v| (v * scale).round() as i32).collect();
                let plan = classify_matrix(&raw, n, log2n);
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
    if symmetric_levels(m, n, log2n) == log2n {
        return MatrixPlan::Symmetric {
            weights: pack_symmetric_weights(m, n, log2n),
        };
    }
    let mut transposed = vec![0; n * n];
    for k in 0..n {
        for x in 0..n {
            transposed[k * n + x] = m[x * n + k];
        }
    }
    MatrixPlan::Dense {
        transposed: transposed.into(),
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
fn pack_symmetric_weights(m: &[i32], n: usize, levels: u32) -> Weights {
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
    weights.into()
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
    row_shift: Shift,
    col_shift: Shift,
}

impl ForwardTransform2d {
    /// The forward transform for an original `2^log2_width x 2^log2_height`
    /// block whose decoder pass types are `row_type` / `col_type` (the
    /// § 7.15.4.1 `get_transform_1d_type` results) at `bit_depth`.
    ///
    /// # Errors
    /// Returns [`KernelError::InvalidTransformShape`] if the shape is not one of
    /// the AV2 `TX_SIZES_ALL` shapes.
    #[expect(
        clippy::inline_always,
        reason = "measured: each coded block makes a transform, and the call costs more than the body"
    )]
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
            row_shift: Shift::new(row_shift),
            col_shift: Shift::new(total - row_shift),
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
fn round_shift(value: i32, shift: Shift) -> i32 {
    if shift.bits == 0 {
        value
    } else {
        value.wrapping_add(1 << (shift.bits - 1)) >> shift.bits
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

/// A division by `2^bits`, rounded to the nearest integer and up from a half.
#[derive(Clone, Copy, Debug)]
struct Shift {
    bits: u32,
    offset: i32,
}

impl Shift {
    const fn new(bits: u32) -> Self {
        let offset = 1 << bits >> 1;
        Self { bits, offset }
    }
}

/// The sum of `xs` by `weights`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn dot<S: Simd, V: Lanes<S>, const N: usize>(xs: &[V; N], weights: &[i32; N]) -> V {
    #[expect(clippy::eq_op, reason = "a zero without the SIMD token")]
    let mut sum = xs[0] - xs[0];
    for (xs, weights) in xs.as_chunks().0.iter().zip(weights.as_chunks().0) {
        sum = sum.add_products(xs, weights);
    }
    sum
}

/// Gives the rounded [`dot`] of `xs` and row `k` of the weights from `at` on.
/// `NARROW` promises that `xs` fit 16 bits.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn products<'a, S: Simd, V: Lanes<S> + 'a, const N: usize, const NARROW: bool>(
    xs: &'a [V; N],
    (weights, at): (&'a Weights, usize),
    shift: Shift,
) -> impl Fn(usize) -> V + 'a {
    let rows = weights.each[at..].as_chunks().0;
    #[inline(always)]
    move |k| {
        #[cfg(target_arch = "x86_64")]
        if NARROW && let Some(sum) = V::pair_dot(xs, &weights.pairs[at / 2 + k * (N / 2)..]) {
            return sum.round_shift(shift);
        }
        dot(xs, &rows[k]).round_shift(shift)
    }
}

/// The 4-point DCT.
#[inline]
fn dct4<S: Simd, V: Lanes<S>>(vals: [V; 4], w: &[i32; 6], shift: Shift) -> [V; 4] {
    let (e0, o0) = (vals[0] + vals[3], vals[0] - vals[3]);
    let (e1, o1) = (vals[1] + vals[2], vals[1] - vals[2]);
    [
        (e0 + e1) * w[5],
        o1 * w[0] + o0 * w[1],
        (e0 - e1) * w[4],
        o1 * w[2] + o0 * w[3],
    ]
    .map(
        #[inline(always)]
        |v| v.round_shift(shift),
    )
}

/// The 8-point DCT with the weights from `at` on.
#[inline]
fn dct8<S: Simd, V: Lanes<S>, const NARROW: bool>(
    vals: &[V; 8],
    (weights, at): (&Weights, usize),
    shift: Shift,
) -> [V; 8] {
    let sum = |x: usize| vals[x] + vals[7 - x];
    let odd = [3, 2, 1, 0].map(
        #[inline(always)]
        |x| vals[x] - vals[7 - x],
    );
    let odd = products::<S, V, 4, NARROW>(&odd, (weights, at), shift);
    let odd = [odd(0), odd(1), odd(2), odd(3)];
    let rest = weights.each[at + 16..].first_chunk().unwrap_or(&[0; 6]);
    let even = dct4([sum(0), sum(1), sum(2), sum(3)], rest, shift);
    [
        even[0], odd[0], even[1], odd[1], even[2], odd[2], even[3], odd[3],
    ]
}

/// Folds the first `N` of `vals` in place and writes the odd coefficients of
/// that length to `out`. The differences fit 16 bits in both passes.
#[inline]
fn dct_odd<S: Simd, V: Lanes<S>, const N: usize, const HALF: usize>(
    vals: &mut [V],
    weights: (&Weights, usize),
    out: &mut [V],
    shift: Shift,
) {
    let step = out.len() / N;
    let Some(vals) = vals.first_chunk_mut::<N>() else {
        return;
    };
    for x in 0..HALF {
        let (a, b) = (vals[x], vals[N - 1 - x]);
        (vals[x], vals[N - 1 - x]) = (a + b, a - b);
    }
    if let Some(vals) = vals.last_chunk::<HALF>() {
        let odd = products::<S, V, HALF, true>(vals, weights, shift);
        for k in 0..HALF {
            out[(2 * k + 1) * step] = odd(k);
        }
    }
}

/// Applies one 1D forward matrix across `vals` into `out`. `narrow` tells that
/// `vals` are residuals: then their 8-point differences fit 16 bits too.
#[inline]
fn transform_1d<S: Simd, V: Lanes<S>>(
    matrix: &ForwardMatrix,
    vals: &mut [V],
    out: &mut [V],
    shift: Shift,
    narrow: bool,
) {
    match &matrix.plan {
        MatrixPlan::Diagonal(scale) => {
            for (dst, &src) in out.iter_mut().zip(vals.iter()) {
                *dst = (src * *scale).round_shift(shift);
            }
        }
        MatrixPlan::Symmetric { weights } => {
            if let (Some(vals), Some(weights), 4) =
                (vals.first_chunk(), weights.each.first_chunk(), out.len())
            {
                return out.copy_from_slice(&dct4(*vals, weights, shift));
            }
            let mut at = 0;
            if out.len() == 32 {
                dct_odd::<S, V, 32, 16>(vals, (weights, at), out, shift);
                at += 256;
            }
            if out.len() >= 16 {
                dct_odd::<S, V, 16, 8>(vals, (weights, at), out, shift);
                at += 64;
            }
            if let Some(vals) = vals.first_chunk() {
                let step = out.len() / 8;
                let low = if PAIRS && narrow {
                    dct8::<S, V, true>(vals, (weights, at), shift)
                } else {
                    dct8::<S, V, false>(vals, (weights, at), shift)
                };
                for (out, v) in out.iter_mut().step_by(step).zip(low) {
                    *out = v;
                }
            }
        }
        MatrixPlan::Dense { transposed } => {
            if let Some(vals) = vals.as_array::<4>() {
                dense(vals, transposed, out, shift, narrow);
            } else if let Some(vals) = vals.as_array::<8>() {
                dense(vals, transposed, out, shift, narrow);
            } else if let Some(vals) = vals.as_array::<16>() {
                dense(vals, transposed, out, shift, true);
            }
        }
    }
}

/// Whether [`products`] of 16-bit values are faster.
const PAIRS: bool = cfg!(target_arch = "x86_64");

/// Writes all [`products`] of `xs` and `weights` to `out`.
#[inline]
fn dense<S: Simd, V: Lanes<S>, const N: usize>(
    xs: &[V; N],
    weights: &Weights,
    out: &mut [V],
    shift: Shift,
    narrow: bool,
) {
    if PAIRS && narrow {
        let row = products::<S, V, N, true>(xs, (weights, 0), shift);
        out.iter_mut()
            .enumerate()
            .for_each(|(k, out)| *out = row(k));
    } else {
        let row = products::<S, V, N, false>(xs, (weights, 0), shift);
        out.iter_mut()
            .enumerate()
            .for_each(|(k, out)| *out = row(k));
    }
}

/// The columns of both 4x4 blocks whose rows are the low and the high halves
/// of `rows`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn transpose_halves<S: Simd>(rows: [i32x8<S>; 4]) -> [i32x8<S>; 4] {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = rows[0].simd.level().as_avx2() {
        use core::arch::x86_64::{
            __m256i, _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi32,
            _mm256_unpacklo_epi64,
        };
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn in_lanes(_t: Avx2, r: [__m256i; 4]) -> [__m256i; 4] {
                let (ab, ab_high) = (
                    _mm256_unpacklo_epi32(r[0], r[1]),
                    _mm256_unpackhi_epi32(r[0], r[1]),
                );
                let (cd, cd_high) = (
                    _mm256_unpacklo_epi32(r[2], r[3]),
                    _mm256_unpackhi_epi32(r[2], r[3]),
                );
                [
                    _mm256_unpacklo_epi64(ab, cd),
                    _mm256_unpackhi_epi64(ab, cd),
                    _mm256_unpacklo_epi64(ab_high, cd_high),
                    _mm256_unpackhi_epi64(ab_high, cd_high),
                ]
            }
        );
        let simd = rows[0].simd;
        return in_lanes(t, rows.map(Into::into)).map(|v| v.simd_into(simd));
    }
    let [a, b, c, d] = rows.map(SimdSplit::split);
    let low = transpose4([a.0, b.0, c.0, d.0]);
    let high = transpose4([a.1, b.1, c.1, d.1]);
    core::array::from_fn(|i| low[i].combine(high[i]))
}

#[inline]
fn transpose8<S: Simd>(rows: [i32x8<S>; 8]) -> [i32x8<S>; 8] {
    let halves = rows.map(SimdSplit::split);
    let left = transpose_halves(core::array::from_fn(|r| {
        halves[r].0.combine(halves[r + 4].0)
    }));
    let right = transpose_halves(core::array::from_fn(|r| {
        halves[r].1.combine(halves[r + 4].1)
    }));
    core::array::from_fn(|k| if k < 4 { left[k] } else { right[k - 4] })
}

/// Register-resident square 2D forward transform for 4x4 and 8x8 blocks with a
/// symmetric row matrix.
#[inline]
fn forward_square_in_reg<S: Simd, V: Lanes<S>, const N: usize>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    coeffs: &mut [i32],
    transpose: fn([V; N]) -> [V; N],
) {
    let mut rows = transpose(core::array::from_fn(|r| {
        V::from_slice(simd, &input[r * N..r * N + N])
    }));
    let mut mid = [V::splat(simd, 0); N];
    transform_1d::<S, V>(tx.row, &mut rows, &mut mid, tx.row_shift, true);
    let mut cols = transpose(mid);
    let mut out = [V::splat(simd, 0); N];
    transform_1d::<S, V>(tx.col, &mut cols, &mut out, tx.col_shift, false);
    for (dst, v) in coeffs.chunks_exact_mut(N).zip(out) {
        v.store_slice(dst);
    }
}

/// The lanes of one 1D pass: one row or column of the block in each lane.
trait Lanes<S: Simd>: SimdInt<S, Element = i32> + core::ops::Neg<Output = Self> {
    /// The rows of one strip.
    const ROWS: usize;

    /// The columns of `rows`, which are `width` samples wide.
    fn load_columns(simd: S, rows: &[i32], width: usize, columns: &mut [Self]);

    /// Writes `columns` back into rows of `width` samples.
    fn store_columns(columns: &[Self], rows: &mut [i32], width: usize);

    /// Adds the products of `xs` and `weights`.
    fn add_products(self, xs: &[Self; 4], weights: &[i32; 4]) -> Self;

    /// `self` divided by `shift`.
    fn round_shift(self, shift: Shift) -> Self;

    /// [`dot`] of 16-bit values with [`Weights::pairs`], if the SIMD level has it.
    #[cfg(target_arch = "x86_64")]
    fn pair_dot<const N: usize>(_xs: &[Self; N], _weights: &[i32]) -> Option<Self> {
        None
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use core::arch::x86_64::{
        __m256i, _mm256_blend_epi16, _mm256_madd_epi16, _mm256_set1_epi32, _mm256_slli_epi32,
    };

    fearless_simd::kernel!(
        /// `a * weights[0] + b * weights[1]` in the 32-bit lanes.
        #[inline]
        pub(super) fn pair_products(_t: Avx2, a: __m256i, b: __m256i, weights: i32) -> __m256i {
            let pair = _mm256_blend_epi16::<0b1010_1010>(a, _mm256_slli_epi32::<16>(b));
            _mm256_madd_epi16(pair, _mm256_set1_epi32(weights))
        }
    );
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use core::arch::aarch64::{int32x4_t, vdupq_n_s32, vmlaq_laneq_s32, vrshlq_s32};

    fearless_simd::kernel!(
        #[inline]
        pub(super) fn add_products(
            _t: Neon,
            sum: int32x4_t,
            xs: [int32x4_t; 4],
            weights: int32x4_t,
        ) -> int32x4_t {
            let sum = vmlaq_laneq_s32::<0>(sum, xs[0], weights);
            let sum = vmlaq_laneq_s32::<1>(sum, xs[1], weights);
            let sum = vmlaq_laneq_s32::<2>(sum, xs[2], weights);
            vmlaq_laneq_s32::<3>(sum, xs[3], weights)
        }
    );
    fearless_simd::kernel!(
        #[inline]
        pub(super) fn round_shift(_t: Neon, v: int32x4_t, shift: u32) -> int32x4_t {
            vrshlq_s32(v, vdupq_n_s32(-(shift as i32)))
        }
    );
}

/// Each of the first `ROWS` rows of `width` samples in groups of four.
#[inline]
fn quads<const ROWS: usize>(rows: &[i32], width: usize) -> [&[[i32; 4]]; ROWS] {
    let (rows, width) = (rows.as_chunks().0, width / 4);
    core::array::from_fn(|r| &rows[r * width..][..width])
}

/// [`quads`] to write to.
#[inline]
fn quads_mut<const ROWS: usize>(rows: &mut [i32], width: usize) -> [&mut [[i32; 4]]; ROWS] {
    let mut rest = rows.as_chunks_mut().0;
    core::array::from_fn(|_| {
        let row;
        (row, rest) = core::mem::take(&mut rest).split_at_mut(width / 4);
        row
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
impl<S: Simd> Lanes<S> for i32x4<S> {
    const ROWS: usize = 4;

    #[inline]
    fn load_columns(simd: S, rows: &[i32], width: usize, columns: &mut [Self]) {
        let rows = quads::<4>(rows, width);
        for (x, columns) in columns.as_chunks_mut().0.iter_mut().enumerate() {
            *columns = transpose4(rows.map(|row| Self::load_array(simd, row[x])));
        }
    }

    #[inline]
    fn store_columns(columns: &[Self], rows: &mut [i32], width: usize) {
        let mut rows = quads_mut::<4>(rows, width);
        for (x, columns) in columns.as_chunks().0.iter().enumerate() {
            for (row, v) in rows.iter_mut().zip(transpose4(*columns)) {
                v.store_array(&mut row[x]);
            }
        }
    }

    #[inline(always)]
    fn add_products(self, xs: &[Self; 4], weights: &[i32; 4]) -> Self {
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = self.simd.level().as_neon() {
            let w = Self::load_array_ref(self.simd, weights);
            return neon::add_products(t, self.into(), xs.map(Into::into), w.into())
                .simd_into(self.simd);
        }
        let first = xs[0] * weights[0] + xs[1] * weights[1];
        self + (first + (xs[2] * weights[2] + xs[3] * weights[3]))
    }

    #[inline(always)]
    fn round_shift(self, shift: Shift) -> Self {
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = self.simd.level().as_neon() {
            return neon::round_shift(t, self.into(), shift.bits).simd_into(self.simd);
        }
        (self + shift.offset) >> shift.bits
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
impl<S: Simd> Lanes<S> for i32x8<S> {
    const ROWS: usize = 8;

    #[inline]
    fn load_columns(simd: S, rows: &[i32], width: usize, columns: &mut [Self]) {
        let rows = quads::<8>(rows, width);
        for (x, columns) in columns.as_chunks_mut().0.iter_mut().enumerate() {
            let half = |r: usize| i32x4::load_array(simd, rows[r][x]);
            *columns = transpose_halves(core::array::from_fn(|r| half(r).combine(half(r + 4))));
        }
    }

    #[inline]
    fn store_columns(columns: &[Self], rows: &mut [i32], width: usize) {
        let (top, bottom) = rows.split_at_mut(4 * width);
        let rows = [quads_mut::<4>(top, width), quads_mut::<4>(bottom, width)];
        for (x, columns) in columns.as_chunks().0.iter().enumerate() {
            for (r, v) in transpose_halves(*columns).into_iter().enumerate() {
                let (low, high) = v.split();
                low.store_array(&mut rows[0][r][x]);
                high.store_array(&mut rows[1][r][x]);
            }
        }
    }

    #[inline(always)]
    fn add_products(self, xs: &[Self; 4], weights: &[i32; 4]) -> Self {
        if cfg!(target_arch = "aarch64") {
            let xs = xs.map(SimdSplit::split);
            let (low, high) = self.split();
            let low = low.add_products(&xs.map(|x| x.0), weights);
            return low.combine(high.add_products(&xs.map(|x| x.1), weights));
        }
        let first = xs[0] * weights[0] + xs[1] * weights[1];
        self + (first + (xs[2] * weights[2] + xs[3] * weights[3]))
    }

    #[inline(always)]
    fn round_shift(self, shift: Shift) -> Self {
        if cfg!(target_arch = "aarch64") {
            let (low, high) = self.split();
            return low.round_shift(shift).combine(high.round_shift(shift));
        }
        (self + shift.offset) >> shift.bits
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn pair_dot<const N: usize>(xs: &[Self; N], weights: &[i32]) -> Option<Self> {
        let simd = xs[0].simd;
        let t = simd.level().as_avx2()?;
        let products = |i: usize| -> Self {
            avx2::pair_products(t, xs[2 * i].into(), xs[2 * i + 1].into(), weights[i])
                .simd_into(simd)
        };
        let weights = &weights[..N / 2];
        let mut sum = products(0);
        for i in 1..weights.len() {
            sum += products(i);
        }
        Some(sum)
    }
}

/// Runs `f` with two buffers of `len` vectors (4, 8, 16 or 32), so that a small
/// block does not clear `MAX_DIM` of them.
#[inline]
fn with_vec_pair<S: Simd, V: Lanes<S>>(simd: S, len: usize, f: impl FnOnce(&mut [V], &mut [V])) {
    let z = V::splat(simd, 0);
    match len {
        4 => f(&mut [z; 4], &mut [z; 4]),
        8 => f(&mut [z; 8], &mut [z; 8]),
        16 => f(&mut [z; 16], &mut [z; 16]),
        _ => f(&mut [z; MAX_DIM][..len], &mut [z; MAX_DIM][..len]),
    }
}

/// Transforms each row of `input` into `out`. A `scale` is the diagonal column
/// matrix, applied at once.
#[inline]
fn row_pass<S: Simd, V: Lanes<S>, const FAST: bool>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    out: &mut [i32],
    scale: Option<i32>,
) {
    let width = tx.coeff_width();
    let strip = V::ROWS * width;
    with_vec_pair::<S, V>(simd, width, |columns, freqs| {
        for (input, out) in input.chunks_exact(strip).zip(out.chunks_exact_mut(strip)) {
            V::load_columns(simd, input, width, columns);
            pass_1d::<S, V, FAST>(tx.row, columns, freqs, tx.row_shift, true);
            if let Some(scale) = scale {
                for v in freqs.iter_mut() {
                    *v = (*v * scale).round_shift(tx.col_shift);
                }
            }
            V::store_columns(freqs, out, width);
        }
    });
}

/// Transforms the columns that `fill` loads for each strip into `coeffs`.
#[inline]
fn column_pass<S: Simd, V: Lanes<S>, const FAST: bool>(
    simd: S,
    tx: &ForwardTransform2d,
    coeffs: &mut [i32],
    fill: impl Fn(usize, &mut [V]),
) {
    let (width, height) = (tx.coeff_width(), tx.coeff_height());
    with_vec_pair::<S, V>(simd, height, |rows, freqs| {
        for strip in (0..width).step_by(V::ROWS) {
            fill(strip, rows);
            pass_1d::<S, V, FAST>(tx.col, rows, freqs, tx.col_shift, false);
            for (out, v) in coeffs[strip..].chunks_mut(width).zip(&*freqs) {
                v.store_slice(&mut out[..V::ROWS]);
            }
        }
    });
}

/// [`column_pass`] over the row-major `input`.
#[inline]
fn column_pass_of<S: Simd, V: Lanes<S>, const FAST: bool>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    coeffs: &mut [i32],
) {
    column_pass::<S, V, FAST>(simd, tx, coeffs, |strip, rows| {
        for (v, row) in rows.iter_mut().zip(input[strip..].chunks(tx.coeff_width())) {
            *v = V::from_slice(simd, &row[..V::ROWS]);
        }
    });
}

/// One 1D pass: the matrix, or its butterfly if `FAST`.
#[inline]
fn pass_1d<S: Simd, V: Lanes<S>, const FAST: bool>(
    matrix: &ForwardMatrix,
    vals: &mut [V],
    out: &mut [V],
    shift: Shift,
    narrow: bool,
) {
    if FAST {
        fast_dct_1d(matrix, vals, out, shift, narrow, &GIVENS_ROT);
    } else {
        transform_1d::<S, V>(matrix, vals, out, shift, narrow);
    }
}

/// Both passes for a symmetric row matrix, or the DCT butterflies if `FAST`.
#[inline]
fn forward_2d<S: Simd, const FAST: bool>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    tmp: &mut [i32],
    coeffs: &mut [i32],
) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    if h == 4 {
        row_pass::<S, i32x4<S>, FAST>(simd, tx, input, tmp, None);
    } else {
        row_pass::<S, i32x8<S>, FAST>(simd, tx, input, tmp, None);
    }
    if w == 4 {
        column_pass_of::<S, i32x4<S>, FAST>(simd, tx, tmp, coeffs);
    } else {
        column_pass_of::<S, i32x8<S>, FAST>(simd, tx, tmp, coeffs);
    }
}

#[inline]
fn forward_kernel<S: Simd>(simd: S, tx: &ForwardTransform2d, input: &[i32], coeffs: &mut [i32]) {
    let (w, h) = (tx.coeff_width(), tx.coeff_height());
    if let (MatrixPlan::Diagonal(rs), MatrixPlan::Diagonal(cs)) = (&tx.row.plan, &tx.col.plan) {
        for (src, dst) in input.chunks_exact(8).zip(coeffs.chunks_exact_mut(8)) {
            let v = (i32x8::from_slice(simd, src) * *rs).round_shift(tx.row_shift);
            (v * *cs).round_shift(tx.col_shift).store_slice(dst);
        }
        return;
    }
    let by_rows = match tx.row.plan {
        MatrixPlan::Symmetric { .. } => true,
        MatrixPlan::Dense { .. } => PAIRS && w > 4 && h > 4,
        MatrixPlan::Diagonal(_) => false,
    };
    if by_rows {
        if w == 4 && h == 4 {
            return forward_square_in_reg::<S, i32x4<S>, 4>(simd, tx, input, coeffs, transpose4);
        }
        if w == 8 && h == 8 {
            return forward_square_in_reg::<S, i32x8<S>, 8>(simd, tx, input, coeffs, transpose8);
        }
        if let MatrixPlan::Diagonal(scale) = tx.col.plan {
            return if h == 4 {
                row_pass::<S, i32x4<S>, false>(simd, tx, input, coeffs, Some(scale));
            } else {
                row_pass::<S, i32x8<S>, false>(simd, tx, input, coeffs, Some(scale));
            };
        }
        let mut tmp = SYM_SCRATCH.take();
        if tmp.len() < w * h {
            tmp.resize(MAX_DIM * MAX_DIM, 0);
        }
        forward_2d::<S, false>(simd, tx, input, &mut tmp[..w * h], coeffs);
        SYM_SCRATCH.set(tmp);
        return;
    }
    if w == 4 {
        forward_lanes::<S, i32x4<S>>(simd, tx, input, coeffs);
    } else {
        forward_lanes::<S, i32x8<S>>(simd, tx, input, coeffs);
    }
}

/// Both passes over each `L`-column strip for diagonal or dense row matrices,
/// followed by the verified 1D column plan on the `h` row vectors.
#[inline]
fn forward_lanes<S: Simd, V: Lanes<S>>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    coeffs: &mut [i32],
) {
    let w = tx.coeff_width();
    column_pass::<S, V, false>(simd, tx, coeffs, |strip, tmp| {
        if let MatrixPlan::Diagonal(scale) = tx.row.plan {
            for (slot, x_row) in tmp.iter_mut().zip(input.chunks_exact(w)) {
                *slot = (V::from_slice(simd, &x_row[strip..strip + V::ROWS]) * scale)
                    .round_shift(tx.row_shift);
            }
        } else {
            for (slot, x_row) in tmp.iter_mut().zip(input.chunks_exact(w)) {
                let mut acc = V::splat(simd, 0);
                let rows = tx.row.raw.chunks_exact(4 * w);
                for (samples, rows) in x_row.as_chunks().0.iter().zip(rows) {
                    let row = |i: usize| V::from_slice(simd, &rows[i * w + strip..][..V::ROWS]);
                    acc = acc.add_products(&core::array::from_fn(row), samples);
                }
                *slot = acc.round_shift(tx.row_shift);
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
fn dct_ii_4<S: Simd, V: Lanes<S>>(v: &mut [V], rot: &[(i32, i32); 15]) {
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
fn dct_ii_8_core<S: Simd, V: Lanes<S>>(mut v: [V; 8], rot: &[(i32, i32); 15]) -> [V; 8] {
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
fn dct_ii_16_core<S: Simd, V: Lanes<S>>(vals: &mut [V], rot: &[(i32, i32); 15]) -> [V; 16] {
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
fn dct_ii_32_scaled<S: Simd, V: Lanes<S>>(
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
fn fast_dct_1d<S: Simd, V: Lanes<S>>(
    matrix: &ForwardMatrix,
    vals: &mut [V],
    out: &mut [V],
    shift: Shift,
    narrow: bool,
    rot: &[(i32, i32); 15],
) {
    let n = vals.len();
    if n <= 8 {
        transform_1d::<S, V>(matrix, vals, out, shift, narrow);
        return;
    }
    let (shift, round) = (shift.bits, shift.offset);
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
fn forward_fast_dct_2d<S: Simd>(
    simd: S,
    tx: &ForwardTransform2d,
    input: &[i32],
    tmp: &mut [i32],
    coeffs: &mut [i32],
) {
    forward_2d::<S, true>(simd, tx, input, tmp, coeffs);
}

#[cfg(test)]
#[path = "forward_transform_tests.rs"]
mod tests;
