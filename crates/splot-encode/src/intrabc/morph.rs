// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Clean-room AV2 § 7.13.3.25-26 causal template OLS fitting and pre-RD gating
//! for IntraBC morphological prediction (`morph_pred`).

use fearless_simd::{
    Simd, SimdBase as _, SimdInt as _, SimdIntWiden as _, SimdNarrow as _, SimdWiden as _, i16x16,
    i32x8, u16x16, u32x8, u64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, ReconSample};

use crate::kernels::{add_products, encode_simd, load_last16};
use crate::rd::{Bits, Lambda, RdCost};

const MORPH_SHIFT: u8 = 8;

/// Template OLS fit and interior distortion summary for one IntraBC vector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MorphCandidate {
    pub(crate) bv: [i32; 2],
    pub(crate) alpha: i16,
    pub(crate) beta: i32,
    pub(crate) tpl_plain_sse: u64,
    pub(crate) tpl_morph_sse: u64,
    pub(crate) der_zero: bool,
    pub(crate) count: i32,
    pub(crate) plain_sse: u64,
    pub(crate) morph_sse: u64,
}

impl MorphCandidate {
    /// Whether the causal template fit and interior residual drop justify coding
    /// `morph_pred = 1` under `lambda`.
    #[must_use]
    pub(crate) fn passes_gate(&self, bit_depth: BitDepth, lambda: Lambda) -> bool {
        if self.count <= 0 {
            return false;
        }
        let template_gain = self.tpl_morph_sse.saturating_mul(100)
            < self.tpl_plain_sse.saturating_mul(85)
            || (self.der_zero && self.beta.abs() >= (4 << (bit_depth.bits() - 8)));
        if !template_gain {
            return false;
        }
        let morph_j = RdCost {
            distortion: self.morph_sse,
            rate: Bits::whole(2),
        }
        .cost(lambda);
        let plain_j = RdCost {
            distortion: self.plain_sse,
            rate: Bits::default(),
        }
        .cost(lambda);
        morph_j < plain_j
    }
}

/// AV2 § 7.13.3.25 rounding of a 1/8-pel vector component to integer samples.
#[inline]
pub(crate) const fn to_fullmv(mv: i32) -> i32 {
    (mv + 3 + if mv >= 0 { 1 } else { 0 }) >> 3
}

/// § 7.13.3.25 template extents and subsampled pair counts `(w, h, num_up, num_left)`.
pub(crate) const fn template_counts(
    bw: usize,
    bh: usize,
    avail_up: bool,
    avail_left: bool,
) -> (usize, usize, usize, usize) {
    let w = match if bw < 16 { bw } else { 16 } {
        12 => 8,
        v => v,
    };
    let h = match if bh < 16 { bh } else { 16 } {
        12 => 8,
        v => v,
    };
    let (nu, nl) = match (avail_up, avail_left) {
        (true, true) if w == 16 && h == 16 => (16, 16),
        (true, true) if w > 4 && h > 4 => (8, 8),
        (true, true) if w < 16 && h < 16 => (4, 4),
        (true, true) if w == 16 => (16, 0),
        (true, true) => (0, 16),
        (true, false) => (w, 0),
        (false, true) => (0, h),
        (false, false) => (0, 0),
    };
    (w, h, nu, nl)
}

