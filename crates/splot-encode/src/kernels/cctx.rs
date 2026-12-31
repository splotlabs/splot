// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Forward cross-chroma transform: the transpose of the decoder's § 7.14.6
//! rotation of the U and V coefficients, and the U/V energy sums that choose
//! the rotation.

#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto as _};
use fearless_simd::{
    Bytes as _, Level, Select as _, Simd, SimdBase as _, SimdCvtFloat as _, SimdCvtTruncate as _,
    SimdInt as _, SimdIntWiden as _, SimdMask as _, f32x8, i32x8, i64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, CCTX_MTX, qm_weighted_quantizer};

#[cfg(test)]
use super::quantize::{Quantizer, quantize_scalar};
#[cfg(test)]
use splot_recon::math::round2_signed_i32;

use super::{KernelError, WideProducts, copy_short, fresh_lanes, load_last_i32x8, store_last};

const LANES: usize = 8;
/// `CCTX_PREC_BITS` (§ 3).
const PREC_BITS: u32 = 8;
/// Inputs are clipped here, so a rotation of two inputs fits in `i32`.
const INPUT_BOUND: i32 = 1 << 22;

/// `[Σ u², Σ v², Σ u·v]` over the shorter of `u` and `v`.
#[cfg(test)]
pub(crate) fn stats_scalar(_: SimdBackend, u: &[i32], v: &[i32]) -> [i64; 3] {
    u.iter().zip(v).fold([0; 3], |[uu, vv, uv], (&a, &b)| {
        let (a, b) = (i64::from(a), i64::from(b));
        [uu + a * a, vv + b * b, uv + a * b]
    })
}

/// [`stats_scalar`] in four `i64` lanes.
pub(crate) fn stats_simd(backend: SimdBackend, u: &[i32], v: &[i32]) -> [i64; 3] {
    let len = u.len().min(v.len());
    super::encode_simd!(Some(backend), simd => match stats_products(simd.level(), len) {
        WideProducts::Generic => stats_generic(simd, u, v),
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(avx2) => stats_native_with_tail(simd, avx2, u, v),
    })
}

#[inline]
pub(super) fn stats_products(level: Level, len: usize) -> WideProducts {
    if len >= LANES {
        WideProducts::for_level(level)
    } else {
        WideProducts::Generic
    }
}

