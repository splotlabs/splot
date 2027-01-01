// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rate-distortion optimized quantization of a block that codes its levels
//! with FSC (§ 5.20.7.27).
//!
//! These levels follow each other in scan order from the first nonzero one, in the
//! contexts of the samples to the left and above. So one pass in that order knows
//! the contexts of each level. It keeps the cheapest of the nearest level, one less,
//! and 0, by `J = D * 2^16 + lambda_q8 * R` with the units of [`super::rdoq`], where
//! `R` has the rate of the right and the lower sample with their nearest levels.
//! Zeros before the first level cost nothing, so the pass also finds the cheapest
//! place to start.

use super::{Coded, RdoqBlock, golomb_bits, shape_error};
use crate::encoder_syntax::{FSC_MAX_LEVEL, type_scan};
use crate::kernels::{EncoderKernels, KernelError};
use crate::rd::Bits;
use fearless_simd::{Simd, SimdBase, SimdInt, SimdNarrow, i32x4, i32x8};
use splot_core::coefficient::NUM_BASE_LEVELS;
use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::tile_payload::cdf::coeff_context::coeff_base_bob_ctx;

/// The costs of the FSC symbols of one block in 1/256 bit.
#[derive(Clone, Debug, Default)]
pub(crate) struct FscCosts {
    /// `coeff_base_idtx` by context.
    pub(crate) base: [[u32; 4]; 7],
    /// `coeff_br_idtx` by context.
    pub(crate) br: [[u32; 4]; 7],
    /// `coeff_base_bob` by context.
    pub(crate) first: [[u32; 3]; 3],
    /// `idtx_sign` by context.
    pub(crate) sign: [[u32; 2]; 9],
}

const MAX_LEVEL: u8 = FSC_MAX_LEVEL as u8;
/// The largest side of a block, and the row and the column of zeros before it.
pub(in crate::kernels) const SIDE: usize = 33;
/// The `idtx_sign` context by the sum of the three signs around, for a level below 4 and for others.
const SIGN_CONTEXTS: [[u8; 7]; 2] = [[6, 2, 2, 0, 1, 1, 5], [8, 4, 4, 0, 3, 3, 7]];

impl FscCosts {
    /// The cost of `level` between the levels `left` and `up`, without its sign and its remainder.
    #[inline]
    fn level(&self, level: u8, left: u8, up: u8) -> u32 {
        let base = self.base[usize::from(left.min(3) + up.min(3))][usize::from(level.min(3))];
        self.br_cost(base, level, left, up)
    }

    #[inline]
    fn first_level(&self, level: u8, bob_ctx: usize, left: u8, up: u8) -> u32 {
        let base = self.first[bob_ctx][usize::from(level.min(3)) - 1];
        self.br_cost(base, level, left, up)
    }

    #[inline]
    fn br_cost(&self, base: u32, level: u8, left: u8, up: u8) -> u32 {
        if level < 3 {
            return base;
        }
        let context = usize::from((left.min(5) + up.min(5)).min(6));
        base + self.br[context][usize::from(level.min(MAX_LEVEL) - 3)]
    }
}

