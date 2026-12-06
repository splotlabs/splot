// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder hot kernels behind one dispatch trait.
//!
//! Every kernel has a scalar reference ([`ScalarKernels`]) and a
//! `fearless_simd` implementation ([`SimdKernels`]). The two give
//! bit-identical results; the property tests in each submodule assert this
//! over random inputs, block sizes, and bit depths. Encoder code calls
//! [`kernels`] and never names an implementation directly.
//!
//! The forward transform and the quantizer are the encoder-side inverses of the
//! `splot-recon` § 7.15.4 inverse transform and § 7.14.4 dequantizer: their
//! outputs use the scale that those decoder processes expect.

pub(crate) mod ccso;
mod cctx;
mod cfl;
mod colours;
pub(crate) mod compound;
mod distortion;
mod forward_transform;
pub(crate) mod gdf;
mod hash;
mod ist;
pub(crate) mod motion;
mod quantize;
pub(crate) mod rdoq;
pub(crate) mod tcq;
pub(crate) mod temporal_filter;
pub(crate) mod tpl;
pub(crate) mod wiener;

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdCombine as _, SimdFrom as _, SimdWiden as _,
};
use fearless_simd::{i16x8, i32x4, i32x8, u8x16, u16x8, u16x16, u32x4, u32x8, u64x2};
pub(crate) use forward_transform::{ForwardTransform2d, forward_lossless_4x4};
pub(crate) use quantize::Quantizer;
use splot_recon::SecondaryTransformLayout;

/// The first eight `u16` samples of `samples` in `u32` lanes.
#[expect(
    clippy::inline_always,
    reason = "a kernel calls it in its loop and its final group; out of line it loses the target features"
)]
#[inline(always)]
fn load_u16_as_u32<S: Simd>(simd: S, samples: &[u16]) -> u32x8<S> {
    let (lo, hi) = u16x8::from_slice(simd, &samples[..8]).widen();
    lo.combine(hi)
}

/// The first eight `u16` samples of `samples` in `i32` lanes.
#[expect(
    clippy::inline_always,
    reason = "a kernel calls it in its loop and its final group; out of line it loses the target features"
)]
#[inline(always)]
fn load_u16_as_i32<S: Simd>(simd: S, samples: &[u16]) -> i32x8<S> {
    load_u16_as_u32(simd, samples).bitcast()
}

/// Packs fewer than 16 bytes into the top bytes of two little-endian `u64` words.
#[expect(
    clippy::inline_always,
    reason = "register-only short-row load inside a kernel tail"
)]
#[inline(always)]
fn pack_top_u8_16(b: &[u8]) -> [u64; 2] {
    let n = b.len();
    if let (Some(head), Some(tail)) = (b.first_chunk::<8>(), b.last_chunk::<8>()) {
        let head = u64::from_le_bytes(*head);
        let tail = u64::from_le_bytes(*tail);
        let lo = if n == 8 { 0 } else { head << ((16 - n) * 8) };
        [lo, tail]
    } else {
        [0, pack_top_u8_8(b)]
    }
}

/// Packs fewer than 8 bytes into the top bytes of a little-endian `u64` word.
#[expect(
    clippy::inline_always,
    reason = "register-only short-row load inside a kernel tail"
)]
#[inline(always)]
fn pack_top_u8_8(b: &[u8]) -> u64 {
    let n = b.len();
    if let (Some(head), Some(tail)) = (b.first_chunk::<4>(), b.last_chunk::<4>()) {
        let head = u64::from(u32::from_le_bytes(*head));
        let tail = u64::from(u32::from_le_bytes(*tail));
        (head | (tail << ((n - 4) * 8))) << ((8 - n) * 8)
    } else if let (Some(head), Some(tail)) = (b.first_chunk::<2>(), b.last_chunk::<2>()) {
        let head = u64::from(u16::from_le_bytes(*head));
        let tail = u64::from(u16::from_le_bytes(*tail));
        (head | (tail << ((n - 2) * 8))) << ((8 - n) * 8)
    } else if let [byte] = b {
        u64::from(*byte) << 56
    } else {
        0
    }
}

/// Packs fewer than 8 16-bit lanes into the top lanes of two little-endian `u64` words.
#[expect(
    clippy::inline_always,
    reason = "register-only short-row load inside a kernel tail"
)]
#[inline(always)]
fn pack_top_16<T: Copy>(s: &[T], to_u16: impl Fn(T) -> u16) -> [u64; 2] {
    let pack4 = |c: &[T; 4]| {
        u64::from(to_u16(c[0]))
            | (u64::from(to_u16(c[1])) << 16)
            | (u64::from(to_u16(c[2])) << 32)
            | (u64::from(to_u16(c[3])) << 48)
    };
    let pack2 = |c: &[T; 2]| u64::from(to_u16(c[0])) | (u64::from(to_u16(c[1])) << 16);
    let n = s.len();
    if let (Some(head), Some(tail)) = (s.first_chunk::<4>(), s.last_chunk::<4>()) {
        let lo = if n == 4 {
            0
        } else {
            pack4(head) << ((8 - n) * 16)
        };
        [lo, pack4(tail)]
    } else if let (Some(head), Some(tail)) = (s.first_chunk::<2>(), s.last_chunk::<2>()) {
        [
            0,
            (pack2(head) | (pack2(tail) << ((n - 2) * 16))) << ((4 - n) * 16),
        ]
    } else if let [one] = s {
        [0, u64::from(to_u16(*one)) << 48]
    } else {
        [0, 0]
    }
}