#[inline]
const fn per_sample(value: i32, count: i32) -> i32 {
    let shift = count.trailing_zeros();
    (value + ((value >> 31) & ((1 << shift) - 1))) >> shift
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn accum_morph_16<S: Simd>(
    (plain, morph): (&mut i32x8<S>, &mut i32x8<S>),
    (s, p): (u16x16<S>, u16x16<S>),
    (alpha, beta, zero, max): (i32x8<S>, i32x8<S>, i32x8<S>, i32x8<S>),
    mask: Option<i16x16<S>>,
) {
    let (p_lo, p_hi) = p.widen();
    let shift = u32::from(MORPH_SHIFT);
    let m_lo = ((p_lo.cast_signed() * alpha + beta) >> shift)
        .max(zero)
        .min(max);
    let m_hi = ((p_hi.cast_signed() * alpha + beta) >> shift)
        .max(zero)
        .min(max);
    let m = m_lo.relaxed_narrow(m_hi);
    let mut dp = (s - p).cast_signed();
    let mut dm = s.cast_signed() - m;
    if let Some(keep) = mask {
        dp &= keep;
        dm &= keep;
    }
    *plain = add_products(*plain, dp, dp);
    *morph = add_products(*morph, dm, dm);
}

#[inline(never)]
fn morph_ols_tpl_simd<S: Simd>(
    simd: S,
    (rx_tpl, cy_tpl, len): (&[u16; 32], &[u16; 32], usize),
    max_sample: i32,
) -> (i16, i32, u64, u64, bool) {
    splot_core::in_scope!(simd, {
        let n_chunks = if len > 16 { 2 } else { 1 };
        let (mut sx, mut sy) = (u32x8::splat(simd, 0), u32x8::splat(simd, 0));
        let (mut sxx, mut sxy) = (i32x8::splat(simd, 0), i32x8::splat(simd, 0));
        for chunk in 0..n_chunks {
            let off = chunk * 16;
            let rx = u16x16::from_slice(simd, &rx_tpl[off..off + 16]);
            let cy = u16x16::from_slice(simd, &cy_tpl[off..off + 16]);
            sx += rx.pairwise_widening_add();
            sy += cy.pairwise_widening_add();
            let (rx_s, cy_s) = (rx.cast_signed(), cy.cast_signed());
            sxx = add_products(sxx, rx_s, rx_s);
            sxy = add_products(sxy, rx_s, cy_s);
        }
        let (sum_x, sum_y) = (sx.reduce_sum() as i32, sy.reduce_sum() as i32);
        let (sum_xx, sum_xy) = (sxx.reduce_sum(), sxy.reduce_sum());
        let count = len as i32;
        let nor = sum_xy - per_sample(sum_x * sum_y, count);
        let der = sum_xx - per_sample(sum_x * sum_x, count);
        let der_zero = der == 0;
        let unity = 1i16 << MORPH_SHIFT;
        let alpha = if der == 0 || nor == 0 {
            unity
        } else {
            let resolved = splot_recon::math::resolve_division(nor, der, MORPH_SHIFT);
            if resolved == 0 { unity } else { resolved }
        };
        let beta = per_sample((sum_y << MORPH_SHIFT) - sum_x * i32::from(alpha), count);

        let params = (
            i32x8::splat(simd, i32::from(alpha)),
            i32x8::splat(simd, beta),
            i32x8::splat(simd, 0),
            i32x8::splat(simd, max_sample),
        );
        let tpl_mask = (len < 16).then(|| {
            let table = const { [[-1i16; 16], [0i16; 16]] };
            let mut arr = [0i16; 16];
            arr.copy_from_slice(&table.as_flattened()[16 - len..32 - len]);
            i16x16::load_array(simd, arr)
        });
        let (mut tpl_plain, mut tpl_morph) = (i32x8::splat(simd, 0), i32x8::splat(simd, 0));
        for chunk in 0..n_chunks {
            let off = chunk * 16;
            let rx = u16x16::from_slice(simd, &rx_tpl[off..off + 16]);
            let cy = u16x16::from_slice(simd, &cy_tpl[off..off + 16]);
            accum_morph_16((&mut tpl_plain, &mut tpl_morph), (cy, rx), params, tpl_mask);
        }
        (
            alpha,
            beta,
            u64::from(tpl_plain.cast_unsigned().reduce_sum()),
            u64::from(tpl_morph.cast_unsigned().reduce_sum()),
            der_zero,
        )
    })
}

#[inline(never)]
fn morph_fit_simd<S: Simd, T: ReconSample>(
    simd: S,
    tpl: (&[u16; 32], &[u16; 32], usize),
    (src, src_stride, rect_x, rect_y): (&[T], usize, usize, usize),
    (pred, pred_stride, pred_x, pred_y): (&[T], usize, usize, usize),
    (bw, bh): (usize, usize),
    bv: [i32; 2],
    max_sample: i32,
) -> MorphCandidate {
    let (alpha, beta, tpl_plain_sse, tpl_morph_sse, der_zero) =
        morph_ols_tpl_simd(simd, tpl, max_sample);
    splot_core::in_scope!(simd, {
        let params = (
            i32x8::splat(simd, i32::from(alpha)),
            i32x8::splat(simd, beta),
            i32x8::splat(simd, 0),
            i32x8::splat(simd, max_sample),
        );
        let rem = bw % 16;
        let tail_mask = (rem != 0).then(|| {
            let table = const { [[0i16; 16], [-1i16; 16]] };
            let mut arr = [0i16; 16];
            arr.copy_from_slice(&table.as_flattened()[rem..rem + 16]);
            i16x16::load_array(simd, arr)
        });
        let (mut plain_tot, mut morph_tot) = (u64x4::splat(simd, 0), u64x4::splat(simd, 0));
        for row in 0..bh {
            let s_off = (rect_y + row) * src_stride + rect_x;
            let p_off = (pred_y + row) * pred_stride + pred_x;
            let src_row = &src[s_off..s_off + bw];
            let pred_row = &pred[p_off..p_off + bw];
            let (mut plain_row, mut morph_row) = (i32x8::splat(simd, 0), i32x8::splat(simd, 0));
            let (s_chunks, _) = src_row.as_chunks::<16>();
            let (p_chunks, _) = pred_row.as_chunks::<16>();
            for (sc, pc) in s_chunks.iter().zip(p_chunks) {
                accum_morph_16(
                    (&mut plain_row, &mut morph_row),
                    (T::lanes(simd, sc), T::lanes(simd, pc)),
                    params,
                    None,
                );
            }
            if let Some(keep) = tail_mask {
                accum_morph_16(
                    (&mut plain_row, &mut morph_row),
                    (load_last16(simd, src_row), load_last16(simd, pred_row)),
                    params,
                    Some(keep),
                );
            }
            let (pl, ph) = plain_row.cast_unsigned().widen();
            let (ml, mh) = morph_row.cast_unsigned().widen();
            plain_tot += pl + ph;
            morph_tot += ml + mh;
        }

        MorphCandidate {
            bv,
            alpha,
            beta,
            tpl_plain_sse,
            tpl_morph_sse,
            der_zero,
            count: tpl.2 as i32,
            plain_sse: plain_tot.reduce_sum(),
            morph_sse: morph_tot.reduce_sum(),
        }
    })
}

/// Evaluates AV2 § 7.13.3.25 causal template OLS `(alpha, beta)` using
/// reconstructed `CurrFrame` templates for both target and reference, plus
/// interior morphed vs plain distortion against `src`.
#[inline(never)]
pub(crate) fn morph_template_fit<T: ReconSample>(
    backend: Option<SimdBackend>,
    (recon, recon_stride, plane_w, plane_h): (&[T], usize, usize, usize),
    (src, src_stride): (&[T], usize),
    (rect_x, rect_y, width, height): (usize, usize, usize, usize),
    mv: [i32; 2],
    (avail_up, avail_left, bit_depth): (bool, bool, BitDepth),
    pred_override: Option<&[T]>,
) -> Option<MorphCandidate> {
    let bw = plane_w.checked_sub(rect_x)?.min(width);
    let bh = plane_h.checked_sub(rect_y)?.min(height);
    let rx = usize::try_from(i32::try_from(rect_x).ok()?.checked_add(to_fullmv(mv[1]))?).ok()?;
    let ry = usize::try_from(i32::try_from(rect_y).ok()?.checked_add(to_fullmv(mv[0]))?).ok()?;
    if rx == 0 || ry == 0 || bw == 0 || bh == 0 || rx + bw > plane_w || ry + bh > plane_h {
        return None;
    }
    let (tw, th, num_up, num_left) = template_counts(bw, bh, avail_up, avail_left);
    if (num_up > 0 && rect_y == 0) || (num_left > 0 && rect_x == 0) {
        return None;
    }
    let mut rx_tpl = [0u16; 32];
    let mut cy_tpl = [0u16; 32];
    let mut len = 0usize;
    if num_up > 0 {
        let step = tw.checked_shr(num_up.trailing_zeros()).filter(|&s| s > 0)?;
        let ref_base = (ry - 1).checked_mul(recon_stride)?.checked_add(rx)?;
        let cur_base = (rect_y - 1)
            .checked_mul(recon_stride)?
            .checked_add(rect_x)?;
        let last = (bw - 1).min(tw - 1);
        for k in 0..num_up {
            let col = ((step >> 1) + k * step).min(last);
            rx_tpl[len] = recon.get(ref_base + col)?.to_u16();
            cy_tpl[len] = recon.get(cur_base + col)?.to_u16();
            len += 1;
        }
    }
    if num_left > 0 {
        let step = th
            .checked_shr(num_left.trailing_zeros())
            .filter(|&s| s > 0)?;
        let last = (bh - 1).min(th - 1);
        for k in 0..num_left {
            let row = ((step >> 1) + k * step).min(last);
            let r_idx = (ry + row).checked_mul(recon_stride)?.checked_add(rx - 1)?;
            let c_idx = (rect_y + row)
                .checked_mul(recon_stride)?
                .checked_add(rect_x - 1)?;
            rx_tpl[len] = recon.get(r_idx)?.to_u16();
            cy_tpl[len] = recon.get(c_idx)?.to_u16();
            len += 1;
        }
    }
    if len == 0 || !len.is_power_of_two() {
        return None;
    }
    let (pred, pred_stride, pred_x, pred_y) = match pred_override {
        Some(p) => (p, width, 0, 0),
        None => (recon, recon_stride, rx, ry),
    };
    let src_end = (rect_y + bh - 1)
        .checked_mul(src_stride)?
        .checked_add(rect_x)?
        .checked_add(bw)?;
    let pred_end = (pred_y + bh - 1)
        .checked_mul(pred_stride)?
        .checked_add(pred_x)?
        .checked_add(bw)?;
    if src_end > src.len() || pred_end > pred.len() {
        return None;
    }
    let max_sample = i32::from(bit_depth.max_sample());
    Some(encode_simd!(backend, simd => morph_fit_simd(
        simd,
        (&rx_tpl, &cy_tpl, len),
        (src, src_stride, rect_x, rect_y),
        (pred, pred_stride, pred_x, pred_y),
        (bw, bh),
        mv,
        max_sample,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn morph_scalar_oracle<T: ReconSample>(
        (recon, recon_stride, plane_w, plane_h): (&[T], usize, usize, usize),
        (src, src_stride): (&[T], usize),
        (rect_x, rect_y, width, height): (usize, usize, usize, usize),
        mv: [i32; 2],
        (avail_up, avail_left, bit_depth): (bool, bool, BitDepth),
        pred_override: Option<&[T]>,
    ) -> Option<MorphCandidate> {
        let bw = plane_w.checked_sub(rect_x)?.min(width);
        let bh = plane_h.checked_sub(rect_y)?.min(height);
        let rx =
            usize::try_from(i32::try_from(rect_x).ok()?.checked_add(to_fullmv(mv[1]))?).ok()?;
        let ry =
            usize::try_from(i32::try_from(rect_y).ok()?.checked_add(to_fullmv(mv[0]))?).ok()?;
        if rx == 0 || ry == 0 || bw == 0 || bh == 0 || rx + bw > plane_w || ry + bh > plane_h {
            return None;
        }
        let (tw, th, num_up, num_left) = template_counts(bw, bh, avail_up, avail_left);
        if (num_up > 0 && rect_y == 0) || (num_left > 0 && rect_x == 0) {
            return None;
        }
        let mut pairs = Vec::with_capacity(32);
        if num_up > 0 {
            let step = tw.checked_shr(num_up.trailing_zeros()).filter(|&s| s > 0)?;
            let last = (bw - 1).min(tw - 1);
            for k in 0..num_up {
                let col = ((step >> 1) + k * step).min(last);
                let r = recon.get((ry - 1) * recon_stride + rx + col)?.to_u16();
                let c = recon
                    .get((rect_y - 1) * recon_stride + rect_x + col)?
                    .to_u16();
                pairs.push([r, c]);
            }
        }
        if num_left > 0 {
            let step = th
                .checked_shr(num_left.trailing_zeros())
                .filter(|&s| s > 0)?;
            let last = (bh - 1).min(th - 1);
            for k in 0..num_left {
                let row = ((step >> 1) + k * step).min(last);
                let r = recon.get((ry + row) * recon_stride + rx - 1)?.to_u16();
                let c = recon
                    .get((rect_y + row) * recon_stride + rect_x - 1)?
                    .to_u16();
                pairs.push([r, c]);
            }
        }
        let count = i32::try_from(pairs.len()).ok()?;
        if count <= 0 || !pairs.len().is_power_of_two() {
            return None;
        }
        let (mut sum_x, mut sum_y, mut sum_xx, mut sum_xy) = (0i32, 0i32, 0i32, 0i32);
        for &[rx_s, cy_s] in &pairs {
            let (x, y) = (i32::from(rx_s), i32::from(cy_s));
            sum_x += x;
            sum_y += y;
            sum_xx += x * x;
            sum_xy += x * y;
        }
        let nor = sum_xy - per_sample(sum_x * sum_y, count);
        let der = sum_xx - per_sample(sum_x * sum_x, count);
        let der_zero = der == 0;
        let unity = 1i16 << MORPH_SHIFT;
        let alpha = if der == 0 || nor == 0 {
            unity
        } else {
            let resolved = splot_recon::math::resolve_division(nor, der, MORPH_SHIFT);
            if resolved == 0 { unity } else { resolved }
        };
        let beta = per_sample((sum_y << MORPH_SHIFT) - sum_x * i32::from(alpha), count);
        let max_sample = i32::from(bit_depth.max_sample());
        let (mut tpl_plain_sse, mut tpl_morph_sse) = (0u64, 0u64);
        for &[rx_s, cy_s] in &pairs {
            let (x, y) = (i32::from(rx_s), i32::from(cy_s));
            let morphed = ((x * i32::from(alpha) + beta) >> MORPH_SHIFT).clamp(0, max_sample);
            tpl_plain_sse += u64::from((x - y).unsigned_abs()).pow(2);
            tpl_morph_sse += u64::from((morphed - y).unsigned_abs()).pow(2);
        }
        let (mut plain_sse, mut morph_sse) = (0u64, 0u64);
        for row in 0..bh {
            for col in 0..bw {
                let s = i32::from(
                    src.get((rect_y + row) * src_stride + rect_x + col)?
                        .to_u16(),
                );
                let p = i32::from(match pred_override {
                    Some(ov) => ov.get(row * width + col)?.to_u16(),
                    None => recon.get((ry + row) * recon_stride + rx + col)?.to_u16(),
                });
                let morphed = ((p * i32::from(alpha) + beta) >> MORPH_SHIFT).clamp(0, max_sample);
                plain_sse += u64::from((s - p).unsigned_abs()).pow(2);
                morph_sse += u64::from((s - morphed).unsigned_abs()).pow(2);
            }
        }
        Some(MorphCandidate {
            bv: mv,
            alpha,
            beta,
            tpl_plain_sse,
            tpl_morph_sse,
            der_zero,
            count,
            plain_sse,
            morph_sse,
        })
    }

    fn check_morph_parity<T: ReconSample>(
        recon: &[T],
        src: &[T],
        (stride, plane_w, plane_h): (usize, usize, usize),
        rect: (usize, usize, usize, usize),
        mv: [i32; 2],
        avail: (bool, bool, BitDepth),
        pred_override: Option<&[T]>,
    ) {
        let expected = morph_scalar_oracle(
            (recon, stride, plane_w, plane_h),
            (src, stride),
            rect,
            mv,
            avail,
            pred_override,
        );
        for backend in [None, Some(crate::test_simd_backend())] {
            let actual = morph_template_fit(
                backend,
                (recon, stride, plane_w, plane_h),
                (src, stride),
                rect,
                mv,
                avail,
                pred_override,
            );
            assert_eq!(
                actual, expected,
                "rect={rect:?} avail={avail:?} be={backend:?}"
            );
        }
    }

    fn make_morph_planes<T: ReconSample>(
        len: usize,
        max: u16,
        mode: u8,
        from_u16: impl Fn(u16) -> T,
    ) -> (Vec<T>, Vec<T>, Vec<T>) {
        let mut s = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(mode);
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s as u16) % (max + 1)
        };
        let fill = |pick: &mut dyn FnMut(usize) -> u16| -> Vec<T> {
            (0..len).map(|i| from_u16(pick(i))).collect()
        };
        match mode {
            0 => (fill(&mut |_| 0), fill(&mut |_| max), fill(&mut |_| max)),
            1 => (fill(&mut |_| max), fill(&mut |_| 0), fill(&mut |_| 0)),
            2 => (
                fill(&mut |i| if i & 1 == 0 { 0 } else { max }),
                fill(&mut |i| if i & 1 == 0 { max } else { 0 }),
                fill(&mut |i| if i % 3 == 0 { max } else { 0 }),
            ),
            _ => (
                fill(&mut |_| next()),
                fill(&mut |_| next()),
                fill(&mut |_| next()),
            ),
        }
    }

    fn run_morph_matrix<T: ReconSample>(bd: BitDepth, from_u16: impl Fn(u16) -> T) {
        let stride = 144usize;
        let max = bd.max_sample();
        for mode in 0..4u8 {
            let (recon, src, ov) = make_morph_planes(stride * 144, max, mode, &from_u16);
            let mv = [-24 * 8, -24 * 8];
            for &(w, h) in &[
                (4, 4),
                (4, 8),
                (8, 4),
                (8, 8),
                (12, 12),
                (16, 16),
                (32, 16),
                (64, 64),
            ] {
                for (au, al) in [(true, true), (true, false), (false, true), (false, false)] {
                    check_morph_parity(
                        &recon,
                        &src,
                        (stride, 144, 144),
                        (40, 40, w, h),
                        mv,
                        (au, al, bd),
                        None,
                    );
                    check_morph_parity(
                        &recon,
                        &src,
                        (stride, 144, 144),
                        (40, 40, w, h),
                        mv,
                        (au, al, bd),
                        Some(&ov[..w * h]),
                    );
                }
            }
            for bw in [1usize, 2, 3, 7, 15, 17, 31] {
                for (au, al) in [(true, true), (true, false), (false, true)] {
                    let plane_w = 40 + bw;
                    check_morph_parity(
                        &recon,
                        &src,
                        (stride, plane_w, 96),
                        (40, 40, 32, 16),
                        mv,
                        (au, al, bd),
                        None,
                    );
                    check_morph_parity(
                        &recon,
                        &src,
                        (stride, plane_w, 96),
                        (40, 40, 32, 16),
                        mv,
                        (au, al, bd),
                        Some(&ov[..32 * 16]),
                    );
                }
            }
            check_morph_parity(
                &recon[..200],
                &src,
                (stride, 144, 144),
                (40, 40, 16, 16),
                mv,
                (true, true, bd),
                None,
            );
            check_morph_parity(
                &recon,
                &src[..200],
                (stride, 144, 144),
                (40, 40, 16, 16),
                mv,
                (true, true, bd),
                None,
            );
            check_morph_parity(
                &recon,
                &src,
                (stride, 144, 144),
                (40, 40, 16, 16),
                mv,
                (true, true, bd),
                Some(&ov[..16]),
            );
        }
    }

    #[test]
    fn simd_morph_template_fit_matches_scalar_oracle() {
        run_morph_matrix(BitDepth::Eight, |v| v as u8);
        run_morph_matrix(BitDepth::Ten, |v| v);
    }

    #[test]
    fn template_ols_and_pure_dc_fallback_match_spec() {
        let bd = BitDepth::Eight;
        let lambda = Lambda::from_qindex(120, bd).unwrap();
        let (w, h, stride) = (16usize, 16usize, 64usize);
        let be = Some(crate::test_simd_backend());
        let mut recon = vec![40u16; 64 * 64];
        for row in 0..18 {
            for col in 0..18 {
                let ref_val = 40 + ((row * 3 + col * 5) % 80) as u16;
                recon[(7 + row) * stride + 7 + col] = ref_val;
                recon[(31 + row) * stride + 31 + col] =
                    (((i32::from(ref_val) * 320 + (12 << 8)) >> 8).clamp(0, 255)) as u16;
            }
        }
        let cand = morph_template_fit(
            be,
            (&recon, stride, 64, 64),
            (&recon, stride),
            (32, 32, w, h),
            [-24 * 8, -24 * 8],
            (true, true, bd),
            None,
        )
        .expect("OLS fit");
        assert!(!cand.der_zero);
        assert_eq!(cand.count, 32);
        assert!(cand.alpha > 256);
        assert!(cand.morph_sse < cand.plain_sse);
        assert!(cand.passes_gate(bd, lambda));

        let mut flat_recon = vec![80u16; 64 * 64];
        for r in 0..17 {
            for c in 0..17 {
                let v = if r == 0 || c == 0 {
                    80
                } else {
                    80 + ((r + c) % 15) as u16
                };
                flat_recon[(7 + r) * stride + 7 + c] = v;
                flat_recon[(31 + r) * stride + 31 + c] = v + 40;
            }
        }
        let dc_cand = morph_template_fit(
            be,
            (&flat_recon, stride, 64, 64),
            (&flat_recon, stride),
            (32, 32, w, h),
            [-24 * 8, -24 * 8],
            (true, true, bd),
            None,
        )
        .expect("pure-DC fallback when der == 0");
        assert!(dc_cand.der_zero);
        assert_eq!(dc_cand.alpha, 256);
        assert_eq!(dc_cand.beta, 40 << 8);
        assert_eq!(dc_cand.morph_sse, 0);
        assert!(dc_cand.passes_gate(bd, lambda));
    }

    #[test]
    fn template_counts_clamp_tw_th_12_and_missing_edges() {
        assert_eq!(template_counts(12, 16, true, true), (8, 16, 8, 8));
        assert_eq!(template_counts(16, 12, true, true), (16, 8, 8, 8));
        assert_eq!(template_counts(8, 8, true, true), (8, 8, 8, 8));
        assert_eq!(template_counts(4, 4, true, false), (4, 4, 4, 0));
        assert_eq!(template_counts(8, 8, false, true), (8, 8, 0, 8));
        assert_eq!(template_counts(8, 8, false, false), (8, 8, 0, 0));
    }
}
