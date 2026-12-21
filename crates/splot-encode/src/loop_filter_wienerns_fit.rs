// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Wiener-NS bank fits: least-squares solutions of the normal equations per
//! coefficient subset, rounded, clipped and refined on the predicted squared
//! error, priced with the exact bank bits.

use crate::encoder_syntax::{pc_wiener_filter_set_index, pc_wiener_subclass_table};
use crate::write::BitWriter;
use splot_core::headers::frame::{
    WienerNsCoeffs, WienerNsFrameFilterBank, WienerNsFrameFilterClass, wiener_ns_coeff_range,
    wiener_ns_tap_present, write_frame_wiener_ns_filter,
};
use splot_core::headers::sequence::SequenceFilterConfig;

use super::super::ccso::rd;
use super::super::{Search, coding};
use super::{CHROMA_SHORT, PREC};
use crate::error::{Error, Result};
use crate::kernels::wiener::WienerStats;
use crate::rd::Bits;

impl Search<'_> {
    /// The one-class bank of `plane` that minimizes the predicted squared
    /// error of `stats` plus its bits, and that cost, or `None` when no filter
    /// lowers the cost.
    pub(super) fn fit(
        &self,
        stats: &WienerStats,
        plane: usize,
    ) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
        let view = self.restoration_view()?;
        let Some((_, class)) = self.best_class(stats, plane, view)? else {
            return Ok(None);
        };
        let bank = bank_of(&[class])?;
        let cost = rd(
            predicted_delta(stats, &class.coeffs),
            Bits::whole(bank_bits(&bank, plane, view)?),
            self.lambda,
        );
        Ok((cost < 0).then_some((cost, bank)))
    }

    /// The luma bank of the class count of `counts` whose classes, each fitted
    /// on the § 7.20.4 PC-Wiener classes `SubclassLookup` merges into it,
    /// minimize the predicted squared error of `stats` (one per PC-Wiener
    /// class) plus the bank bits, and that cost.
    pub(super) fn fit_classes(
        &self,
        stats: &[WienerStats],
        counts: &[u8],
    ) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
        let view = self.restoration_view()?;
        let set = pc_wiener_filter_set_index(self.qindex);
        let mut best: Option<(i128, WienerNsFrameFilterBank)> = None;
        for &count in counts {
            let table = pc_wiener_subclass_table(usize::from(count), set)
                .map_err(coding("PC-Wiener subclasses"))?;
            let mut merged = vec![
                WienerStats::new(stats.first().map_or(16, WienerStats::len));
                usize::from(count)
            ];
            for (class, unit) in stats.iter().enumerate() {
                if let Some(target) = table
                    .get(class)
                    .and_then(|&t| merged.get_mut(usize::from(t)))
                {
                    target.add(unit);
                }
            }
            let mut classes = Vec::with_capacity(merged.len());
            let mut distortion = 0;
            for class_stats in &merged {
                let class = match self.best_class(class_stats, 0, view)? {
                    Some((_, class)) => class,
                    None => zero_class(class_stats.len())?,
                };
                distortion += predicted_delta(class_stats, &class.coeffs);
                classes.push(class);
            }
            let bank = matched_to_previous(classes, view)?;
            let cost = rd(
                distortion,
                Bits::whole(bank_bits(&bank, 0, view)?),
                self.lambda,
            );
            if cost < 0 && best.as_ref().is_none_or(|(best, _)| cost < *best) {
                best = Some((cost, bank));
            }
        }
        Ok(best)
    }

    fn restoration_view(&self) -> Result<&SequenceFilterConfig> {
        self.seq.filter.as_ref().ok_or(Error::Unsupported {
            what: "a sequence without a filter config",
        })
    }

    /// The class of `plane` over every coefficient shape that minimizes the
    /// predicted squared error of `stats` plus its bits as a one-class bank,
    /// with that cost, or `None` when no class lowers the cost.
    fn best_class(
        &self,
        stats: &WienerStats,
        plane: usize,
        view: &SequenceFilterConfig,
    ) -> Result<Option<(i128, WienerNsFrameFilterClass)>> {
        let chroma = plane > 0;
        let shapes: &[(usize, bool)] = if chroma {
            &[(0, false), (1, false), (1, true), (2, false), (2, true)]
        } else {
            &[(0, false), (1, false), (2, false), (3, false)]
        };
        let mut best: Option<(i128, WienerNsFrameFilterClass)> = None;
        let coeff_len = stats.len();
        if coeff_len > MAX_GROUPS {
            return Ok(None);
        }
        for &(subset, sym) in shapes {
            let groups = tap_groups(coeff_len, chroma, subset, sym);
            let Some(weights) = solve(stats, &groups) else {
                continue;
            };
            let mut coeffs_buf = [0i16; MAX_GROUPS];
            let coeffs = &mut coeffs_buf[..coeff_len];
            for (group, &w) in groups.iter().zip(&weights[..groups.len()]) {
                let (min, max) = wiener_ns_coeff_range(chroma, group[0]).unwrap_or((0, 0));
                let value = ((w * PREC).round() as i64).clamp(i64::from(min), i64::from(max));
                for &j in group {
                    coeffs[j] = value as i16;
                }
            }
            refine(stats, chroma, &groups, coeffs);
            let class = class_of(subset, sym, coeffs)?;
            let cost = rd(
                predicted_delta(stats, coeffs),
                Bits::whole(bank_bits(&bank_of(&[class])?, plane, view)?),
                self.lambda,
            );
            if cost < 0 && best.as_ref().is_none_or(|(best, _)| cost < *best) {
                best = Some((cost, class));
            }
        }
        Ok(best)
    }
}