/// Packs fewer than 8 `u16` values into the low lanes of two little-endian `u64` words.
#[expect(
    clippy::inline_always,
    reason = "register-only short-row load inside a kernel tail"
)]
#[inline(always)]
fn pack_low_u16_8(s: &[u16]) -> [u64; 2] {
    let pack4 = |c: &[u16; 4]| {
        u64::from(c[0])
            | (u64::from(c[1]) << 16)
            | (u64::from(c[2]) << 32)
            | (u64::from(c[3]) << 48)
    };
    let pack2 = |c: &[u16; 2]| u64::from(c[0]) | (u64::from(c[1]) << 16);
    let n = s.len();
    if let (Some(head), Some(tail)) = (s.first_chunk::<4>(), s.last_chunk::<4>()) {
        let hi = if n == 4 {
            0
        } else {
            pack4(tail) >> ((8 - n) * 16)
        };
        [pack4(head), hi]
    } else if let (Some(head), Some(tail)) = (s.first_chunk::<2>(), s.last_chunk::<2>()) {
        [pack2(head) | (pack2(tail) << ((n - 2) * 16)), 0]
    } else if let [one] = s {
        [u64::from(*one), 0]
    } else {
        [0, 0]
    }
}

/// Packs fewer than 4 32-bit lanes into the top lanes of two little-endian `u64` words.
#[expect(
    clippy::inline_always,
    reason = "register-only short-row load inside a kernel tail"
)]
#[inline(always)]
fn pack_top_32<T: Copy>(s: &[T], to_u32: impl Fn(T) -> u32) -> [u64; 2] {
    let pack2 = |c: &[T; 2]| u64::from(to_u32(c[0])) | (u64::from(to_u32(c[1])) << 32);
    if let (Some(head), Some(tail)) = (s.first_chunk::<2>(), s.last_chunk::<2>()) {
        let lo = if s.len() == 2 { 0 } else { pack2(head) << 32 };
        [lo, pack2(tail)]
    } else if let [one] = s {
        [0, u64::from(to_u32(*one)) << 32]
    } else {
        [0, 0]
    }
}

/// Loads the final `N` lanes of a 128-bit vector in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_128<S: Simd, V, T, const N: usize>(
    simd: S,
    row: &[T],
    pack: impl FnOnce(&[T]) -> [u64; 2],
) -> V
where
    V: fearless_simd::SimdBase<S, Element = T, Array = [T; N], ByteVector = u8x16<S>>,
{
    if let Some(chunk) = row.last_chunk::<N>() {
        V::load_array_ref(simd, chunk)
    } else {
        u64x2::simd_from(simd, pack(row)).bitcast()
    }
}

/// Loads the final `FULL = 2 * HALF` lanes of a 256-bit vector in registers.
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_256<S: Simd, H, W, T, const HALF: usize, const FULL: usize>(
    simd: S,
    row: &[T],
    pack: impl FnOnce(&[T]) -> [u64; 2],
) -> W
where
    H: fearless_simd::SimdBase<S, Element = T, Array = [T; HALF], ByteVector = u8x16<S>>
        + fearless_simd::SimdCombine<S, Combined = W>,
    W: fearless_simd::SimdBase<S, Element = T, Array = [T; FULL]>,
    T: Default,
{
    if let Some(chunk) = row.last_chunk::<FULL>() {
        W::load_array_ref(simd, chunk)
    } else if let Some(hi) = row.last_chunk::<HALF>() {
        let lo: H = u64x2::simd_from(simd, pack(&row[..row.len() - HALF])).bitcast();
        lo.combine(H::load_array_ref(simd, hi))
    } else {
        let hi: H = u64x2::simd_from(simd, pack(row)).bitcast();
        H::splat(simd, T::default()).combine(hi)
    }
}

/// Loads the final 16 bytes of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u8x16<S: Simd>(simd: S, row: &[u8]) -> u8x16<S> {
    load_last_128(simd, row, pack_top_u8_16)
}

/// Loads the final 32 bytes of `row` as two 16-byte vectors in registers.
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u8x32<S: Simd>(simd: S, row: &[u8]) -> (u8x16<S>, u8x16<S>) {
    if let Some(chunk) = row.last_chunk::<32>() {
        let (lo, hi) = chunk.split_at(16);
        (u8x16::from_slice(simd, lo), u8x16::from_slice(simd, hi))
    } else if let Some(hi) = row.last_chunk::<16>() {
        (
            u64x2::simd_from(simd, pack_top_u8_16(&row[..row.len() - 16])).bitcast(),
            u8x16::load_array_ref(simd, hi),
        )
    } else {
        (
            u8x16::splat(simd, 0),
            u64x2::simd_from(simd, pack_top_u8_16(row)).bitcast(),
        )
    }
}

/// Loads the final 8 `u16` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u16x8<S: Simd>(simd: S, row: &[u16]) -> u16x8<S> {
    load_last_128(simd, row, |s| pack_top_16(s, |v| v))
}