/// Pack complete rows. Saturation before taking the magnitude preserves even
/// the capped value of `i32::MIN`, since `MAX_LEVEL` is less than 127.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn pack<const WIDTH: usize, S, I, W, B>(simd: S, levels: &[i32], grid: &mut [u8; SIDE * SIDE])
where
    S: Simd,
    I: SimdNarrow<S, Element = i32, Narrowed = W>,
    W: SimdNarrow<S, Element = i16, Narrowed = B>,
    B: SimdInt<S, Element = i8>,
{
    let stride = WIDTH + 1;
    let input = levels.chunks_exact(B::LEN);
    let output = grid[stride..].chunks_exact_mut(stride * (B::LEN / WIDTH));
    let cap = B::Unsigned::splat(simd, MAX_LEVEL);
    for (dst, src) in output.zip(input) {
        let load = |i: usize| I::from_slice(simd, &src[i * I::LEN..][..I::LEN]);
        let lo = load(0).saturating_narrow(load(1));
        let hi = load(2).saturating_narrow(load(3));
        let cells = lo.saturating_narrow(hi).unsigned_abs().min(cap);
        for (out, row) in dst
            .chunks_exact_mut(stride)
            .zip(cells.as_slice().chunks_exact(WIDTH))
        {
            out[1..].copy_from_slice(row);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(in crate::kernels) fn magnitude_token(
    backend: SimdBackend,
    width: usize,
    count: usize,
) -> Option<fearless_simd::Avx512> {
    if width == 32 && count >= 32 * 16 {
        backend.avx512_token()
    } else {
        None
    }
}

/// Fill the FSC contexts for a validated 4, 8, 16 or 32 column scan. Keep the zero border.
#[inline]
pub(in crate::kernels) fn magnitude_grid(
    backend: SimdBackend,
    width: usize,
    levels: &[i32],
    grid: &mut [u8; SIDE * SIDE],
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(s) = magnitude_token(backend, width, levels.len()) {
        s.vectorize(
            #[inline(always)]
            || pack::<32, _, fearless_simd::i32x16<_>, _, _>(s, levels, grid),
        );
        return;
    }
    match width {
        4 => {
            splot_core::with_simd!(backend, simd => pack::<4, _, i32x4<_>, _, _>(simd, levels, grid));
        }
        8 => {
            splot_core::with_simd!(backend, simd => pack::<8, _, i32x8<_>, _, _>(simd, levels, grid));
        }
        16 => {
            splot_core::with_simd!(backend, simd => pack::<16, _, i32x8<_>, _, _>(simd, levels, grid));
        }
        _ => {
            splot_core::with_simd!(backend, simd => pack::<32, _, i32x8<_>, _, _>(simd, levels, grid));
        }
    }
}

/// The sums over the scan positions before one.
#[derive(Clone, Copy, Default)]
struct Sums {
    rate: u64,
    error: i64,
    levels: usize,
}

#[inline]
fn fsc_price(lambda_q8: u64, rate: i64, error: i64) -> i128 {
    (i128::from(error) << 16) + i128::from(lambda_q8) * i128::from(rate)
}

/// Writes the levels of `coeffs` into `levels` and returns how many are nonzero
/// alongside their exact untyped [`Coded`] rate and error. `end` gives the rate
/// of the number of coded positions, `0` for an empty block.
pub(crate) fn rdoq_fsc<K: EncoderKernels>(
    (kernels, backend): (&K, SimdBackend),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    costs: &FscCosts,
    mut end: impl FnMut(usize) -> u32,
    lambda_q8: u64,
    (levels, dequant): (&mut [i32], &mut [i32]),
) -> Result<(usize, Option<Coded>), KernelError> {
    let (width, height) = (1usize << block.log2_width, 1usize << block.log2_height);
    let scan = type_scan(width, height, block.tx_type).map_err(|_| shape_error(block))?;
    if levels.len() != scan.len() {
        return Err(shape_error(block));
    }
    let quantizer = block.quantizer(128)?;
    let empty = end(0);
    if kernels.quantize(backend, &quantizer, coeffs, levels, dequant)? == 0 {
        return Ok((0, Some((Bits(u64::from(empty)), 0))));
    }
    let stride = width + 1;
    let mut grid = [0u8; SIDE * SIDE];
    let mut signs = [0i8; SIDE * SIDE];
    magnitude_grid(backend, width, levels, &mut grid);
    let mut sums = Sums::default();
    let mut remainder = 0u32;
    let mut start: Option<(i128, usize, i64, Sums)> = None;
    let leading = scan
        .iter()
        .position(|&pos| levels[usize::from(pos)] != 0)
        .unwrap_or(scan.len());
    for (c, &pos) in scan.iter().enumerate().skip(leading) {
        let pos = usize::from(pos);
        let at = pos + (pos >> block.log2_width) + stride + 1;
        let (left, up) = (grid[at - 1], grid[at - stride]);
        let nearest = levels[pos].unsigned_abs();
        if nearest == 0 {
            sums.rate += u64::from(costs.base[usize::from(left.min(3) + up.min(3))][0]);
            continue;
        }
        let has_right = (pos + 1) & (width - 1) != 0;
        let around = [
            has_right.then(|| (grid[at + 1], grid[at + 1 - stride])),
            (pos + width < scan.len()).then(|| (grid[at + stride], grid[at + stride - 1])),
        ];
        let sum = signs[at - 1] + signs[at - stride] + signs[at - stride - 1];
        let negative = levels[pos] < 0;
        let magnitude = i64::from(coeffs[pos].unsigned_abs());
        let bob_ctx = coeff_base_bob_ctx(c, scan.len());
        let candidate = |level: u32| {
            let own = level.min(FSC_MAX_LEVEL) as u8;
            let mut rate = costs.level(own, left, up);
            let (mut next, mut error, mut dq) = (remainder, 0, 0);
            if level > 0 {
                let context = SIGN_CONTEXTS[usize::from(level > 3)][(sum + 3) as usize];
                rate += costs.sign[usize::from(context)][usize::from(negative)];
                if level >= FSC_MAX_LEVEL {
                    let rest = level - FSC_MAX_LEVEL;
                    rate += golomb_bits(rest, remainder);
                    next = (rest + remainder) >> 1;
                }
                let signed = if negative {
                    -(level as i32)
                } else {
                    level as i32
                };
                dq = if level == nearest {
                    dequant[pos]
                } else {
                    quantizer.dequant_at(pos, signed)
                };
                let sample = i64::from(dq.unsigned_abs());
                error = sample * (sample - 2 * magnitude);
            }
            let mut both = rate;
            if let Some((right, above)) = around[0] {
                both += costs.level(right, own, above);
            }
            if let Some((below, before)) = around[1] {
                both += costs.level(below, before, own);
            }
            (
                fsc_price(lambda_q8, i64::from(both), error),
                level,
                rate,
                error,
                next,
                dq,
            )
        };
        let mut best = candidate(nearest);
        let cliff = if nearest <= 5 {
            NUM_BASE_LEVELS
        } else if nearest <= 8 {
            FSC_MAX_LEVEL - 1
        } else {
            nearest - 2
        };
        for level in [
            Some(nearest - 1),
            (nearest >= 3 && cliff < nearest - 1).then_some(cliff),
            (nearest >= 2).then_some(0),
        ]
        .into_iter()
        .flatten()
        {
            let other = candidate(level);
            if other.0 < best.0 {
                best = other;
            }
        }
        let (_, level, rate, error, next, dq) = best;
        remainder = next;
        if level != nearest {
            grid[at] = level.min(FSC_MAX_LEVEL) as u8;
            levels[pos] = if negative {
                -(level as i32)
            } else {
                level as i32
            };
            dequant[pos] = dq;
        }
        if level > 0 {
            signs[at] = if negative { -1 } else { 1 };
            let symbol = level.min(3) as usize;
            let context = usize::from(left.min(3) + up.min(3));
            let first_delta = i64::from(costs.first[bob_ctx][symbol - 1])
                - i64::from(costs.base[context][symbol]);
            let least = start.map_or(i128::MAX, |s| s.0);
            if fsc_price(lambda_q8, first_delta - sums.rate as i64, -sums.error) < least {
                let own_untyped = first_delta + i64::from(end(scan.len() - c));
                let here = fsc_price(lambda_q8, own_untyped - sums.rate as i64, -sums.error);
                if here < least {
                    start = Some((here, c, own_untyped, sums));
                }
            }
            sums.levels += 1;
        }
        sums.rate += u64::from(rate);
        sums.error += error;
    }
    let total = fsc_price(lambda_q8, sums.rate as i64, sums.error);
    let Some((_, first, own_untyped, before)) =
        start.filter(|s| total + s.0 < fsc_price(lambda_q8, i64::from(empty), 0))
    else {
        levels.fill(0);
        dequant.fill(0);
        return Ok((0, Some((Bits(u64::from(empty)), 0))));
    };
    let error = sums.error - before.error;
    let nonzero = sums.levels - before.levels;
    if before.levels > 0 {
        for &pos in &scan[..first] {
            let p = usize::from(pos);
            levels[p] = 0;
            dequant[p] = 0;
        }
        let coded = fsc_rate_q8(costs, scan, block.log2_width, levels)
            .map(|(coded_eob, coeff_bits)| (Bits(coeff_bits + u64::from(end(coded_eob))), error));
        return Ok((nonzero, coded));
    }
    let rate = (sums.rate - before.rate).saturating_add_signed(own_untyped);
    Ok((nonzero, Some((Bits(rate), error))))
}

/// Exact non-RDOQ FSC coefficient bit rate `(coded_eob, coeff_bits_q8)` for `levels`.
pub(crate) fn fsc_rate_q8(
    costs: &FscCosts,
    scan: &[u16],
    log2_w: u32,
    levels: &[i32],
) -> Option<(usize, u64)> {
    let bob = scan.iter().position(|&p| levels[usize::from(p)] != 0)?;
    let width = 1usize << log2_w;
    let stride = width + 1;
    let mut grid = [0u8; SIDE * SIDE];
    let mut signs = [0i8; SIDE * SIDE];
    let mut remainder = 0u32;
    let mut rate = 0u64;
    for (c, &pos) in scan.iter().enumerate().skip(bob) {
        let pos = usize::from(pos);
        let at = pos + (pos >> log2_w) + stride + 1;
        let (left, up) = (grid[at - 1], grid[at - stride]);
        let abs_l = levels[pos].unsigned_abs();
        let own = abs_l.min(FSC_MAX_LEVEL) as u8;
        rate += u64::from(if c == bob {
            costs.first_level(own, coeff_base_bob_ctx(bob, scan.len()), left, up)
        } else {
            costs.level(own, left, up)
        });
        if abs_l > 0 {
            let sum = signs[at - 1] + signs[at - stride] + signs[at - stride - 1];
            let ctx = SIGN_CONTEXTS[usize::from(abs_l > 3)][(sum + 3) as usize];
            let negative = levels[pos] < 0;
            rate += u64::from(costs.sign[usize::from(ctx)][usize::from(negative)]);
            if abs_l >= FSC_MAX_LEVEL {
                let rest = abs_l - FSC_MAX_LEVEL;
                rate += u64::from(golomb_bits(rest, remainder));
                remainder = (rest + remainder) >> 1;
            }
            grid[at] = own;
            signs[at] = if negative { -1 } else { 1 };
        }
    }
    Some((scan.len() - bob, rate))
}