type TapGroup = splot_core::tile::InlineVec<usize, 2>;

/// The coefficients `wiener_ns_length` subset `subset` codes, grouped so that
/// a group shares one value: pairs of luma taps of a chroma filter with
/// `wiener_ns_uv_sym`, single coefficients otherwise.
fn tap_groups(n: usize, chroma: bool, subset: usize, sym: bool) -> Vec<TapGroup> {
    let mut groups = Vec::new();
    let mut j = 0;
    while j < n {
        if !wiener_ns_tap_present(chroma, subset, j) {
            j += 1;
        } else if sym && j >= CHROMA_SHORT && j + 1 < n {
            groups.push(TapGroup::from_array(0, [j, j + 1]));
            j += 2;
        } else {
            groups.push(TapGroup::from_array(0, [j]));
            j += 1;
        }
    }
    groups
}

fn a_at(stats: &WienerStats, i: usize, j: usize) -> f64 {
    stats.a(i, j) as f64
}

/// `A` and `b` of the group features: each group feature is the sum of the
/// features of its coefficients.
fn group_a(stats: &WienerStats, g: &[usize], h: &[usize]) -> f64 {
    g.iter()
        .flat_map(|&i| h.iter().map(move |&j| a_at(stats, i, j)))
        .sum()
}

fn group_b(stats: &WienerStats, g: &[usize]) -> f64 {
    g.iter().map(|&i| stats.b[i] as f64).sum()
}

const MAX_GROUPS: usize = super::CHROMA_COEFFS;

/// The least-squares weights of `groups`, by a Cholesky factorization with
/// a small ridge, or `None` for a singular system.
fn solve(stats: &WienerStats, groups: &[TapGroup]) -> Option<[f64; MAX_GROUPS]> {
    let n = groups.len();
    let trace: f64 = groups.iter().map(|g| group_a(stats, g, g)).sum();
    if n == 0 || n > MAX_GROUPS || trace <= 0.0 {
        return None;
    }
    let ridge = trace / n as f64 * 1e-6;
    let mut l = [0.0f64; MAX_GROUPS * MAX_GROUPS];
    for r in 0..n {
        for c in 0..=r {
            let mut v = group_a(stats, &groups[r], &groups[c]) + if r == c { ridge } else { 0.0 };
            for k in 0..c {
                v -= l[r * n + k] * l[c * n + k];
            }
            if r == c {
                if v <= 0.0 {
                    return None;
                }
                l[r * n + r] = v.sqrt();
            } else {
                l[r * n + c] = v / l[c * n + c];
            }
        }
    }
    let mut y = [0.0f64; MAX_GROUPS];
    for r in 0..n {
        let s: f64 = (0..r).map(|k| l[r * n + k] * y[k]).sum();
        y[r] = (group_b(stats, &groups[r]) - s) / l[r * n + r];
    }
    for r in (0..n).rev() {
        let s: f64 = (r + 1..n).map(|k| l[k * n + r] * y[k]).sum();
        y[r] = (y[r] - s) / l[r * n + r];
    }
    Some(y)
}