#[inline]
pub(super) fn stats_generic<S: Simd>(simd: S, u: &[i32], v: &[i32]) -> [i64; 3] {
    stats_with_chunks(simd, u, v, |a, b| chunk_stats(simd, a, b))
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn stats_native_with_tail<S: Simd>(simd: S, avx2: Avx2, u: &[i32], v: &[i32]) -> [i64; 3] {
    stats_with_chunks(simd, u, v, |a, b| chunk_stats_avx2(avx2, a, b))
}

#[cfg(all(test, target_arch = "x86_64"))]
fearless_simd::kernel!(
    #[inline]
    pub(super) fn stats_native(avx2: Avx2, u: &[i32], v: &[i32]) -> [i64; 3] {
        stats_native_with_tail(avx2, avx2, u, v)
    }
);

#[inline]
fn stats_with_chunks<S: Simd>(
    simd: S,
    u: &[i32],
    v: &[i32],
    full: impl FnOnce(&[[i32; LANES]], &[[i32; LANES]]) -> [i64; 3],
) -> [i64; 3] {
    let len = u.len().min(v.len());
    let (u, v) = (&u[..len], &v[..len]);
    let sums = full(u.as_chunks::<LANES>().0, v.as_chunks::<LANES>().0);
    let fresh = len % LANES;
    if fresh == 0 {
        return sums;
    }
    let keep = i32x8::load_array(simd, fresh_lanes(fresh));
    let (a, b) = (
        load_last_i32x8(simd, u) & keep,
        load_last_i32x8(simd, v) & keep,
    );
    let products = [a.widening_mul(a), b.widening_mul(b), a.widening_mul(b)];
    let mut sums = sums;
    for (sum, (lo, hi)) in sums.iter_mut().zip(products) {
        *sum += (lo + hi).reduce_sum();
    }
    sums
}

/// [`stats_scalar`] of whole eight-lane chunks.
#[inline]
fn chunk_stats<S: Simd>(simd: S, u: &[[i32; 8]], v: &[[i32; 8]]) -> [i64; 3] {
    let zero = i64x4::splat(simd, 0);
    let (mut uu, mut vv, mut uv) = (zero, zero, zero);
    for (a, b) in u.iter().zip(v) {
        let a = i32x8::load_array_ref(simd, a);
        let b = i32x8::load_array_ref(simd, b);
        let (al, ah) = a.widening_mul(a);
        let (bl, bh) = b.widening_mul(b);
        let (cl, ch) = a.widening_mul(b);
        uu += al + ah;
        vv += bl + bh;
        uv += cl + ch;
    }
    [uu.reduce_sum(), vv.reduce_sum(), uv.reduce_sum()]
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// [`chunk_stats`] from the signed products of the even and of the odd
    /// `i32` lanes: a sum takes its eight products in any order, so no lane
    /// moves back into place.
    #[inline]
    fn chunk_stats_avx2(t: Avx2, u: &[[i32; 8]], v: &[[i32; 8]]) -> [i64; 3] {
        use core::arch::x86_64::{_mm256_add_epi64, _mm256_setzero_si256};
        let mut sums = [_mm256_setzero_si256(); 3];
        for (a, b) in u.iter().zip(v) {
            let (a, b) = (
                i32x8::load_array_ref(t, a).into(),
                i32x8::load_array_ref(t, b).into(),
            );
            for (sum, (x, y)) in sums.iter_mut().zip([(a, a), (b, b), (a, b)]) {
                *sum = _mm256_add_epi64(*sum, super::lane_products(t, x, y));
            }
        }
        sums.map(|sum| {
            let lanes: i64x4<Avx2> = sum.simd_into(t);
            lanes.reduce_sum()
        })
    }
);

/// One rotated pair: `(cos·u + sin·v, cos·v − sin·u) >> CCTX_PREC_BITS`.
#[cfg(test)]
fn rotate_pair(u: i32, v: i32, [cos, sin]: [i32; 2]) -> (i32, i32) {
    let (u, v) = (
        u.clamp(-INPUT_BOUND, INPUT_BOUND),
        v.clamp(-INPUT_BOUND, INPUT_BOUND),
    );
    (
        round2_signed_i32(cos * u + sin * v, PREC_BITS),
        round2_signed_i32(cos * v - sin * u, PREC_BITS),
    )
}

/// Rotates each `(u, v)` by [`rotate_pair`]: the coefficients whose
/// § 7.14.6 inverse with `[cos, sin]` returns `(u, v)`.
#[cfg(test)]
pub(crate) fn rotate_scalar(_: SimdBackend, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    for (cu, cv) in u.iter_mut().zip(v.iter_mut()) {
        (*cu, *cv) = rotate_pair(*cu, *cv, rotation);
    }
}

/// [`rotate_scalar`] in eight lanes.
pub(crate) fn rotate_simd(backend: SimdBackend, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    super::encode_simd!(Some(backend), simd => rotate_kernel(simd, u, v, rotation));
}

/// The final group ([`last_group`]) is rotated from the original
/// coefficients before the loop and stored after it, so no load follows an
/// overlapping store; its lanes that the whole groups take hold what the
/// loop stores there.
#[inline]
fn rotate_kernel<S: Simd>(simd: S, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    let len = u.len().min(v.len());
    let (u, v) = (&mut u[..len], &mut v[..len]);
    let last = (!len.is_multiple_of(LANES)).then(|| {
        let (ru, rv) = rotate(load_last_i32x8(simd, u), load_last_i32x8(simd, v), rotation);
        (<[i32; LANES]>::from(ru), <[i32; LANES]>::from(rv))
    });
    let (mut u_chunks, mut v_chunks) = (u.chunks_exact_mut(LANES), v.chunks_exact_mut(LANES));
    for (cu, cv) in (&mut u_chunks).zip(&mut v_chunks) {
        let (ru, rv) = rotate(
            i32x8::from_slice(simd, cu),
            i32x8::from_slice(simd, cv),
            rotation,
        );
        ru.store_slice(cu);
        rv.store_slice(cv);
    }
    if let Some((ru, rv)) = last {
        store_last(u, &ru);
        store_last(v, &rv);
    }
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn round_rotation(t: Neon, input: [i32; LANES]) -> [i32; LANES] {
        use core::arch::aarch64::{vrshrq_n_s32, vsraq_n_s32};
        use fearless_simd::{Neon, SimdCombine as _, SimdFrom as _, SimdSplit as _, i32x4};

        let round = |v: i32x4<Neon>| {
            let v = v.into();
            let biased_for_signed_ties = vsraq_n_s32::<31>(v, v);
            i32x4::simd_from(
                t,
                vrshrq_n_s32::<{ PREC_BITS as i32 }>(biased_for_signed_ties),
            )
        };
        let (lo, hi) = i32x8::load_array(t, input).split();
        round(lo).combine(round(hi)).to_array()
    }
);

/// The forward rotation of eight lanes, `(cos·u + sin·v, cos·v − sin·u) >>
/// CCTX_PREC_BITS` of inputs clamped to `INPUT_BOUND`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn rotate<S: Simd>(u: i32x8<S>, v: i32x8<S>, [cos, sin]: [i32; 2]) -> (i32x8<S>, i32x8<S>) {
    let round = |sum: i32x8<S>| {
        #[cfg(target_arch = "aarch64")]
        {
            let simd = fearless_simd::ExtractToken::token(&sum);
            if let Some(t) = simd.level().as_neon() {
                return i32x8::load_array(simd, round_rotation(t, sum.to_array()));
            }
        }
        (sum + (1 << (PREC_BITS - 1)) + (sum >> 31)) >> PREC_BITS
    };
    let (u, v) = (
        u.clamp(-INPUT_BOUND, INPUT_BOUND),
        v.clamp(-INPUT_BOUND, INPUT_BOUND),
    );
    (round(u * cos + v * sin), round(v * cos - u * sin))
}

