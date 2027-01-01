// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Clean-room AV2 § 7.13.3.25-26 causal template OLS fitting and pre-RD gating
//! for IntraBC morphological prediction (`morph_pred`).

use splot_recon::{BitDepth, ReconSample};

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

fn fit_ols_from_pairs(
    pairs: &[[u16; 2]],
    bv: [i32; 2],
    max_sample: i32,
    (plain_sse, morph_sse_base): (u64, impl FnOnce(i16, i32) -> u64),
) -> Option<MorphCandidate> {
    let count = i32::try_from(pairs.len()).ok()?;
    if count <= 0 || !pairs.len().is_power_of_two() {
        return None;
    }
    let (mut sum_x, mut sum_y, mut sum_xx, mut sum_xy) = (0i32, 0i32, 0i32, 0i32);
    for &[rx, cy] in pairs {
        let (x, y) = (i32::from(rx), i32::from(cy));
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
    let (mut tpl_plain_sse, mut tpl_morph_sse) = (0u64, 0u64);
    for &[rx, cy] in pairs {
        let (x, y) = (i32::from(rx), i32::from(cy));
        let morphed = ((x * i32::from(alpha) + beta) >> MORPH_SHIFT).clamp(0, max_sample);
        tpl_plain_sse += u64::from((x - y).unsigned_abs()).pow(2);
        tpl_morph_sse += u64::from((morphed - y).unsigned_abs()).pow(2);
    }
    let morph_sse = morph_sse_base(alpha, beta);
    Some(MorphCandidate {
        bv,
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

#[derive(Clone, Copy)]
pub(crate) enum MorphSamples<'a> {
    Eight(&'a [u8]),
    Ten(&'a [u16]),
}

impl MorphSamples<'_> {
    #[inline]
    fn get_u16(self, idx: usize) -> Option<u16> {
        match self {
            Self::Eight(s) => s.get(idx).copied().map(u16::from),
            Self::Ten(s) => s.get(idx).copied(),
        }
    }
}

pub(crate) trait MorphSample: ReconSample {
    fn morph_samples(s: &[Self]) -> MorphSamples<'_>;
}

impl MorphSample for u8 {
    fn morph_samples(s: &[Self]) -> MorphSamples<'_> {
        MorphSamples::Eight(s)
    }
}

impl MorphSample for u16 {
    fn morph_samples(s: &[Self]) -> MorphSamples<'_> {
        MorphSamples::Ten(s)
    }
}

/// Evaluates AV2 § 7.13.3.25 causal template OLS `(alpha, beta)` using
/// reconstructed `CurrFrame` templates for both target and reference, plus
/// interior morphed vs plain distortion against `src`.
pub(crate) fn morph_template_fit<T: MorphSample>(
    (recon, recon_stride, plane_w, plane_h): (&[T], usize, usize, usize),
    (src, src_stride): (&[T], usize),
    rect: (usize, usize, usize, usize),
    mv: [i32; 2],
    avail: (bool, bool, BitDepth),
    pred_override: Option<&[T]>,
) -> Option<MorphCandidate> {
    morph_template_fit_slices(
        (T::morph_samples(recon), recon_stride, plane_w, plane_h),
        (T::morph_samples(src), src_stride),
        rect,
        mv,
        avail,
        pred_override.map(T::morph_samples),
    )
}

#[inline(never)]
fn morph_template_fit_slices(
    (recon, recon_stride, plane_w, plane_h): (MorphSamples<'_>, usize, usize, usize),
    (src, src_stride): (MorphSamples<'_>, usize),
    (rect_x, rect_y, width, height): (usize, usize, usize, usize),
    mv: [i32; 2],
    (avail_up, avail_left, bit_depth): (bool, bool, BitDepth),
    pred_override: Option<MorphSamples<'_>>,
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
    let mut pairs = [[0u16; 2]; 32];
    let mut len = 0usize;
    if num_up > 0 {
        let step = tw.checked_shr(num_up.trailing_zeros()).filter(|&s| s > 0)?;
        let ref_base = (ry - 1) * recon_stride + rx;
        let cur_base = (rect_y - 1) * recon_stride + rect_x;
        let ref_last = (bw - 1).min(tw - 1);
        let cur_last = (bw - 1).min(tw - 1);
        for k in 0..num_up {
            let col = (step >> 1) + k * step;
            pairs[len] = [
                recon.get_u16(ref_base + col.min(ref_last))?,
                recon.get_u16(cur_base + col.min(cur_last))?,
            ];
            len += 1;
        }
    }
    if num_left > 0 {
        let step = th
            .checked_shr(num_left.trailing_zeros())
            .filter(|&s| s > 0)?;
        let ref_last = (bh - 1).min(th - 1);
        let cur_last = (bh - 1).min(th - 1);
        for k in 0..num_left {
            let row = (step >> 1) + k * step;
            let r_val = recon.get_u16((ry + row.min(ref_last)) * recon_stride + rx - 1)?;
            let c_val = recon.get_u16((rect_y + row.min(cur_last)) * recon_stride + rect_x - 1)?;
            pairs[len] = [r_val, c_val];
            len += 1;
        }
    }
    let max_sample = i32::from(bit_depth.max_sample());
    let sample_at = |row: usize, col: usize| -> Option<i32> {
        if let Some(pred) = pred_override {
            pred.get_u16(row * width + col).map(i32::from)
        } else {
            recon
                .get_u16((ry + row) * recon_stride + rx + col)
                .map(i32::from)
        }
    };
    let mut plain_sse = 0u64;
    for row in 0..bh {
        for col in 0..bw {
            let src_val = i32::from(src.get_u16((rect_y + row) * src_stride + rect_x + col)?);
            let pred_val = sample_at(row, col)?;
            plain_sse += u64::from((src_val - pred_val).unsigned_abs()).pow(2);
        }
    }
    fit_ols_from_pairs(
        &pairs[..len],
        mv,
        max_sample,
        (plain_sse, |alpha, beta| {
            let mut morph_sse = 0u64;
            for row in 0..bh {
                for col in 0..bw {
                    if let (Some(src_s), Some(pred_val)) = (
                        src.get_u16((rect_y + row) * src_stride + rect_x + col),
                        sample_at(row, col),
                    ) {
                        let src_val = i32::from(src_s);
                        let morphed = ((pred_val * i32::from(alpha) + beta) >> MORPH_SHIFT)
                            .clamp(0, max_sample);
                        morph_sse += u64::from((src_val - morphed).unsigned_abs()).pow(2);
                    }
                }
            }
            morph_sse
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_ols_and_pure_dc_fallback_match_spec() {
        let bd = BitDepth::Eight;
        let lambda = Lambda::from_qindex(120, bd).unwrap();
        let (w, h, stride) = (16usize, 16usize, 64usize);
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