/// Loads the final 8 `i16` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_i16x8<S: Simd>(simd: S, row: &[i16]) -> i16x8<S> {
    load_last_128(simd, row, |s| pack_top_16(s, |v| v as u16))
}

/// Loads the final 16 `u16` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u16x16<S: Simd>(simd: S, row: &[u16]) -> u16x16<S> {
    load_last_256::<_, u16x8<_>, _, _, 8, 16>(simd, row, |s| pack_top_16(s, |v| v))
}

/// Loads the final 8 `u16` values of `row` widened into `u32x8`.
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u16_as_u32<S: Simd>(simd: S, row: &[u16]) -> u32x8<S> {
    let (lo, hi) = load_last_u16x8(simd, row).widen();
    lo.combine(hi)
}

/// Loads the final 8 `u16` values of `row` widened into `i32x8`.
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u16_as_i32<S: Simd>(simd: S, row: &[u16]) -> i32x8<S> {
    load_last_u16_as_u32(simd, row).bitcast()
}

/// Loads the final 8 `u32` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_u32x8<S: Simd>(simd: S, row: &[u32]) -> u32x8<S> {
    load_last_256::<_, u32x4<_>, _, _, 4, 8>(simd, row, |s| pack_top_32(s, |v| v))
}

/// Loads the final 4 `i32` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_i32x4<S: Simd>(simd: S, row: &[i32]) -> i32x4<S> {
    load_last_128(simd, row, |s| pack_top_32(s, |v| v as u32))
}

/// Loads the final 8 `i32` values of `row` in registers (zero-padded below when shorter).
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_last_i32x8<S: Simd>(simd: S, row: &[i32]) -> i32x8<S> {
    load_last_256::<_, i32x4<_>, _, _, 4, 8>(simd, row, |s| pack_top_32(s, |v| v as u32))
}

/// Integer lane types that have all-zero and all-ones mask constants.
trait LaneMask: Copy {
    const ZERO: Self;
    const ALL: Self;
}

impl LaneMask for u16 {
    const ZERO: Self = 0;
    const ALL: Self = !0;
}

impl LaneMask for i32 {
    const ZERO: Self = 0;
    const ALL: Self = !0;
}

/// All bits set in the low `valid` of `N` lanes and clear above.
#[expect(
    clippy::inline_always,
    reason = "single table load in the caller's target-feature scope"
)]
#[inline(always)]
fn low_lanes<T: LaneMask, const N: usize>(valid: usize) -> [T; N] {
    let table = const { [[T::ALL; N], [T::ZERO; N]] };
    let flat = table.as_flattened();
    let start = N - valid.min(N);
    let mut out = [T::ZERO; N];
    out.copy_from_slice(&flat[start..start + N]);
    out
}

/// The final group of `N` values of a row that the whole groups before it do
/// not cover: the row's last `N` values, overlapping the group before, or for
/// a row shorter than `N`, `pad` with the row copied into its top lanes.
///
/// Either way the `row.len() % N` values no earlier group took are the top
/// lanes. The lanes below hold values an earlier group took, or what `pad`
/// held, so a kernel clears them with [`fresh_lanes`] before it sums them,
/// and stores a pure function of them with [`store_last`].
#[inline]
fn last_group<'a, T: Copy, const N: usize>(row: &'a [T], pad: &'a mut [T; N]) -> &'a [T; N] {
    if let Some(group) = row.last_chunk::<N>() {
        group
    } else {
        copy_short(&mut pad[N - row.len()..], row);
        pad
    }
}

/// Stores the top lanes of a final group ([`last_group`]) at the end of
/// `out`: all `N` when `out` holds them, which stores again the values of
/// the lanes below, or else the top `out.len()`.
#[inline]
fn store_last<T: Copy, const N: usize>(out: &mut [T], lanes: &[T; N]) {
    if let Some(group) = out.last_chunk_mut::<N>() {
        *group = *lanes;
    } else {
        let len = out.len();
        copy_short(out, &lanes[N - len..]);
    }
}

/// All bits set in the top `fresh` of `N` lanes and clear below: the lanes
/// of a final group ([`last_group`]) that no earlier group took.
#[expect(
    clippy::inline_always,
    reason = "single table load in the caller's target-feature scope"
)]
#[inline(always)]
fn fresh_lanes<T: LaneMask, const N: usize>(fresh: usize) -> [T; N] {
    let table = const { [[T::ZERO; N], [T::ALL; N]] };
    let flat = table.as_flattened();
    let start = fresh.min(N);
    let mut out = [T::ZERO; N];
    out.copy_from_slice(&flat[start..start + N]);
    out
}