/// Per-plane coefficient-domain proxy metrics for one CCTX candidate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CctxPlaneProxy {
    /// Sum of squared dequantization errors across active coefficients.
    pub(crate) err_sum: u64,
    /// Number of non-zero quantized levels (`|L| >= 1`).
    pub(crate) nnz: u32,
    /// Number of quantized levels with magnitude `|L| >= 2`.
    pub(crate) gt1: u32,
    /// Number of quantized levels with magnitude `|L| >= 4`.
    pub(crate) gt3: u32,
    /// Estimated Golomb bits `Σ 2 * floor(log2(|L| / 5))` over `|L| >= 5`.
    pub(crate) golomb_bits: u32,
    /// Whether any AC coefficient (`pos > 0`) quantized to a non-zero level.
    pub(crate) has_ac: bool,
    /// Highest raster position with a non-zero quantized level (`0` when `nnz == 0`).
    pub(crate) max_pos: u16,
}

/// Joint `[U, V]` coefficient-domain proxy metrics for one CCTX angle.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CctxAngleProxy {
    /// Metrics for `[U, V]`.
    pub(crate) planes: [CctxPlaneProxy; 2],
}

#[derive(Clone, Copy)]
struct ProxyStep {
    q2: u32,
    max_level: u32,
    zero_below: i32,
    reciprocal: f32,
}

impl ProxyStep {
    #[inline]
    fn from_q2(
        q2: u32,
        dq_denom: u32,
        denom_shift: u32,
        limit: u32,
        rounding_q8: u32,
    ) -> Result<Self, KernelError> {
        if q2 < 8 * dq_denom || q2 >= 1 << 24 {
            return Err(KernelError::InvalidQuantizer { q2, dq_denom });
        }
        let shift = 3 + denom_shift;
        let target = (limit << shift) - 4;
        let first = ((q2 + 4) >> shift).min(limit);
        let threshold = (256 - rounding_q8) * first;
        Ok(Self {
            q2,
            max_level: target.div_ceil(q2),
            zero_below: (threshold >> 8) as i32 + i32::from(rounding_q8 != 0),
            reciprocal: (8.0 * f64::from(dq_denom) / f64::from(q2)) as f32,
        })
    }
}

#[derive(Clone, Copy)]
struct ProxyStepLanes<S: Simd> {
    q2: i32x8<S>,
    max_level: i32x8<S>,
    reciprocal: f32x8<S>,
    zero_below: i32x8<S>,
}

impl<S: Simd> ProxyStepLanes<S> {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn from_steps(simd: S, steps: &[ProxyStep; LANES]) -> Self {
        Self {
            q2: i32x8::from_fn(simd, |i| steps[i].q2 as i32),
            max_level: i32x8::from_fn(simd, |i| steps[i].max_level as i32),
            reciprocal: f32x8::from_fn(simd, |i| steps[i].reciprocal),
            zero_below: i32x8::from_fn(simd, |i| steps[i].zero_below),
        }
    }
}

#[derive(Clone, Copy)]
struct ProxyShared<S: Simd> {
    shift: i32x8<S>,
    limit: i32x8<S>,
    threshold: i32x8<S>,
}

#[derive(Clone, Copy)]
struct PlaneAcc<S: Simd> {
    err: i64x4<S>,
    nnz: u32,
    gt1: u32,
    gt3: u32,
    golomb_bits: u32,
    has_ac: bool,
    max_pos: u16,
}