/// Moves the value of one group by one step while that lowers the predicted
/// squared error, within the coded ranges.
fn refine(stats: &WienerStats, chroma: bool, groups: &[TapGroup], coeffs: &mut [i16]) {
    let n = groups.len();
    if n == 0 || n > MAX_GROUPS {
        return;
    }
    let inv_p2 = 1.0 / (PREC * PREC);
    let inv_p = 1.0 / PREC;
    let mut row_a = [0.0f64; MAX_GROUPS];
    let mut diag = [0.0f64; MAX_GROUPS];
    let mut gb = [0.0f64; MAX_GROUPS];
    for (index, group) in groups.iter().enumerate() {
        row_a[index] = group
            .iter()
            .map(|&k| {
                coeffs
                    .iter()
                    .enumerate()
                    .map(|(j, &c)| f64::from(c) * a_at(stats, k, j))
                    .sum::<f64>()
            })
            .sum();
        diag[index] = group_a(stats, group, group) * inv_p2;
        gb[index] = group_b(stats, group) * inv_p;
    }
    for _ in 0..8 * coeffs.len() {
        let mut best = (0.0, 0, 0i16);
        for (index, group) in groups.iter().enumerate() {
            let (min, max) = wiener_ns_coeff_range(chroma, group[0]).unwrap_or((0, 0));
            let linear = 2.0 * (row_a[index] * inv_p2 - gb[index]);
            let base = diag[index];
            for step in [-1i16, 1] {
                let next = coeffs[group[0]] + step;
                if next < min || next > max {
                    continue;
                }
                let change = f64::from(step) * linear + base;
                if change < best.0 {
                    best = (change, index, step);
                }
            }
        }
        if best.2 == 0 {
            return;
        }
        let d = f64::from(best.2);
        let chosen = &groups[best.1];
        for &j in chosen {
            coeffs[j] += best.2;
        }
        for (index, group) in groups.iter().enumerate() {
            row_a[index] += d * group_a(stats, group, chosen);
        }
    }
}

/// The predicted squared-error change of filtering the samples of `stats`
/// with `coeffs`: `c^T A c / 2^14 - 2 c.b / 2^7`, plus the `1/12` per sample
/// that rounding the output to integers adds.
fn predicted_delta(stats: &WienerStats, coeffs: &[i16]) -> i64 {
    if coeffs.iter().all(|&c| c == 0) {
        return 0;
    }
    let mut quadratic = 0.0;
    let mut linear = 0.0;
    for (i, &ci_i16) in coeffs.iter().enumerate() {
        if ci_i16 == 0 {
            continue;
        }
        let ci = f64::from(ci_i16);
        linear += ci * stats.b[i] as f64;
        quadratic += ci * ci * a_at(stats, i, i);
        let mut cross = 0.0;
        for (j, &cj_i16) in coeffs[i + 1..].iter().enumerate() {
            if cj_i16 != 0 {
                cross += f64::from(cj_i16) * a_at(stats, i, i + 1 + j);
            }
        }
        quadratic += 2.0 * ci * cross;
    }
    (quadratic / (PREC * PREC) - 2.0 * linear / PREC + stats.samples as f64 / 12.0).round() as i64
}

pub(super) fn one_class_bank(
    subset: usize,
    sym: bool,
    coeffs: &[i16],
) -> Result<WienerNsFrameFilterBank> {
    bank_of(&[class_of(subset, sym, coeffs)?])
}

/// `classes` as a bank in which each class after the first codes its
/// coefficients against the class before it, or merges into it when they
/// are equal, wherever that takes fewer bits than the zero filter.
fn matched_to_previous(
    mut classes: Vec<WienerNsFrameFilterClass>,
    view: &SequenceFilterConfig,
) -> Result<WienerNsFrameFilterBank> {
    let mut best_bits = bank_bits(&bank_of(&classes)?, 0, view)?;
    for c in 1..classes.len() {
        let prev = classes[c];
        let mut matched = prev;
        matched.match_index = c as u8;
        if matched.coeffs == classes[c - 1].coeffs {
            matched.merged = true;
            matched.subset = None;
            matched.wiener_ns_uv_sym = false;
        }
        classes[c] = matched;
        let bits = bank_bits(&bank_of(&classes)?, 0, view)?;
        if bits < best_bits {
            best_bits = bits;
        } else {
            classes[c] = prev;
        }
    }
    bank_of(&classes)
}