/// Copies `src` into `dst` of the same length; below 32 values with two
/// fixed-size moves that overlap, so a short row reaches no library copy.
#[inline(always)]
fn copy_short<T: Copy>(dst: &mut [T], src: &[T]) {
    #[expect(
        clippy::inline_always,
        reason = "a few moves of a final group; a call costs more than they do"
    )]
    #[inline(always)]
    fn moves<T: Copy, const W: usize>(dst: &mut [T], src: &[T]) {
        if let (Some(head), Some(tail)) = (src.first_chunk::<W>(), src.last_chunk::<W>()) {
            if let Some(slot) = dst.last_chunk_mut::<W>() {
                *slot = *tail;
            }
            if let Some(slot) = dst.first_chunk_mut::<W>() {
                *slot = *head;
            }
        }
    }
    debug_assert_eq!(dst.len(), src.len());
    match src.len() {
        32.. => dst.copy_from_slice(src),
        16..32 => moves::<T, 16>(dst, src),
        8..16 => moves::<T, 8>(dst, src),
        4..8 => moves::<T, 4>(dst, src),
        2..4 => moves::<T, 2>(dst, src),
        1 => moves::<T, 1>(dst, src),
        _ => {}
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// The sums of the signed 64-bit products of the even and of the odd
    /// `i32` lanes of `a` and `b`: four `i64` lanes whose total is the sum of
    /// all eight products.
    #[inline(always)]
    fn lane_products(
        t: Avx2,
        a: core::arch::x86_64::__m256i,
        b: core::arch::x86_64::__m256i,
    ) -> core::arch::x86_64::__m256i {
        use core::arch::x86_64::{_mm256_add_epi64, _mm256_mul_epi32, _mm256_srli_epi64};
        let _ = t;
        _mm256_add_epi64(
            _mm256_mul_epi32(a, b),
            _mm256_mul_epi32(_mm256_srli_epi64::<32>(a), _mm256_srli_epi64::<32>(b)),
        )
    }
);

/// Identifies a caller buffer in [`KernelError::BufferLength`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum KernelBuffer {
    Residual,
    Coeffs,
    Levels,
    Dequant,
    SecondaryTransformCoefficients,
}

impl core::fmt::Display for KernelBuffer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Residual => "residual",
            Self::Coeffs => "coeffs",
            Self::Levels => "levels",
            Self::Dequant => "dequant",
            Self::SecondaryTransformCoefficients => "secondary transform coefficients",
        })
    }
}

/// An invalid kernel argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum KernelError {
    /// The block width or height is not a power of two in `4..=256`.
    #[error("invalid kernel block size {width}x{height}")]
    InvalidBlockDims {
        /// Requested width in samples.
        width: u32,
        /// Requested height in samples.
        height: u32,
    },
    /// The transform shape is not one of the AV2 `TX_SIZES_ALL` shapes.
    #[error("invalid transform shape log2 {log2_width}x{log2_height}")]
    InvalidTransformShape {
        /// Requested width base-2 logarithm.
        log2_width: u32,
        /// Requested height base-2 logarithm.
        log2_height: u32,
    },
    /// A caller buffer has the wrong length.
    #[error("{buffer} holds {actual} values, expected {expected}")]
    BufferLength {
        /// The buffer name.
        buffer: KernelBuffer,
        /// The required length.
        expected: u32,
        /// The supplied length.
        actual: u32,
    },
    /// The quantizer step is below one reconstruction unit, or the
    /// denominator is not a power of two in `1..=8`.
    #[error("invalid quantizer q2={q2} dq_denom={dq_denom}")]
    InvalidQuantizer {
        /// The per-coefficient quantizer.
        q2: u32,
        /// The § 7.14.4 `dqDenom`.
        dq_denom: u32,
    },
    /// No move of one level by one gives the parity the block hides.
    #[error("no level move keeps the hidden parity")]
    HiddenParity,
    /// The TCQ trellis lost track of a path's level grid.
    #[error("inconsistent TCQ trellis state")]
    TrellisState,
    /// The deadzone rounding is above one half (`128` in Q8).
    #[error("invalid quantizer rounding {rounding_q8}/256")]
    InvalidRounding {
        /// The requested rounding in Q8.
        rounding_q8: u32,
    },
}

impl KernelError {
    #[cold]
    pub(crate) fn buffer_length(buffer: KernelBuffer, expected: usize, actual: usize) -> Self {
        Self::BufferLength {
            buffer,
            expected: u32::try_from(expected).unwrap_or(u32::MAX),
            actual: u32::try_from(actual).unwrap_or(u32::MAX),
        }
    }
}

/// A block size accepted by the distortion kernels: width and height are each
/// a power of two in `4..=128`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BlockDims {
    width: usize,
    height: usize,
}

impl BlockDims {
    /// The 8x8 block.
    pub(crate) const SQUARE_8: Self = Self {
        width: 8,
        height: 8,
    };

    /// Validates a `width x height` block size.
    ///
    /// # Errors
    /// Returns [`KernelError::InvalidBlockDims`] if a side is not a power of two
    /// in `4..=256`.
    pub(crate) fn new(width: usize, height: usize) -> Result<Self, KernelError> {
        let valid = |side: usize| side.is_power_of_two() && (4..=256).contains(&side);
        if valid(width) && valid(height) {
            Ok(Self { width, height })
        } else {
            Err(KernelError::InvalidBlockDims {
                width: u32::try_from(width).unwrap_or(u32::MAX),
                height: u32::try_from(height).unwrap_or(u32::MAX),
            })
        }
    }

    /// The width in samples.
    pub(crate) fn width(self) -> usize {
        self.width
    }