impl<S: Simd> PlaneAcc<S> {
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn zero(simd: S) -> Self {
        Self {
            err: i64x4::splat(simd, 0),
            nnz: 0,
            gt1: 0,
            gt3: 0,
            golomb_bits: 0,
            has_ac: false,
            max_pos: 0,
        }
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn finish(self) -> CctxPlaneProxy {
        CctxPlaneProxy {
            err_sum: self.err.reduce_sum().cast_unsigned(),
            nnz: self.nnz,
            gt1: self.gt1,
            gt3: self.gt3,
            golomb_bits: self.golomb_bits,
            has_ac: self.has_ac,
            max_pos: self.max_pos,
        }
    }
}

/// Scalar reference for [`proxy_metrics_simd`].
#[cfg(test)]
pub(crate) fn proxy_metrics_scalar(
    backend: SimdBackend,
    u: &[i32],
    v: &[i32],
    (u_dc_q2, u_ac_q2, v_dc_q2, v_ac_q2, dq_denom, bit_depth, rounding_q8): (
        u32,
        u32,
        u32,
        u32,
        u32,
        BitDepth,
        u32,
    ),
    qm: [Option<&[u8]>; 2],
) -> Result<[CctxAngleProxy; 7], KernelError> {
    let len = u.len().min(v.len());
    let u_q = Quantizer::new(u_dc_q2, u_ac_q2, dq_denom, bit_depth, rounding_q8)?
        .with_weights(qm[0].map(|w| &w[..w.len().min(len)]))?;
    let v_q = Quantizer::new(v_dc_q2, v_ac_q2, dq_denom, bit_depth, rounding_q8)?
        .with_weights(qm[1].map(|w| &w[..w.len().min(len)]))?;
    let mut out = [CctxAngleProxy::default(); 7];
    if len == 0 {
        return Ok(out);
    }
    let (mut cu, mut cv) = (vec![0i32; len], vec![0i32; len]);
    let (mut levels, mut dequant) = (vec![0i32; len], vec![0i32; len]);
    let plane_proxy = |coeffs: &[i32], levels: &[i32], dq: &[i32]| -> CctxPlaneProxy {
        let mut p = CctxPlaneProxy::default();
        for (i, ((&c, &lvl), &d)) in coeffs.iter().zip(levels).zip(dq).enumerate() {
            let e = u64::from(c.unsigned_abs().abs_diff(d.unsigned_abs()));
            p.err_sum = p.err_sum.wrapping_add(e * e);
            let mag = lvl.unsigned_abs();
            if mag > 0 {
                p.nnz += 1;
                p.gt1 += u32::from(mag > 1);
                p.gt3 += u32::from(mag > 3);
                if mag >= 5 {
                    p.golomb_bits += 2 * (mag / 5).ilog2();
                }
                p.has_ac |= i > 0;
                p.max_pos = i as u16;
            }
        }
        p
    };
    for (angle, dst) in out.iter_mut().enumerate() {
        if angle == 0 {
            cu.copy_from_slice(&u[..len]);
            cv.copy_from_slice(&v[..len]);
        } else {
            let rot = CCTX_MTX[angle - 1];
            for (i, (&au, &av)) in u[..len].iter().zip(&v[..len]).enumerate() {
                (cu[i], cv[i]) = rotate_pair(au, av, rot);
            }
        }
        quantize_scalar(backend, &u_q, &cu, &mut levels, &mut dequant)?;
        dst.planes[0] = plane_proxy(&cu, &levels, &dequant);
        quantize_scalar(backend, &v_q, &cv, &mut levels, &mut dequant)?;
        dst.planes[1] = plane_proxy(&cv, &levels, &dequant);
    }
    Ok(out)
}

#[inline]
fn validate_proxy_quant(
    len: usize,
    (u_dc_q2, u_ac_q2, v_dc_q2, v_ac_q2, dq_denom, bit_depth, rounding_q8): (
        u32,
        u32,
        u32,
        u32,
        u32,
        BitDepth,
        u32,
    ),
    qm: [Option<&[u8]>; 2],
) -> Result<([ProxyStep; 2], [ProxyStep; 2], u32, u32), KernelError> {
    if rounding_q8 > 128 {
        return Err(KernelError::InvalidRounding { rounding_q8 });
    }
    if !dq_denom.is_power_of_two() || dq_denom > 8 {
        return Err(KernelError::InvalidQuantizer {
            q2: u_dc_q2,
            dq_denom,
        });
    }
    let denom_shift = dq_denom.trailing_zeros();
    let limit = (1u32 << (7 + u32::from(bit_depth.bits()))) - 1;
    let u_dc = ProxyStep::from_q2(u_dc_q2, dq_denom, denom_shift, limit, rounding_q8)?;
    let u_ac = ProxyStep::from_q2(u_ac_q2, dq_denom, denom_shift, limit, rounding_q8)?;
    let v_dc = ProxyStep::from_q2(v_dc_q2, dq_denom, denom_shift, limit, rounding_q8)?;
    let v_ac = ProxyStep::from_q2(v_ac_q2, dq_denom, denom_shift, limit, rounding_q8)?;
    for ((dc_q2, ac_q2), weights) in [((u_dc_q2, u_ac_q2), qm[0]), ((v_dc_q2, v_ac_q2), qm[1])] {
        if let Some(weights) = weights {
            for (i, &m) in weights.iter().take(len).enumerate() {
                let q2 = qm_weighted_quantizer(if i == 0 { dc_q2 } else { ac_q2 }, i32::from(m));
                ProxyStep::from_q2(q2, dq_denom, denom_shift, limit, rounding_q8)?;
            }
        }
    }
    Ok(([u_dc, u_ac], [v_dc, v_ac], denom_shift, limit))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn eval_plane_chunk<S: Simd>(
    simd: S,
    c: i32x8<S>,
    steps: &ProxyStepLanes<S>,
    shared: &ProxyShared<S>,
    base: usize,
    is_dc_chunk: bool,
    acc: &mut PlaneAcc<S>,
) {
    let a = c.unsigned_abs();
    let active = a.simd_ge(steps.zero_below.cast_unsigned());
    let nz_mask = active.to_bitmask() as u8;
    if nz_mask == 0 {
        let (lo, hi) = c.widening_mul(c);
        acc.err += lo + hi;
        return;
    }
    let zero = i32x8::splat(simd, 0);
    let clamped = a.min(shared.limit.cast_unsigned()).cast_signed();
    let estimate = i32x8::truncate_from(f32x8::float_from(clamped) * steps.reciprocal);
    let product = estimate * steps.q2 + 4;
    let r0 = product >> shared.shift;
    let r1 = ((product + steps.q2) >> shared.shift).min(shared.limit);
    let r2 = ((product + steps.q2 + steps.q2) >> shared.shift).min(shared.limit);
    let stay = r1.simd_gt(clamped);
    let (r, next) = (stay.select(r0, r1), stay.select(r1, r2));
    let level = stay.select(estimate, estimate + 1).min(steps.max_level);
    let up = ((clamped - r) << 8).simd_gt((next - r) * shared.threshold);
    let mag = active.select(up.select(level + 1, level), zero);

    let negative = c.simd_lt(0);
    let dq = ((mag * steps.q2 + 4) >> shared.shift).min(shared.limit - negative.to_vector());
    let dq = negative.select(zero - dq, dq);
    let err = c - dq;
    let (lo, hi) = err.widening_mul(err);
    acc.err += lo + hi;

    acc.nnz += nz_mask.count_ones();
    acc.gt1 += (mag.simd_gt(i32x8::splat(simd, 1)).to_bitmask() as u8).count_ones();
    acc.gt3 += (mag.simd_gt(i32x8::splat(simd, 3)).to_bitmask() as u8).count_ones();

    let ge5 = mag.simd_ge(i32x8::splat(simd, 5));
    if ge5.to_bitmask() != 0 {
        let bits = f32x8::float_from(mag).bitcast::<i32x8<S>>();
        let log = ((bits + i32x8::splat(simd, 0x0060_0000)) >> 23) - i32x8::splat(simd, 130);
        acc.golomb_bits += (ge5.select(log, zero).reduce_sum() as u32) * 2;
    }

    let ac_mask = if is_dc_chunk { nz_mask & !1 } else { nz_mask };
    acc.has_ac |= ac_mask != 0;
    let lane = 7 - nz_mask.leading_zeros() as usize;
    acc.max_pos = (base + lane) as u16;
}

#[derive(Clone, Copy)]
struct ProxyKernelSpec<'a> {
    u_base: [ProxyStep; 2],
    v_base: [ProxyStep; 2],
    qm: [Option<&'a [u8]>; 2],
    dq_denom: u32,
    denom_shift: u32,
    limit: u32,
    rounding_q8: u32,
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn chunk_steps<S: Simd>(
    simd: S,
    base: usize,
    [dc, ac]: [ProxyStep; 2],
    qm: Option<&[u8]>,
    spec: &ProxyKernelSpec<'_>,
) -> ProxyStepLanes<S> {
    if let Some(weights) = qm
        && base < weights.len()
    {
        let steps: [ProxyStep; LANES] = core::array::from_fn(|j| {
            let pos = base + j;
            let base_step = if pos == 0 { dc } else { ac };
            match weights.get(pos) {
                Some(&m) => {
                    let q2 = qm_weighted_quantizer(base_step.q2, i32::from(m));
                    ProxyStep::from_q2(
                        q2,
                        spec.dq_denom,
                        spec.denom_shift,
                        spec.limit,
                        spec.rounding_q8,
                    )
                    .unwrap_or(base_step)
                }
                None => base_step,
            }
        });
        return ProxyStepLanes::from_steps(simd, &steps);
    }
    let mut steps = [ac; LANES];
    if base == 0 {
        steps[0] = dc;
    }
    ProxyStepLanes::from_steps(simd, &steps)
}

/// Computes `[CctxAngleProxy; 7]` (`0` = plain, `1..=6` = `CCTX_MTX[0..6]`) in
/// 8-lane SIMD without heap allocation.
///
/// # Errors
/// Returns [`KernelError::InvalidQuantizer`] or
/// [`KernelError::InvalidRounding`] for invalid quantization parameters.
pub(crate) fn proxy_metrics_simd(
    backend: SimdBackend,
    u: &[i32],
    v: &[i32],
    quant: (u32, u32, u32, u32, u32, BitDepth, u32),
    qm: [Option<&[u8]>; 2],
) -> Result<[CctxAngleProxy; 7], KernelError> {
    let len = u.len().min(v.len());
    let (u_base, v_base, denom_shift, limit) = validate_proxy_quant(len, quant, qm)?;
    if len == 0 {
        return Ok([CctxAngleProxy::default(); 7]);
    }
    let spec = ProxyKernelSpec {
        u_base,
        v_base,
        qm,
        dq_denom: quant.4,
        denom_shift,
        limit,
        rounding_q8: quant.6,
    };
    Ok(super::encode_simd!(Some(backend), simd => {
        proxy_metrics_kernel(simd, &u[..len], &v[..len], &spec)
    }))
}

#[inline]
fn proxy_metrics_kernel<S: Simd>(
    simd: S,
    u: &[i32],
    v: &[i32],
    spec: &ProxyKernelSpec<'_>,
) -> [CctxAngleProxy; 7] {
    let shared = ProxyShared {
        shift: i32x8::splat(simd, (3 + spec.denom_shift) as i32),
        limit: i32x8::splat(simd, spec.limit as i32),
        threshold: i32x8::splat(simd, (256 - spec.rounding_q8) as i32),
    };
    let mut acc = [[PlaneAcc::zero(simd); 2]; 7];
    let mut eval_group = |base: usize, cu: i32x8<S>, cv: i32x8<S>| {
        let is_dc_chunk = base == 0;
        let u_steps = chunk_steps(simd, base, spec.u_base, spec.qm[0], spec);
        let v_steps = chunk_steps(simd, base, spec.v_base, spec.qm[1], spec);
        eval_plane_chunk(
            simd,
            cu,
            &u_steps,
            &shared,
            base,
            is_dc_chunk,
            &mut acc[0][0],
        );
        eval_plane_chunk(
            simd,
            cv,
            &v_steps,
            &shared,
            base,
            is_dc_chunk,
            &mut acc[0][1],
        );
        for (angle_idx, &rot) in CCTX_MTX.iter().enumerate() {
            let (ru, rv) = rotate(cu, cv, rot);
            let dst = &mut acc[angle_idx + 1];
            eval_plane_chunk(simd, ru, &u_steps, &shared, base, is_dc_chunk, &mut dst[0]);
            eval_plane_chunk(simd, rv, &v_steps, &shared, base, is_dc_chunk, &mut dst[1]);
        }
    };

    let (u_chunks, u_tail) = u.as_chunks::<LANES>();
    let (v_chunks, v_tail) = v.as_chunks::<LANES>();
    for (idx, (uc, vc)) in u_chunks.iter().zip(v_chunks).enumerate() {
        eval_group(
            idx * LANES,
            i32x8::load_array_ref(simd, uc),
            i32x8::load_array_ref(simd, vc),
        );
    }
    if !u_tail.is_empty() {
        let (mut u_pad, mut v_pad) = ([0i32; LANES], [0i32; LANES]);
        copy_short(&mut u_pad[..u_tail.len()], u_tail);
        copy_short(&mut v_pad[..v_tail.len()], v_tail);
        eval_group(
            u_chunks.len() * LANES,
            i32x8::load_array(simd, u_pad),
            i32x8::load_array(simd, v_pad),
        );
    }

    acc.map(|[pu, pv]| CctxAngleProxy {
        planes: [pu.finish(), pv.finish()],
    })
}

#[cfg(test)]
mod tests {
    use crate::kernels::{
        EncoderKernels, GUARDS, ScalarKernels, SimdKernels, tail_lengths, test_samples,
    };
    use proptest::prelude::*;
    use splot_recon::{BitDepth, CCTX_MTX, max_quantizer_index, quantizer_value};

    use super::*;

    type ProxyQuantTuple = (u32, u32, u32, u32, u32, BitDepth, u32);

    fn proxy_quant() -> impl Strategy<Value = ProxyQuantTuple> {
        (
            any::<bool>(),
            0u32..=1000,
            -64i32..=64,
            -64i32..=64,
            -64i32..=64,
            -64i32..=64,
            0u32..=3,
            0u32..=128,
        )
            .prop_map(
                |(ten, qi, du_dc, du_ac, dv_dc, dv_ac, denom_log2, rounding)| {
                    let bd = if ten { BitDepth::Ten } else { BitDepth::Eight };
                    let qindex = qi % (max_quantizer_index(bd) + 1);
                    let mut denom = 1u32 << denom_log2;
                    let u_dc = quantizer_value(qindex, du_dc, bd);
                    let u_ac = quantizer_value(qindex, du_ac, bd);
                    let v_dc = quantizer_value(qindex, dv_dc, bd);
                    let v_ac = quantizer_value(qindex, dv_ac, bd);
                    let min_q = u_dc.min(u_ac).min(v_dc).min(v_ac);
                    while 8 * denom > min_q {
                        denom >>= 1;
                    }
                    (u_dc, u_ac, v_dc, v_ac, denom.max(1), bd, rounding)
                },
            )
    }

    fn proxy_qm(max_len: usize) -> impl Strategy<Value = Option<Vec<u8>>> {
        prop_oneof![
            Just(None),
            proptest::collection::vec(30u8..=242, 0..=max_len).prop_map(Some),
        ]
    }

    fn proxy_coeff() -> impl Strategy<Value = i32> {
        prop_oneof![
            4 => -1024i32..=1024,
            3 => -65_536i32..=65_536,
            2 => -INPUT_BOUND..=INPUT_BOUND,
            1 => Just(0),
            1 => Just(INPUT_BOUND),
            1 => Just(-INPUT_BOUND),
        ]
    }

    #[test]
    fn stats_widens_signed_products_in_every_lane() {
        let backend = crate::test_simd_backend();
        for lane in 0..16 {
            let (mut u, mut v) = ([1; 16], [-1; 16]);
            u[lane] = i32::MIN;
            v[lane] = i32::MAX;
            assert_eq!(stats_simd(backend, &u, &v), stats_scalar(backend, &u, &v));
        }
    }

    #[test]
    fn rotation_rounds_halfway_values_away_from_zero() {
        let backend = crate::test_simd_backend();
        let u = [127, 128, 129, -127, -128, -129, 384, -384];
        let (mut actual, mut expected) = ((u, [0; 8]), (u, [0; 8]));
        rotate_scalar(backend, &mut expected.0, &mut expected.1, [181, 181]);
        rotate_simd(backend, &mut actual.0, &mut actual.1, [181, 181]);
        assert_eq!(actual, expected);
    }

    proptest! {
        /// U and V of asymmetric ranges, past the input bound too, and odd lengths.
        #[test]
        fn simd_matches_scalar(
            u in prop::collection::vec(-6_000_000i32..900_000, 0..70),
            v in prop::collection::vec(-40_000i32..5_000_000, 0..70),
            rotation in 0..6usize,
        ) {
            let backend = crate::test_simd_backend();
            prop_assert_eq!(stats_scalar(backend, &u, &v), stats_simd(backend, &u, &v));
            let len = u.len().min(v.len());
            let (mut su, mut sv) = (u[..len].to_vec(), v[..len].to_vec());
            let (mut vu, mut vv) = (su.clone(), sv.clone());
            rotate_scalar(backend, &mut su, &mut sv, CCTX_MTX[rotation]);
            rotate_simd(backend, &mut vu, &mut vv, CCTX_MTX[rotation]);
            prop_assert_eq!((su, sv), (vu, vv));
        }

        /// The decoder's inverse of a rotation returns `(u, v)` within the
        /// rounding of two steps and the 0.2% gain of `Cctx_Mtx`.
        #[test]
        fn inverse_undoes_rotation(
            u in -70_000i32..90_000,
            v in -90_000i32..60_000,
            rotation in 0..6usize,
        ) {
            let backend = crate::test_simd_backend();
            let [c, s] = CCTX_MTX[rotation];
            let (mut p, mut q) = ([u], [v]);
            rotate_simd(backend, &mut p, &mut q, [c, s]);
            let back_u = round2_signed_i32(p[0] * c - q[0] * s, PREC_BITS);
            let back_v = round2_signed_i32(p[0] * s + q[0] * c, PREC_BITS);
            let slack = 2 + (u.abs() + v.abs()) / 256;
            prop_assert!((back_u - u).abs() <= slack && (back_v - v).abs() <= slack);
        }

        #[test]
        fn proxy_metrics_simd_matches_scalar(
            u in prop::collection::vec(proxy_coeff(), 0..80),
            v in prop::collection::vec(proxy_coeff(), 0..80),
            quant in proxy_quant(),
            u_qm in proxy_qm(96),
            v_qm in proxy_qm(96),
        ) {
            let backend = crate::test_simd_backend();
            let qm = [u_qm.as_deref(), v_qm.as_deref()];
            let expected = ScalarKernels.cctx_proxy_metrics(backend, &u, &v, quant, qm);
            let actual = SimdKernels.cctx_proxy_metrics(backend, &u, &v, quant, qm);
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn proxy_metrics_simd_matches_scalar_large_blocks(
            len in 64usize..=1024,
            quant in proxy_quant(),
            use_qm in any::<bool>(),
            seed in any::<u32>(),
        ) {
            let backend = crate::test_simd_backend();
            let make = |s| -> Vec<i32> {
                test_samples(len, 16, s)
                    .into_iter()
                    .map(|x| ((i32::from(x) - 32_768) * 128).clamp(-INPUT_BOUND, INPUT_BOUND))
                    .collect()
            };
            let (u, v) = (make(seed), make(seed.wrapping_add(1)));
            let weights: Vec<u8> = (0..len).map(|i| 30 + ((i * 19) % 213) as u8).collect();
            let qm = if use_qm {
                [Some(weights.as_slice()), Some(weights.as_slice())]
            } else {
                [None, None]
            };
            prop_assert_eq!(
                proxy_metrics_simd(backend, &u, &v, quant, qm),
                proxy_metrics_scalar(backend, &u, &v, quant, qm),
            );
        }
    }

    #[test]
    fn proxy_metrics_matches_scalar_at_every_tail_length() {
        let backend = crate::test_simd_backend();
        let weights: Vec<u8> = (0..32).map(|i| 32 + ((i * 17) % 200) as u8).collect();
        for len in tail_lengths(LANES) {
            let values = |seed| -> Vec<i32> {
                test_samples(len + GUARDS, 16, seed)
                    .iter()
                    .map(|&x| ((i32::from(x) - 32_768) * 128).clamp(-INPUT_BOUND, INPUT_BOUND))
                    .collect()
            };
            let (u, v) = (values(3), values(7));
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                for denom in [1, 2, 4, 8] {
                    let quant = (64, 80, 96, 128, denom, bd, 96);
                    for qm in [
                        [None, None],
                        [Some(&weights[..len.min(weights.len())]), None],
                        [Some(&weights[..]), Some(&weights[..len / 2])],
                    ] {
                        assert_eq!(
                            proxy_metrics_simd(backend, &u[..len], &v, quant, qm),
                            proxy_metrics_scalar(backend, &u[..len], &v, quant, qm),
                            "len={len} bd={bd:?} denom={denom}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn proxy_golomb_bits_matches_exact_floor_log2_over_full_range() {
        let backend = crate::test_simd_backend();
        let quant = (8, 8, 8, 8, 1, BitDepth::Ten, 128);
        let mut coeffs = [0i32; 8];
        let zeros = [0i32; 8];
        for base in (5u32..=131_071).step_by(8) {
            let mut expected_bits = 0u32;
            let count = (131_071 - base + 1).min(8) as usize;
            coeffs.fill(0);
            for (j, slot) in coeffs[..count].iter_mut().enumerate() {
                let mag = base + j as u32;
                *slot = mag as i32;
                expected_bits += 2 * (mag / 5).ilog2();
            }
            let out =
                proxy_metrics_simd(backend, &coeffs[..count], &zeros[..count], quant, [None; 2])
                    .unwrap();
            assert_eq!(out[0].planes[0].golomb_bits, expected_bits, "base={base}");
            assert_eq!(out[0].planes[0].nnz, count as u32);
        }
    }

    #[test]
    fn proxy_metrics_tracks_has_ac_max_pos_and_rejects_invalid_params() {
        let backend = crate::test_simd_backend();
        let valid = (64, 64, 64, 64, 1, BitDepth::Eight, 96);
        let z = proxy_metrics_simd(backend, &[0; 16], &[0; 16], valid, [None; 2]).unwrap();
        assert_eq!(z, [CctxAngleProxy::default(); 7]);

        let mut u = [0i32; 16];
        u[0] = 64;
        let dc_only = proxy_metrics_simd(backend, &u, &[0; 16], valid, [None; 2]).unwrap();
        assert!(!dc_only[0].planes[0].has_ac);
        assert_eq!(dc_only[0].planes[0].max_pos, 0);
        assert_eq!(dc_only[0].planes[0].nnz, 1);

        u[11] = -64;
        let with_ac = proxy_metrics_simd(backend, &u, &[0; 16], valid, [None; 2]).unwrap();
        assert!(with_ac[0].planes[0].has_ac);
        assert_eq!(with_ac[0].planes[0].max_pos, 11);
        assert_eq!(with_ac[0].planes[0].nnz, 2);

        assert!(matches!(
            proxy_metrics_simd(
                backend,
                &u,
                &[0; 16],
                (64, 64, 64, 64, 1, BitDepth::Eight, 129),
                [None; 2]
            ),
            Err(KernelError::InvalidRounding { rounding_q8: 129 })
        ));
        assert!(matches!(
            proxy_metrics_simd(
                backend,
                &u,
                &[0; 16],
                (64, 64, 64, 64, 3, BitDepth::Eight, 96),
                [None; 2]
            ),
            Err(KernelError::InvalidQuantizer { dq_denom: 3, .. })
        ));
        assert!(matches!(
            proxy_metrics_simd(
                backend,
                &u,
                &[0; 16],
                (31, 64, 64, 64, 4, BitDepth::Eight, 96),
                [None; 2]
            ),
            Err(KernelError::InvalidQuantizer {
                q2: 31,
                dq_denom: 4
            })
        ));
        assert!(matches!(
            proxy_metrics_simd(
                backend,
                &u,
                &[0; 16],
                (64, 64, 64, 64, 4, BitDepth::Eight, 96),
                [Some(&[10; 16]), None]
            ),
            Err(KernelError::InvalidQuantizer {
                q2: 20,
                dq_denom: 4
            })
        ));
    }
}