/// A coded class with `coeffs`, matched to the zero filter.
fn class_of(subset: usize, sym: bool, coeffs: &[i16]) -> Result<WienerNsFrameFilterClass> {
    Ok(WienerNsFrameFilterClass {
        match_index: 0,
        merged: false,
        ref_bank: 0,
        subset: Some(subset as u8),
        wiener_ns_uv_sym: sym,
        coeffs: WienerNsCoeffs::from_iter_checked(coeffs.iter().copied()).ok_or_else(bad_bank)?,
    })
}

/// A coded class whose coefficients are all `0`.
fn zero_class(n: usize) -> Result<WienerNsFrameFilterClass> {
    class_of(0, false, &[0i16; 18][..n])
}

fn bank_of(classes: &[WienerNsFrameFilterClass]) -> Result<WienerNsFrameFilterBank> {
    Ok(WienerNsFrameFilterBank {
        classes: splot_core::tile::InlineVec::from_iter_checked(classes.iter().copied())
            .ok_or_else(bad_bank)?,
    })
}

fn bad_bank() -> Error {
    Error::Unsupported {
        what: "a Wiener-NS bank",
    }
}

/// The bits of `bank` of `plane` coded without reference filters.
fn bank_bits(
    bank: &WienerNsFrameFilterBank,
    plane: usize,
    view: &SequenceFilterConfig,
) -> Result<u32> {
    let mut writer = BitWriter::new();
    write_frame_wiener_ns_filter(&mut writer, plane, (0, &[]), view, bank)
        .map_err(coding("Wiener-NS bank"))?;
    Ok(writer.bit_len() as u32)
}

#[cfg(test)]
mod tests {
    use super::super::{CHROMA_COEFFS, LUMA_COEFFS};
    use super::*;
    use crate::kernels::wiener::WienerAccumulator;

    /// The solve recovers the weights of a target built from the features,
    /// and the predicted change of those coefficients matches a direct sum.
    #[test]
    fn solve_recovers_a_known_filter() {
        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            i32::from((state % 200) as u16) - 100
        };
        let truth: [i16; LUMA_COEFFS] = [9, -3, 4, 0, -7, 2, 1, 0, -1, 2, 0, 0, 3, -2, 0, 1];
        let mut features = vec![Vec::new(); LUMA_COEFFS];
        let mut target = Vec::new();
        let mut direct = 0i64;
        for _ in 0..4000 {
            let f: [i32; LUMA_COEFFS] = core::array::from_fn(|_| next());
            let fitted: i64 = f
                .iter()
                .zip(&truth)
                .map(|(&f, &c)| i64::from(f) * i64::from(c))
                .sum();
            let t = (fitted + 64).div_euclid(128);
            for (row, &f) in features.iter_mut().zip(&f) {
                row.push(f);
            }
            target.push(t as i32);
            direct += (t * 128 - fitted).pow(2) - (t * 128).pow(2);
        }
        let mut stats = WienerStats::new(LUMA_COEFFS);
        let rows: [&[i32]; LUMA_COEFFS] = core::array::from_fn(|k| features[k].as_slice());
        let mut lanes = WienerAccumulator::<LUMA_COEFFS>::new(1 << 20);
        lanes.add(&rows, &target, &mut stats);
        lanes.flush(&mut stats);
        stats.samples = 0;
        let groups = tap_groups(LUMA_COEFFS, false, 3, false);
        let weights = solve(&stats, &groups).unwrap();
        for (w, &c) in weights.iter().zip(&truth) {
            assert!((w * PREC - f64::from(c)).abs() < 0.3, "{} vs {c}", w * PREC);
        }
        let predicted = predicted_delta(&stats, &truth) as f64;
        assert!((predicted - direct as f64 / 16384.0).abs() <= 1.0 + predicted.abs() * 1e-9);
    }

    /// Symmetric chroma groups pair the luma taps of each subset.
    #[test]
    fn chroma_groups_pair_the_luma_taps() {
        assert_eq!(tap_groups(CHROMA_COEFFS, true, 0, true).len(), 6);
        let sym = tap_groups(CHROMA_COEFFS, true, 1, true);
        assert_eq!(&*sym[6], &[6, 7]);
        assert_eq!(&*sym[7], &[8, 9]);
        assert_eq!(tap_groups(CHROMA_COEFFS, true, 2, true).len(), 12);
        assert_eq!(tap_groups(CHROMA_COEFFS, true, 2, false).len(), 18);
    }
}