    /// The height in samples.
    pub(crate) fn height(self) -> usize {
        self.height
    }
}

/// The encoder hot kernels.
///
/// Sample inputs are strided `u16` blocks (the encoder stores every bit depth
/// as `u16`): row `y` starts at `y * stride`, and each slice must hold at least
/// `(height - 1) * stride + width` samples with `stride >= width`. Rows that a
/// short slice does not hold are not counted.
pub(crate) trait EncoderKernels: Sync {
    /// Sum of absolute differences.
    fn sad(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u32;

    /// The SADs of `src` against the blocks of `pred` at each of the
    /// `out.len()` horizontal offsets `0, 1, ..` ([`distortion::sad_row_simd`]).
    fn sad_row(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [u32],
    );

    /// Sum of squared differences.
    fn sse(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64;

    /// Sum of squared differences of the first `min(a.len(), b.len())` samples.
    fn sse_row(&self, a: &[u16], b: &[u16]) -> u64;

    /// Sum of absolute unnormalized Hadamard-transformed differences, so a flat
    /// difference gives the SAD. Blocks with both sides at least 8 use 8x8
    /// tiles; other blocks use 4x4 tiles.
    fn satd(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64;

    /// The row-major `src - pred` of the block into `out` (`width * height`
    /// values; a shorter `out` takes the rows that fit).
    fn residual(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [i32],
    );

    /// Forward 2D transform of a row-major `residual` block of the original
    /// transform size into `coeffs` (the adjusted size of at most 32x32).
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if a buffer length does not match
    /// `tx`.
    fn forward_transform_2d(
        &self,
        tx: &ForwardTransform2d,
        residual: &[i32],
        coeffs: &mut [i32],
    ) -> Result<(), KernelError>;

    /// Quantizes `coeffs` into `levels` and writes the exact § 7.14.4
    /// reconstruction of each level into `dequant`. Index 0 uses the DC
    /// quantizer and every other index the AC quantizer. Returns the number of
    /// non-zero levels.
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if the three buffers differ in
    /// length.
    fn quantize(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<usize, KernelError>;

    /// [`Self::quantize`] that also returns the squared error of `dequant`
    /// against `coeffs`, `Σ (|c| - |dq|)²` (wrapping), from the same pass.
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if the three buffers differ in
    /// length.
    fn quantize_error(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<(usize, u64), KernelError>;

    /// The forward § 7.15.3 secondary transform of the adjusted `coeffs`
    /// in place ([`ist::forward_simd`]).
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if `coeffs` misses a position of
    /// `layout`.
    fn forward_ist(
        &self,
        layout: &SecondaryTransformLayout,
        coeffs: &mut [i32],
    ) -> Result<(), KernelError>;

    /// `[Σd², Σd·e, Σe²]` of a source `s` and two predictions, with the
    /// per-sample `d·e` and `e²` into `de` and `ee` ([`compound::terms_simd`]).
    fn compound_terms(
        &self,
        s: &[u16],
        preds: (&[u16], &[u16]),
        de: &mut [i32],
        ee: &mut [i32],
    ) -> [i64; 3];

    /// `[Σm·de, Σm·ee, Σm²·ee]` of a blend mask ([`compound::mask_moments_simd`]).
    fn mask_moments(&self, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3];

    /// The difference-weighted mask of two predictions
    /// ([`compound::diff_mask_simd`]).
    fn diff_mask(&self, p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]);

    /// `[Σ u², Σ v², Σ u·v]` of U and V coefficients ([`cctx::stats_simd`]).
    fn cctx_stats(&self, u: &[i32], v: &[i32]) -> [i64; 3];

    /// The forward cross-chroma rotation `[cos, sin]` of U and V
    /// coefficients in place ([`cctx::rotate_simd`]).
    fn cctx_rotate(&self, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]);

    /// `(min(distinct values, limit + 1), max - min)` of `block`
    /// ([`colours::colours_simd`]).
    fn block_colours(&self, block: &[u16], limit: usize) -> (usize, u16);

    /// The index of the color of `colors` nearest each sample of `samples`
    /// into `out` ([`colours::nearest_simd`]).
    fn nearest_colours(&self, samples: &[u16], colors: &[u16], out: &mut [u8]);

    /// The hash of each eight-sample run of `row` into `out`
    /// ([`hash::row_hashes_simd`]).
    fn row_hashes(&self, row: &[u16], out: &mut [u32]);

    /// The 8x8 block hash of each position of eight row-hash runs into
    /// `out` ([`hash::column_hashes_simd`]).
    fn column_hashes(&self, rows: [&[u32]; hash::HASH_SIDE], out: &mut [u32]);

    /// One chroma row of the luma rows above, at and below it, down-sampled
    /// by the CfL taps `weights` ([`cfl::downsample_simd`]).
    fn cfl_downsample(&self, weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]);

    /// One TCQ trellis step: adds the branch metrics of every state to its
    /// path cost and keeps the cheaper branch into each next state
    /// ([`tcq::step_simd`]).
    fn tcq_step(
        &self,
        prev: &[u64; tcq::STATES],
        branches: &tcq::Branches,
        lambda: u64,
    ) -> tcq::Survivors;

    /// The 8x8 SADs of a block grid at four horizontal positions
    /// ([`motion::sad8x8_x4_simd`]).
    fn sad8x8_x4(
        &self,
        src: (&[u8], usize),
        refs: (&[u8], usize),
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    );

    /// The 2x2 sums of a grid of four-position SADs ([`motion::sad_quads_simd`]).
    fn sad_quads(
        &self,
        input: &[[u32; motion::WAYS]],
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    );

    /// Keeps each block's best of four positions ([`motion::keep_best_simd`]).
    fn keep_best(&self, sads: &[[u32; motion::WAYS]], mv: [i16; 2], best: &mut [motion::Motion]);

    /// One row of a plane halved by 2x2 means ([`motion::downscale_row_simd`]).
    fn downscale_row(&self, top: &[u8], bottom: &[u8], out: &mut [u8]);

    /// The weight of each 16x16 quadrant of a temporal-filter neighbour
    /// ([`temporal_filter::weights_simd`]).
    fn tf_weights(
        &self,
        errors: &[u32; temporal_filter::QUADRANTS],
        distances: &[u32; temporal_filter::QUADRANTS],
        decay: u32,
        out: &mut [u32; temporal_filter::QUADRANTS],
    );

    /// Adds `weight` times each sample of `pred` to `accum`
    /// ([`temporal_filter::accumulate_simd`]).
    fn tf_accumulate(&self, pred: &[u16], weight: u32, accum: &mut [u32]);

    /// The rounded quotients of `accum` by `count`
    /// ([`temporal_filter::normalize_simd`]).
    fn tf_normalize(&self, accum: &[u32], count: u32, out: &mut [u16]);
}

/// The scalar reference kernels.
#[cfg(test)]
pub(crate) struct ScalarKernels;

/// The `fearless_simd` kernels, bit-identical to [`ScalarKernels`].
pub(crate) struct SimdKernels;

/// The kernels the encoder uses.
pub(crate) fn kernels() -> &'static dyn EncoderKernels {
    &SimdKernels
}

#[cfg(test)]
impl EncoderKernels for ScalarKernels {
    fn sad(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u32 {
        distortion::sad_scalar(src, src_stride, pred, pred_stride, dims)
    }

    fn sad_row(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [u32],
    ) {
        distortion::sad_row_scalar(src, src_stride, pred, pred_stride, dims, out);
    }

    fn sse(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64 {
        distortion::sse_scalar(src, src_stride, pred, pred_stride, dims)
    }

    fn sse_row(&self, a: &[u16], b: &[u16]) -> u64 {
        distortion::sse_row_scalar(a, b)
    }

    fn satd(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64 {
        distortion::satd_scalar(src, src_stride, pred, pred_stride, dims)
    }

    fn residual(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [i32],
    ) {
        distortion::residual_scalar(src, src_stride, pred, pred_stride, dims, out);
    }

    fn forward_transform_2d(
        &self,
        tx: &ForwardTransform2d,
        residual: &[i32],
        coeffs: &mut [i32],
    ) -> Result<(), KernelError> {
        forward_transform::forward_scalar(tx, residual, coeffs)
    }

    fn quantize(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<usize, KernelError> {
        quantize::quantize_scalar(quantizer, coeffs, levels, dequant)
    }

    fn quantize_error(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<(usize, u64), KernelError> {
        quantize::quantize_error_scalar(quantizer, coeffs, levels, dequant)
    }

    fn forward_ist(
        &self,
        layout: &SecondaryTransformLayout,
        coeffs: &mut [i32],
    ) -> Result<(), KernelError> {
        ist::forward_scalar(layout, coeffs)
    }

    fn compound_terms(
        &self,
        s: &[u16],
        preds: (&[u16], &[u16]),
        de: &mut [i32],
        ee: &mut [i32],
    ) -> [i64; 3] {
        compound::terms_scalar(s, preds, de, ee)
    }

    fn mask_moments(&self, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
        compound::mask_moments_scalar(mask, de, ee)
    }

    fn diff_mask(&self, p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
        compound::diff_mask_scalar(p0, p1, shift, out);
    }

    fn cctx_stats(&self, u: &[i32], v: &[i32]) -> [i64; 3] {
        cctx::stats_scalar(u, v)
    }

    fn cctx_rotate(&self, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
        cctx::rotate_scalar(u, v, rotation);
    }

    fn block_colours(&self, block: &[u16], limit: usize) -> (usize, u16) {
        colours::colours_scalar(block, limit)
    }

    fn nearest_colours(&self, samples: &[u16], colors: &[u16], out: &mut [u8]) {
        colours::nearest_scalar(samples, colors, out);
    }

    fn row_hashes(&self, row: &[u16], out: &mut [u32]) {
        hash::row_hashes_scalar(row, out);
    }

    fn column_hashes(&self, rows: [&[u32]; hash::HASH_SIDE], out: &mut [u32]) {
        hash::column_hashes_scalar(rows, out);
    }

    fn cfl_downsample(&self, weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]) {
        cfl::downsample_scalar(weights, rows, out);
    }

    fn tcq_step(
        &self,
        prev: &[u64; tcq::STATES],
        branches: &tcq::Branches,
        lambda: u64,
    ) -> tcq::Survivors {
        tcq::step_scalar(prev, branches, lambda)
    }

    fn sad8x8_x4(
        &self,
        src: (&[u8], usize),
        refs: (&[u8], usize),
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    ) {
        motion::sad8x8_x4_scalar(src, refs, cols, out);
    }

    fn sad_quads(
        &self,
        input: &[[u32; motion::WAYS]],
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    ) {
        motion::sad_quads_scalar(input, cols, out);
    }

    fn keep_best(&self, sads: &[[u32; motion::WAYS]], mv: [i16; 2], best: &mut [motion::Motion]) {
        motion::keep_best_scalar(sads, mv, best);
    }

    fn downscale_row(&self, top: &[u8], bottom: &[u8], out: &mut [u8]) {
        motion::downscale_row_scalar(top, bottom, out);
    }

    fn tf_weights(
        &self,
        errors: &[u32; temporal_filter::QUADRANTS],
        distances: &[u32; temporal_filter::QUADRANTS],
        decay: u32,
        out: &mut [u32; temporal_filter::QUADRANTS],
    ) {
        temporal_filter::weights_scalar(errors, distances, decay, out);
    }

    fn tf_accumulate(&self, pred: &[u16], weight: u32, accum: &mut [u32]) {
        temporal_filter::accumulate_scalar(pred, weight, accum);
    }

    fn tf_normalize(&self, accum: &[u32], count: u32, out: &mut [u16]) {
        temporal_filter::normalize_scalar(accum, count, out);
    }
}

impl EncoderKernels for SimdKernels {
    fn sad(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u32 {
        distortion::sad_simd(src, src_stride, pred, pred_stride, dims)
    }

    fn sad_row(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [u32],
    ) {
        distortion::sad_row_simd(src, src_stride, pred, pred_stride, dims, out);
    }

    fn sse(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64 {
        distortion::sse_simd(src, src_stride, pred, pred_stride, dims)
    }

    fn sse_row(&self, a: &[u16], b: &[u16]) -> u64 {
        distortion::sse_row_simd(a, b)
    }

    fn satd(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
    ) -> u64 {
        distortion::satd_simd(src, src_stride, pred, pred_stride, dims)
    }

    fn residual(
        &self,
        src: &[u16],
        src_stride: usize,
        pred: &[u16],
        pred_stride: usize,
        dims: BlockDims,
        out: &mut [i32],
    ) {
        distortion::residual_simd(src, src_stride, pred, pred_stride, dims, out);
    }

    fn forward_transform_2d(
        &self,
        tx: &ForwardTransform2d,
        residual: &[i32],
        coeffs: &mut [i32],
    ) -> Result<(), KernelError> {
        forward_transform::forward_simd(tx, residual, coeffs)
    }

    fn quantize(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<usize, KernelError> {
        quantize::quantize_simd(quantizer, coeffs, levels, dequant)
    }

    fn quantize_error(
        &self,
        quantizer: &Quantizer,
        coeffs: &[i32],
        levels: &mut [i32],
        dequant: &mut [i32],
    ) -> Result<(usize, u64), KernelError> {
        quantize::quantize_error_simd(quantizer, coeffs, levels, dequant)
    }

    fn forward_ist(
        &self,
        layout: &SecondaryTransformLayout,
        coeffs: &mut [i32],
    ) -> Result<(), KernelError> {
        ist::forward_simd(layout, coeffs)
    }

    fn compound_terms(
        &self,
        s: &[u16],
        preds: (&[u16], &[u16]),
        de: &mut [i32],
        ee: &mut [i32],
    ) -> [i64; 3] {
        compound::terms_simd(s, preds, de, ee)
    }

    fn mask_moments(&self, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
        compound::mask_moments_simd(mask, de, ee)
    }

    fn diff_mask(&self, p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
        compound::diff_mask_simd(p0, p1, shift, out);
    }

    fn cctx_stats(&self, u: &[i32], v: &[i32]) -> [i64; 3] {
        cctx::stats_simd(u, v)
    }

    fn cctx_rotate(&self, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
        cctx::rotate_simd(u, v, rotation);
    }

    fn block_colours(&self, block: &[u16], limit: usize) -> (usize, u16) {
        colours::colours_simd(block, limit)
    }

    fn nearest_colours(&self, samples: &[u16], colors: &[u16], out: &mut [u8]) {
        colours::nearest_simd(samples, colors, out);
    }

    fn row_hashes(&self, row: &[u16], out: &mut [u32]) {
        hash::row_hashes_simd(row, out);
    }

    fn column_hashes(&self, rows: [&[u32]; hash::HASH_SIDE], out: &mut [u32]) {
        hash::column_hashes_simd(rows, out);
    }

    fn cfl_downsample(&self, weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]) {
        cfl::downsample_simd(weights, rows, out);
    }

    fn tcq_step(
        &self,
        prev: &[u64; tcq::STATES],
        branches: &tcq::Branches,
        lambda: u64,
    ) -> tcq::Survivors {
        tcq::step_simd(prev, branches, lambda)
    }

    fn sad8x8_x4(
        &self,
        src: (&[u8], usize),
        refs: (&[u8], usize),
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    ) {
        motion::sad8x8_x4_simd(src, refs, cols, out);
    }

    fn sad_quads(
        &self,
        input: &[[u32; motion::WAYS]],
        cols: usize,
        out: &mut [[u32; motion::WAYS]],
    ) {
        motion::sad_quads_simd(input, cols, out);
    }

    fn keep_best(&self, sads: &[[u32; motion::WAYS]], mv: [i16; 2], best: &mut [motion::Motion]) {
        motion::keep_best_simd(sads, mv, best);
    }

    fn downscale_row(&self, top: &[u8], bottom: &[u8], out: &mut [u8]) {
        motion::downscale_row_simd(top, bottom, out);
    }

    fn tf_weights(
        &self,
        errors: &[u32; temporal_filter::QUADRANTS],
        distances: &[u32; temporal_filter::QUADRANTS],
        decay: u32,
        out: &mut [u32; temporal_filter::QUADRANTS],
    ) {
        temporal_filter::weights_simd(errors, distances, decay, out);
    }

    fn tf_accumulate(&self, pred: &[u16], weight: u32, accum: &mut [u32]) {
        temporal_filter::accumulate_simd(pred, weight, accum);
    }

    fn tf_normalize(&self, accum: &[u32], count: u32, out: &mut [u16]) {
        temporal_filter::normalize_simd(accum, count, out);
    }
}

/// Row lengths that end in every remainder of a group of `lanes`, with rows
/// shorter than one group among them.
#[cfg(test)]
fn tail_lengths(lanes: usize) -> core::ops::RangeInclusive<usize> {
    0..=3 * lanes
}

/// Output slots past the ones a kernel writes, which keep their value.
#[cfg(test)]
const GUARDS: usize = 5;

/// `len` samples below `2^bits` from `seed`, with `0` and `2^bits - 1` in
/// every fifth lane.
#[cfg(test)]
fn test_samples(len: usize, bits: u32, seed: u32) -> Vec<u16> {
    let max = ((1u32 << bits) - 1) as u16;
    let mut state = seed.wrapping_mul(0x9E37_79B9) | 1;
    (0..len)
        .map(|i| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match i % 5 {
                1 => max,
                3 => 0,
                _ => (state >> (32 - bits)) as u16,
            }
        })
        .collect()
}

#[cfg(test)]
mod timings;

#[cfg(test)]
mod tail_tests {
    use fearless_simd::{Level, dispatch};

    use super::*;

    fn expected<T: Copy + Default, const N: usize>(row: &[T]) -> [T; N] {
        let mut out = [T::default(); N];
        if row.len() >= N {
            out.copy_from_slice(&row[row.len() - N..]);
        } else {
            out[N - row.len()..].copy_from_slice(row);
        }
        out
    }

    #[test]
    fn register_last_group_loaders_match_reference() {
        let u8s: Vec<u8> = (1..=64).collect();
        let u16s: Vec<u16> = (0..32).map(|i| 0x1200 + i * 73).collect();
        let i16s: Vec<i16> = (0..16).map(|i| -500 + i * 91).collect();
        let u32s: Vec<u32> = (0..16).map(|i| 0x1020_3000 + i * 97).collect();
        let i32s: Vec<i32> = (0..16).map(|i| -100_000 + i * 17_321).collect();
        dispatch!(Level::baseline(), simd => {
            for len in 0..=32 {
                assert_eq!(<[u8; 16]>::from(load_last_u8x16(simd, &u8s[..len])), expected(&u8s[..len]));
                let (lo, hi) = load_last_u8x32(simd, &u8s[..len]);
                let mut got32 = [0u8; 32];
                got32[..16].copy_from_slice(&<[u8; 16]>::from(lo));
                got32[16..].copy_from_slice(&<[u8; 16]>::from(hi));
                assert_eq!(got32, expected(&u8s[..len]));
                assert_eq!(<[u16; 16]>::from(load_last_u16x16(simd, &u16s[..len])), expected(&u16s[..len]));
            }
            for len in 0..=16 {
                assert_eq!(<[u16; 8]>::from(load_last_u16x8(simd, &u16s[..len])), expected(&u16s[..len]));
                assert_eq!(<[i16; 8]>::from(load_last_i16x8(simd, &i16s[..len])), expected(&i16s[..len]));
                assert_eq!(<[u32; 8]>::from(load_last_u32x8(simd, &u32s[..len])), expected(&u32s[..len]));
                assert_eq!(<[i32; 8]>::from(load_last_i32x8(simd, &i32s[..len])), expected(&i32s[..len]));
                assert_eq!(<[i32; 4]>::from(load_last_i32x4(simd, &i32s[..len])), expected(&i32s[..len]));
            }
            for len in 0..8 {
                let mut want = [0u16; 8];
                want[..len].copy_from_slice(&u16s[..len]);
                let got: [u16; 8] = u64x2::simd_from(simd, pack_low_u16_8(&u16s[..len])).bitcast::<u16x8<_>>().into();
                assert_eq!(got, want);
                let mut want_bytes = [0u8; 8];
                want_bytes[8 - len..].copy_from_slice(&u8s[..len]);
                assert_eq!(pack_top_u8_8(&u8s[..len]).to_le_bytes(), want_bytes);
            }
        });
    }
}
