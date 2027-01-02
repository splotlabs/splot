// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Wiener-NS bank fits: least-squares solutions of the normal equations per
//! coefficient subset, rounded, clipped and refined on the predicted squared
//! error, priced with the exact bank bits.

use crate::encoder_syntax::{pc_wiener_filter_set_index, pc_wiener_subclass_table};
use crate::write::BitWriter;
#[cfg(test)]
use crate::write::LrReferenceFilters;
use splot_core::headers::frame::inter_shared_tail::lr_reference_filters;
use splot_core::headers::frame::{
    FrameType, WienerNsCoeffs, WienerNsFrameFilterBank, WienerNsFrameFilterClass,
    wiener_ns_coeff_range, wiener_ns_tap_present, write_frame_wiener_ns_filter,
};
use splot_core::headers::sequence::SequenceFilterConfig;
use splot_core::tables::loop_restoration::PC_WIENER_FILTERS;

use super::super::ccso::rd;
#[cfg(test)]
use super::super::weights::UNIT_WEIGHT_Q8;
use super::super::weights::scale_i64_q8;
use super::super::{Search, coding};
use super::{CHROMA_COEFFS, CHROMA_SHORT, LUMA_COEFFS, PREC};
use crate::error::{Error, Result};
use crate::kernels::wiener::WienerStats;
use crate::rd::{Bits, Lambda};

/// Q8-weighted normal equations (`weight_q8 == 256` reproduces exact unweighted
/// [`WienerStats`]). Stores `a` (`n * n`) followed by `b` (`n`) in one buffer.
#[derive(Clone, Debug)]
pub(super) struct WeightedStats {
    n: usize,
    ab: Vec<i64>,
    pub(super) samples: u64,
}

impl WeightedStats {
    pub(super) fn new(n: usize) -> Self {
        Self {
            n,
            ab: vec![0; n * (n + 1)],
            samples: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.n
    }

    #[inline(never)]
    pub(super) fn add_weighted(&mut self, other: &WienerStats, weight_q8: u32) {
        let n = self.n.min(other.len());
        let b_off = self.n * self.n;
        for i in 0..n {
            self.ab[b_off + i] += scale_i64_q8(other.b(i), weight_q8);
            for j in i..n {
                let v = scale_i64_q8(other.a(i, j), weight_q8);
                self.ab[i * self.n + j] += v;
                if i != j {
                    self.ab[j * self.n + i] += v;
                }
            }
        }
        self.samples += other.samples;
    }

    #[inline(never)]
    pub(super) fn add_self(&mut self, other: &Self) {
        for (dst, &src) in self.ab.iter_mut().zip(&other.ab) {
            *dst += src;
        }
        self.samples += other.samples;
    }

    #[cfg(test)]
    fn from_unweighted(other: &WienerStats) -> Self {
        let mut s = Self::new(other.len());
        s.add_weighted(other, UNIT_WEIGHT_Q8);
        s
    }

    fn a_f64(&self, i: usize, j: usize) -> f64 {
        self.ab[i * self.n + j] as f64
    }

    fn b_f64(&self, i: usize) -> f64 {
        self.ab[self.n * self.n + i] as f64
    }

    #[inline(never)]
    pub(super) fn sse_delta(&self, taps: &[i16]) -> i128 {
        const SHIFT: u32 = 2 * WienerStats::PREC_BITS;
        const HALF: i128 = 1i128 << (SHIFT - 1);
        let n = taps.len().min(self.n);
        if taps[..n].iter().all(|&t| t == 0) {
            return 0;
        }
        let b_off = self.n * self.n;
        let (mut diag, mut cross, mut linear) = (0i128, 0i128, 0i128);
        for (i, &ti_i16) in taps[..n].iter().enumerate() {
            let ti = i128::from(ti_i16);
            if ti == 0 {
                continue;
            }
            linear += ti * i128::from(self.ab[b_off + i]);
            diag += ti * ti * i128::from(self.ab[i * self.n + i]);
            let mut row_cross = 0i128;
            for (j, &tj_i16) in taps[i + 1..n].iter().enumerate() {
                let tj = i128::from(tj_i16);
                if tj != 0 {
                    row_cross += tj * i128::from(self.ab[i * self.n + i + 1 + j]);
                }
            }
            cross += ti * row_cross;
        }
        let num = diag + (cross << 1) - (linear << (WienerStats::PREC_BITS + 1));
        if num >= 0 {
            (num + HALF) >> SHIFT
        } else {
            -(((-num) + HALF) >> SHIFT)
        }
    }
}

const MAX_DICTIONARY_SLOTS: usize = 64;
const WIENER_NS_TAPS_K: [[u8; CHROMA_COEFFS]; 2] = [
    [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4],
    [6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4],
];
const SHUFFLED_INDEX: [usize; MAX_DICTIONARY_SLOTS] = [
    16, 7, 58, 21, 12, 61, 26, 38, 18, 30, 50, 45, 23, 49, 43, 62, 42, 54, 27, 36, 17, 44, 32, 34,
    4, 24, 52, 31, 37, 11, 33, 19, 35, 6, 22, 53, 63, 25, 41, 47, 1, 59, 0, 28, 40, 55, 48, 8, 5,
    51, 9, 46, 56, 60, 15, 2, 13, 14, 57, 29, 3, 20, 39, 10,
];

/// Reference filter dictionary state for [`Search`]'s frame (`numRefFilters == 0`
/// on intra, `SWITCH_FRAME` / RAS, and `single_picture`).
pub(super) struct FrameLrRefs<'a> {
    counts: [usize; 3],
    entries: [splot_core::tile::InlineVec<Option<&'a [i16]>, MAX_DICTIONARY_SLOTS>; 3],
}

impl<'a> FrameLrRefs<'a> {
    pub(super) fn plane(&self, plane: usize) -> (usize, &[Option<&'a [i16]>]) {
        (self.counts[plane], &self.entries[plane])
    }

    #[cfg(test)]
    pub(super) fn as_write_refs(&self) -> LrReferenceFilters<'_> {
        LrReferenceFilters {
            num_ref_frames: 0,
            counts: self.counts,
            taps: [&self.entries[0], &self.entries[1], &self.entries[2]],
        }
    }
}

/// § 5.20.10.6 `[group0, group1, group2]` dictionary capacities.
pub(super) fn wiener_group_counts(
    plane: usize,
    num_classes: usize,
    num_ref_filters: usize,
    nopcw: bool,
) -> [usize; 3] {
    let limit = if nopcw { 16 } else { MAX_DICTIONARY_SLOTS };
    let max_base = limit.saturating_sub(num_classes);
    let reserve = if plane == 0 && !nopcw { 16 } else { 0 };
    let capped_ref = num_ref_filters.min(max_base.saturating_sub(reserve));
    let sampled_pcw = if nopcw || plane != 0 {
        0
    } else {
        max_base - capped_ref
    };
    [num_classes, capped_ref, sampled_pcw]
}

fn dict_entry_coeffs(
    plane: usize,
    m: usize,
    num_classes: usize,
    capped_ref: usize,
    ref_taps: &[Option<&[i16]>],
    prior: &[WienerNsFrameFilterClass],
    n_coeffs: usize,
) -> Option<[i16; MAX_GROUPS]> {
    let mut out = [0i16; MAX_GROUPS];
    if m == 0 {
        return Some(out);
    }
    if m < num_classes {
        let prev = prior.get(m - 1)?;
        for (dst, &src) in out[..n_coeffs].iter_mut().zip(&prev.coeffs[..n_coeffs]) {
            *dst = src;
        }
        return Some(out);
    }
    if m < num_classes + capped_ref {
        let taps = ref_taps.get(m - num_classes).copied().flatten()?;
        for (dst, &src) in out[..n_coeffs].iter_mut().zip(taps.iter().take(n_coeffs)) {
            *dst = src;
        }
        return Some(out);
    }
    if plane != 0 {
        return None;
    }
    let fi = *SHUFFLED_INDEX.get(m - (num_classes + capped_ref))?;
    let pcw = PC_WIENER_FILTERS[0].get(fi)?;
    for j in 0..n_coeffs.min(12) {
        let (min, max) = wiener_ns_coeff_range(false, j).unwrap_or((0, 0));
        out[j] = pcw[j].clamp(min, max);
    }
    Some(out)
}

impl Search<'_> {
    /// Active § 5.20.10.6 reference filters for the current frame header.
    pub(super) fn lr_refs(&self) -> FrameLrRefs<'_> {
        let is_inter = !self
            .first_pass
            .frame_is_intra
            .unwrap_or(self.first_pass.is_key_frame)
            && self.first_pass.frame_type == Some(FrameType::Inter)
            && !self.seq.general.single_picture_header_flag;
        if let (true, Some(inter)) = (is_inter, self.first_pass.inter.as_ref()) {
            let (counts, entries) = lr_reference_filters(
                Some(self.refs.header_view()),
                &inter.ref_frame_idx,
                inter.ref_frame_idx.len() as u32,
            );
            return FrameLrRefs { counts, entries };
        }
        FrameLrRefs {
            counts: [0; 3],
            entries: [splot_core::tile::InlineVec::empty(None); 3],
        }
    }

    /// The one-class bank of `plane` that minimizes the predicted squared
    /// error of `stats` plus its bits, and that cost, or `None` when no filter
    /// lowers the cost.
    pub(super) fn fit(
        &self,
        stats: &WeightedStats,
        plane: usize,
    ) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
        self.fit_with_lambda(stats, plane, self.lambda)
    }

    /// [`Self::fit`] pricing bits at `lambda` and using the frame's
    /// § 5.20.10.6 reference dictionary.
    pub(super) fn fit_with_lambda(
        &self,
        stats: &WeightedStats,
        plane: usize,
        lambda: Lambda,
    ) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
        let view = &self.seq.filter;
        let refs = self.lr_refs();
        let ref_slice = refs.plane(plane);
        fit_one_class(stats, plane, ref_slice, view, lambda)
    }

    /// The luma bank of the class count of `counts` whose classes, each fitted
    /// on the § 7.20.4 PC-Wiener classes `SubclassLookup` merges into it,
    /// minimize the predicted squared error of `stats` (one per PC-Wiener
    /// class) plus the bank bits, and that cost.
    pub(super) fn fit_classes(
        &self,
        stats: &[WeightedStats],
        counts: &[u8],
    ) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
        let view = &self.seq.filter;
        let refs = self.lr_refs();
        let ref_slice = refs.plane(0);
        let set = pc_wiener_filter_set_index(self.qindex);
        let allow_lossy = matches!(
            self.kind,
            crate::preset::FrameKind::Mid | crate::preset::FrameKind::Leaf
        );
        let mut best: Option<(i128, WienerNsFrameFilterBank)> = None;
        for &count in counts {
            let merged = merge_subclass_stats(stats, count, set)?;
            let Some((cost, bank)) =
                fit_multi_class(&merged, 0, ref_slice, view, self.lambda, allow_lossy)?
            else {
                continue;
            };
            if cost < 0 && best.as_ref().is_none_or(|(b, _)| cost < *b) {
                best = Some((cost, bank));
            }
        }
        Ok(best)
    }

    /// Fast 0-predicted pre-ranking of `counts` via `best_shape_class` + `bank_bits`
    /// without running dictionary matching, sorted best-cost first and keeping
    /// each candidate's merged stats and fitted classes for dictionary refinement.
    pub(super) fn fit_classes_fast(
        &self,
        stats: &[WeightedStats],
        counts: &[u8],
    ) -> Result<Vec<FastClassFit>> {
        let view = &self.seq.filter;
        let refs = self.lr_refs();
        let ref_slice = refs.plane(0);
        let set = pc_wiener_filter_set_index(self.qindex);
        let mut out = Vec::with_capacity(counts.len());
        for &count in counts {
            let merged = merge_subclass_stats(stats, count, set)?;
            let classes = initial_shape_classes(&merged, 0, self.lambda)?;
            let bank = bank_of(&classes)?;
            let distortion: i64 = merged
                .iter()
                .zip(&bank.classes)
                .map(|(s, c)| predicted_delta(s, &c.coeffs))
                .sum();
            let cost = rd(
                distortion,
                Bits::whole(bank_bits(&bank, 0, ref_slice, view)?),
                self.lambda,
            );
            if cost < 0 {
                out.push(FastClassFit {
                    cost,
                    count,
                    merged,
                    classes,
                });
            }
        }
        crate::sort_small_by_key(&mut out, |entry| (entry.cost, entry.count));
        Ok(out)
    }
}

fn merge_subclass_stats(
    stats: &[WeightedStats],
    count: u8,
    set: usize,
) -> Result<Vec<WeightedStats>> {
    let table = pc_wiener_subclass_table(usize::from(count), set)
        .map_err(coding("PC-Wiener subclasses"))?;
    let n_coeffs = stats.first().map_or(LUMA_COEFFS, WeightedStats::len);
    let mut merged = vec![WeightedStats::new(n_coeffs); usize::from(count)];
    for (class, unit) in stats.iter().enumerate() {
        if let Some(target) = table
            .get(class)
            .and_then(|&t| merged.get_mut(usize::from(t)))
        {
            target.add_self(unit);
        }
    }
    Ok(merged)
}

fn initial_shape_classes(
    merged: &[WeightedStats],
    plane: usize,
    lambda: Lambda,
) -> Result<Vec<WienerNsFrameFilterClass>> {
    let n_coeffs = merged.first().map_or(LUMA_COEFFS, WeightedStats::len);
    let mut classes = Vec::with_capacity(merged.len());
    for stats in merged {
        let class = if stats.samples == 0 {
            merged_class(0, &[0i16; MAX_GROUPS][..n_coeffs])?
        } else {
            best_shape_class(stats, plane, lambda)?
                .unwrap_or(merged_class(0, &[0i16; MAX_GROUPS][..n_coeffs])?)
        };
        classes.push(class);
    }
    Ok(classes)
}

pub(super) struct FastClassFit {
    pub(super) cost: i128,
    pub(super) count: u8,
    pub(super) merged: Vec<WeightedStats>,
    pub(super) classes: Vec<WienerNsFrameFilterClass>,
}

const MAX_SHAPES: usize = 5;

fn fit_one_class(
    stats: &WeightedStats,
    plane: usize,
    refs: (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
    lambda: Lambda,
) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
    let n_coeffs = stats.len();
    if n_coeffs > MAX_GROUPS {
        return Ok(None);
    }
    let chroma = plane > 0;
    let shapes = shape_list(chroma);
    let mut fitted: [Option<[i16; MAX_GROUPS]>; MAX_SHAPES] = [None; MAX_SHAPES];
    let mut base: Option<(i64, [i16; MAX_GROUPS])> = None;
    for (slot, &(subset, sym)) in fitted.iter_mut().zip(shapes) {
        let Some(coeffs) = fit_shape(stats, chroma, subset, sym) else {
            continue;
        };
        *slot = Some(coeffs);
        let d = predicted_delta(stats, &coeffs[..n_coeffs]);
        if d < 0 && base.is_none_or(|(bd, _)| d < bd) {
            base = Some((d, coeffs));
        }
    }
    let Some((_, base_coeffs)) = base else {
        return Ok(None);
    };
    let counts = wiener_group_counts(plane, 1, refs.0, view.lr_pc_wiener_disabled);
    let total_dict = counts[0] + counts[1] + counts[2];
    let mut cand_indices = vec![0usize];
    let mut dict_by_l1: Vec<(i32, usize)> = (1..total_dict)
        .filter_map(|m| {
            let dc = dict_entry_coeffs(plane, m, 1, counts[1], refs.1, &[], n_coeffs)?;
            let l1: i32 = base_coeffs[..n_coeffs]
                .iter()
                .zip(&dc[..n_coeffs])
                .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
                .sum();
            Some((l1, m))
        })
        .collect();
    crate::sort_small_by_key(&mut dict_by_l1, |&(d, m)| (d, m));
    cand_indices.extend(dict_by_l1.iter().take(4).map(|&(_, m)| m));

    let mut best: Option<(i128, WienerNsFrameFilterClass)> = None;
    for (&(subset, sym), raw) in shapes.iter().zip(fitted) {
        let Some(raw) = raw else {
            continue;
        };
        let groups = tap_groups(n_coeffs, chroma, subset, sym);
        for &m in &cand_indices {
            let Some(ref_c) = dict_entry_coeffs(plane, m, 1, counts[1], refs.1, &[], n_coeffs)
            else {
                continue;
            };
            let mut coeffs = raw;
            refine_rd(
                stats,
                chroma,
                &groups,
                &mut coeffs[..n_coeffs],
                &ref_c,
                lambda,
            );
            let merged = coeffs[..n_coeffs] == ref_c[..n_coeffs];
            let class = if merged {
                merged_class(m, &coeffs[..n_coeffs])?
            } else {
                let mut c = class_of(subset, sym, &coeffs[..n_coeffs])?;
                c.match_index = m as u8;
                c
            };
            let cost = rd(
                predicted_delta(stats, &class.coeffs),
                Bits::whole(bank_bits(&bank_of(&[class])?, plane, refs, view)?),
                lambda,
            );
            if cost < 0 && best.as_ref().is_none_or(|(b, _)| cost < *b) {
                best = Some((cost, class));
            }
        }
    }

    let mut merged_by_sse: Vec<(i128, usize, [i16; MAX_GROUPS])> = (1..total_dict)
        .filter_map(|m| {
            let dc = dict_entry_coeffs(plane, m, 1, counts[1], refs.1, &[], n_coeffs)?;
            let d = stats.sse_delta(&dc[..n_coeffs]);
            (d < 0).then_some((d, m, dc))
        })
        .collect();
    crate::sort_small_by_key(&mut merged_by_sse, |&(d, m, _)| (d, m));
    for &(_, m, dc) in merged_by_sse.iter().take(4) {
        let class = merged_class(m, &dc[..n_coeffs])?;
        let cost = rd(
            predicted_delta(stats, &class.coeffs),
            Bits::whole(bank_bits(&bank_of(&[class])?, plane, refs, view)?),
            lambda,
        );
        if cost < 0 && best.as_ref().is_none_or(|(b, _)| cost < *b) {
            best = Some((cost, class));
        }
    }

    best.map(|(cost, class)| Ok((cost, bank_of(&[class])?)))
        .transpose()
}

pub(super) fn match_multi_class(
    merged: &[WeightedStats],
    classes: &mut [WienerNsFrameFilterClass],
    plane: usize,
    refs: (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
    lambda: Lambda,
    allow_lossy: bool,
) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
    match_bank(merged, classes, plane, refs, view, lambda, allow_lossy)?;
    let bank = bank_of(classes)?;
    let distortion: i64 = merged
        .iter()
        .zip(&bank.classes)
        .map(|(s, c)| predicted_delta(s, &c.coeffs))
        .sum();
    let cost = rd(
        distortion,
        Bits::whole(bank_bits(&bank, plane, refs, view)?),
        lambda,
    );
    Ok((cost < 0).then_some((cost, bank)))
}

pub(super) fn fit_multi_class(
    merged: &[WeightedStats],
    plane: usize,
    refs: (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
    lambda: Lambda,
    allow_lossy: bool,
) -> Result<Option<(i128, WienerNsFrameFilterBank)>> {
    let mut classes = initial_shape_classes(merged, plane, lambda)?;
    match_multi_class(merged, &mut classes, plane, refs, view, lambda, allow_lossy)
}

/// Optimizes `match_index`, `merged`, and RD-refined coefficients for every
/// class in `classes` across AV2 § 5.20.10.6 Groups 0, 1 and 2.
pub(super) fn match_bank(
    merged: &[WeightedStats],
    classes: &mut [WienerNsFrameFilterClass],
    plane: usize,
    refs: (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
    lambda: Lambda,
    allow_lossy: bool,
) -> Result<()> {
    let num_classes = classes.len();
    let chroma = plane > 0;
    let n_coeffs = merged.first().map_or(LUMA_COEFFS, WeightedStats::len);
    let counts = wiener_group_counts(plane, num_classes, refs.0, view.lr_pc_wiener_disabled);
    let total_dict = counts[0] + counts[1] + counts[2];
    let mut dict: [Option<[i16; MAX_GROUPS]>; MAX_DICTIONARY_SLOTS] = [None; MAX_DICTIONARY_SLOTS];
    dict[0] = Some([0; MAX_GROUPS]);
    for (m, slot) in dict
        .iter_mut()
        .enumerate()
        .take(total_dict)
        .skip(num_classes)
    {
        *slot = dict_entry_coeffs(plane, m, num_classes, counts[1], refs.1, &[], n_coeffs);
    }

    let class_rd = |c: usize,
                    cl: &WienerNsFrameFilterClass,
                    prev_group: usize,
                    ref_c: &[i16; MAX_GROUPS]|
     -> i128 {
        let m = usize::from(cl.match_index);
        let group = if m < counts[0] {
            0
        } else if m < counts[0] + counts[1] {
            1
        } else {
            2
        };
        let n = if group == 0 { c + 1 } else { counts[group] };
        let base = match group {
            0 => 0,
            1 => counts[0],
            _ => counts[0] + counts[1],
        };
        let group_bits = if counts[1] == 0 && counts[2] == 0 {
            0
        } else if group == prev_group {
            1
        } else {
            2
        };
        let idx_bits = if n > 1 {
            subexp_bits(
                (base as i32, (base + n) as i32),
                (base + (n >> 1)) as i32,
                4,
                m as i32,
            )
        } else {
            0
        };
        let mut bits = group_bits + idx_bits + 1;
        if !cl.merged {
            let num_subsets = if chroma { 3 } else { 4 };
            let subset = usize::from(cl.subset.unwrap_or(0));
            bits += ((subset + 1).min(num_subsets - 1)) as u32;
            if chroma && subset > 0 {
                bits += 1;
            }
            let pi = usize::from(chroma);
            let mut j = 0;
            while j < n_coeffs {
                if wiener_ns_tap_present(chroma, subset, j) {
                    let (min, max) = wiener_ns_coeff_range(chroma, j).unwrap_or((0, 0));
                    let k = u32::from(WIENER_NS_TAPS_K[pi][j]);
                    bits += subexp_bits(
                        (i32::from(min), i32::from(max) + 1),
                        i32::from(ref_c[j]),
                        k.saturating_sub(3),
                        i32::from(cl.coeffs[j]),
                    );
                }
                let paired = !cl.merged && chroma && j >= CHROMA_SHORT && cl.wiener_ns_uv_sym;
                j += 1 + usize::from(paired);
            }
        }
        rd(
            predicted_delta(&merged[c], &cl.coeffs),
            Bits::whole(bits),
            lambda,
        )
    };

    let mut prev_group = 0usize;
    for c in 0..num_classes {
        if merged[c].samples == 0 {
            let zero = merged_class(0, &[0i16; MAX_GROUPS][..n_coeffs])?;
            classes[c] = zero;
            if c + 1 < num_classes {
                dict[c + 1] = Some([0; MAX_GROUPS]);
            }
            prev_group = 0;
            continue;
        }
        let orig = classes[c];
        let mut best_class = orig;
        let zero_ref = [0i16; MAX_GROUPS];
        let mut best_cost = class_rd(c, &orig, prev_group, &zero_ref);

        if orig.merged || orig.coeffs.iter().all(|&x| x == 0) {
            classes[c] = merged_class(0, &zero_ref[..n_coeffs])?;
            if c + 1 < num_classes {
                dict[c + 1] = Some([0; MAX_GROUPS]);
            }
            prev_group = 0;
            continue;
        }
        if allow_lossy {
            let zero_merged = merged_class(0, &zero_ref[..n_coeffs])?;
            let zero_cost = class_rd(c, &zero_merged, prev_group, &zero_ref);
            if zero_cost < best_cost {
                best_cost = zero_cost;
                best_class = zero_merged;
            }
        }

        let mut cand_ms = Vec::with_capacity(4);
        let mut g0_l1: Vec<(i32, usize)> = (1..=c)
            .filter_map(|m| {
                let dc = dict[m]?;
                let l1: i32 = orig.coeffs[..n_coeffs]
                    .iter()
                    .zip(&dc[..n_coeffs])
                    .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
                    .sum();
                Some((l1, m))
            })
            .collect();
        crate::sort_small_by_key(&mut g0_l1, |&(d, m)| (d, m));
        cand_ms.extend(g0_l1.iter().take(2).map(|&(_, m)| m));

        let mut remote_l1: Vec<(i32, usize)> = (num_classes..total_dict)
            .filter_map(|m| {
                let dc = dict[m]?;
                let l1: i32 = orig.coeffs[..n_coeffs]
                    .iter()
                    .zip(&dc[..n_coeffs])
                    .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
                    .sum();
                Some((l1, m))
            })
            .collect();
        crate::sort_small_by_key(&mut remote_l1, |&(d, m)| (d, m));
        cand_ms.extend(remote_l1.iter().take(2).map(|&(_, m)| m));

        let subset = usize::from(orig.subset.unwrap_or(0));
        let groups = tap_groups(n_coeffs, chroma, subset, orig.wiener_ns_uv_sym);
        for &m in &cand_ms {
            let Some(ref_c) = dict[m] else {
                continue;
            };
            let mut coeffs = orig.coeffs;
            if allow_lossy && !orig.merged {
                refine_rd(
                    &merged[c],
                    chroma,
                    &groups,
                    &mut coeffs[..n_coeffs],
                    &ref_c,
                    lambda,
                );
            }
            let trial = if coeffs[..n_coeffs] == ref_c[..n_coeffs] {
                merged_class(m, &coeffs[..n_coeffs])?
            } else {
                let mut cl = class_of(subset, orig.wiener_ns_uv_sym, &coeffs[..n_coeffs])?;
                cl.match_index = m as u8;
                cl
            };
            let cost = class_rd(c, &trial, prev_group, &ref_c);
            if cost < best_cost {
                best_cost = cost;
                best_class = trial;
            }
        }

        if allow_lossy {
            let mut merged_cands: Vec<(i128, usize, [i16; MAX_GROUPS])> = (1..=c)
                .chain(num_classes..total_dict)
                .filter_map(|m| {
                    let dc = dict[m]?;
                    let d = merged[c].sse_delta(&dc[..n_coeffs]);
                    Some((d, m, dc))
                })
                .collect();
            crate::sort_small_by_key(&mut merged_cands, |&(d, m, _)| (d, m));
            for &(_, m, ref dc) in merged_cands.iter().take(2) {
                let trial = merged_class(m, &dc[..n_coeffs])?;
                let cost = class_rd(c, &trial, prev_group, dc);
                if cost < best_cost {
                    best_cost = cost;
                    best_class = trial;
                }
            }
        }
        classes[c] = best_class;
        if c + 1 < num_classes {
            let mut packed = [0i16; MAX_GROUPS];
            packed[..n_coeffs].copy_from_slice(&best_class.coeffs[..n_coeffs]);
            dict[c + 1] = Some(packed);
        }
        let m = usize::from(best_class.match_index);
        prev_group = if m < counts[0] {
            0
        } else if m < counts[0] + counts[1] {
            1
        } else {
            2
        };
    }
    Ok(())
}

fn shape_list(chroma: bool) -> &'static [(usize, bool)] {
    if chroma {
        &[(0, false), (1, false), (1, true), (2, false), (2, true)]
    } else {
        &[(0, false), (1, false), (2, false), (3, false)]
    }
}

fn fit_shape(
    stats: &WeightedStats,
    chroma: bool,
    subset: usize,
    sym: bool,
) -> Option<[i16; MAX_GROUPS]> {
    let coeff_len = stats.len();
    if coeff_len > MAX_GROUPS {
        return None;
    }
    let groups = tap_groups(coeff_len, chroma, subset, sym);
    let weights = solve(stats, &groups)?;
    let mut coeffs = [0i16; MAX_GROUPS];
    for (group, &w) in groups.iter().zip(&weights[..groups.len()]) {
        let (min, max) = wiener_ns_coeff_range(chroma, group[0]).unwrap_or((0, 0));
        let value = ((w * PREC).round() as i64).clamp(i64::from(min), i64::from(max));
        for &j in group {
            coeffs[j] = value as i16;
        }
    }
    refine(stats, chroma, &groups, &mut coeffs[..coeff_len]);
    Some(coeffs)
}

fn best_shape_class(
    stats: &WeightedStats,
    plane: usize,
    lambda: Lambda,
) -> Result<Option<WienerNsFrameFilterClass>> {
    let chroma = plane > 0;
    let coeff_len = stats.len();
    if coeff_len > MAX_GROUPS {
        return Ok(None);
    }
    let pi = usize::from(chroma);
    let num_subsets = if chroma { 3 } else { 4 };
    let mut best: Option<(i128, WienerNsFrameFilterClass)> = None;
    for &(subset, sym) in shape_list(chroma) {
        let Some(coeffs) = fit_shape(stats, chroma, subset, sym) else {
            continue;
        };
        let d = predicted_delta(stats, &coeffs[..coeff_len]);
        let mut bits = ((subset + 1).min(num_subsets - 1)) as u32 + 1;
        if chroma && subset > 0 {
            bits += 1;
        }
        let mut j = 0;
        while j < coeff_len {
            if wiener_ns_tap_present(chroma, subset, j) {
                let (min, max) = wiener_ns_coeff_range(chroma, j).unwrap_or((0, 0));
                let k = u32::from(WIENER_NS_TAPS_K[pi][j]);
                bits += subexp_bits(
                    (i32::from(min), i32::from(max) + 1),
                    0,
                    k.saturating_sub(3),
                    i32::from(coeffs[j]),
                );
            }
            let paired = chroma && j >= CHROMA_SHORT && sym;
            j += 1 + usize::from(paired);
        }
        let score = rd(d, Bits::whole(bits), lambda);
        if score < 0 && best.as_ref().is_none_or(|(bd, _)| score < *bd) {
            best = Some((score, class_of(subset, sym, &coeffs[..coeff_len])?));
        }
    }
    Ok(best.map(|(_, c)| c))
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

fn a_at(stats: &WeightedStats, i: usize, j: usize) -> f64 {
    stats.a_f64(i, j)
}

/// `A` and `b` of the group features: each group feature is the sum of the
/// features of its coefficients.
fn group_a(stats: &WeightedStats, g: &[usize], h: &[usize]) -> f64 {
    g.iter()
        .flat_map(|&i| h.iter().map(move |&j| a_at(stats, i, j)))
        .sum()
}

fn group_b(stats: &WeightedStats, g: &[usize]) -> f64 {
    g.iter().map(|&i| stats.b_f64(i)).sum()
}

const MAX_GROUPS: usize = super::CHROMA_COEFFS;

/// The least-squares weights of `groups`, by a Cholesky factorization with
/// adaptive Tikhonov regularization scaled by sample count, or `None` for a
/// singular system.
fn solve(stats: &WeightedStats, groups: &[TapGroup]) -> Option<[f64; MAX_GROUPS]> {
    let n = groups.len();
    let trace: f64 = groups.iter().map(|g| group_a(stats, g, g)).sum();
    if n == 0 || n > MAX_GROUPS || trace <= 0.0 {
        return None;
    }
    let scale = if stats.samples < 64 {
        (1e-3 / stats.samples.max(1) as f64).clamp(1e-6, 1e-3)
    } else {
        1e-6
    };
    let ridge = trace / n as f64 * scale;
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
fn refine(stats: &WeightedStats, chroma: bool, groups: &[TapGroup], coeffs: &mut [i16]) {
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

/// Bit cost of coding `value` via AV2 `write_signed_subexp_with_ref`.
fn subexp_bits((low, high): (i32, i32), reference: i32, k: u32, value: i32) -> u32 {
    let recenter = |r: i32, x: i32| {
        if x > 2 * r {
            x
        } else if x >= r {
            (x - r) << 1
        } else {
            ((r - x) << 1) - 1
        }
    };
    let ns_bits = |v: u32, n: u32| -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = u32::BITS - (n - 1).leading_zeros();
        let m = (1u32 << w) - n;
        if v < m { w - 1 } else { w }
    };
    let (mx, offset) = (high - low, value - low);
    let r = (reference - low).clamp(0, mx - 1);
    let coded = if r <= mx / 2 {
        recenter(r, offset)
    } else {
        recenter(mx - 1 - r, mx - 1 - offset)
    };
    let (mut round, mut base, mut total) = (0u32, 0i32, 0u32);
    loop {
        let bits = if round == 0 { k } else { k + round - 1 };
        let step = 1i32 << bits;
        if mx <= base + 3 * step {
            return total + ns_bits((coded - base) as u32, (mx - base) as u32);
        }
        if coded < base + step {
            return total + 1 + bits;
        }
        total += 1;
        round += 1;
        base += step;
    }
}

/// Steps tap groups by `±1` using joint quadratic `sse_delta` and exact
/// `FrameLrWienerNs` subexp bit deltas against `ref_coeffs` (`<= 2` passes).
fn refine_rd(
    stats: &WeightedStats,
    chroma: bool,
    groups: &[TapGroup],
    coeffs: &mut [i16],
    ref_coeffs: &[i16; MAX_GROUPS],
    lambda: Lambda,
) {
    let n = groups.len();
    if n == 0 || n > MAX_GROUPS {
        return;
    }
    let pi = usize::from(chroma);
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
        diag[index] = group_a(stats, group, group) / (PREC * PREC);
        gb[index] = group_b(stats, group) / PREC;
    }
    let tap_bits = |j: usize, val: i16| -> u32 {
        let (min, max) = wiener_ns_coeff_range(chroma, j).unwrap_or((0, 0));
        let k = u32::from(WIENER_NS_TAPS_K[pi][j]);
        subexp_bits(
            (i32::from(min), i32::from(max) + 1),
            i32::from(ref_coeffs[j]),
            k.saturating_sub(3),
            i32::from(val),
        )
    };
    let bit_cost = i128::from(lambda.sse_per_bit_q16()) * i128::from(Bits::whole(1).0);
    let sse_scale = (1u64 << (16 + Bits::FRAC_BITS)) as f64;
    for _ in 0..2 {
        let mut changed = false;
        for (index, group) in groups.iter().enumerate() {
            let j0 = group[0];
            let (min, max) = wiener_ns_coeff_range(chroma, j0).unwrap_or((0, 0));
            let linear = 2.0 * (row_a[index] / (PREC * PREC) - gb[index]);
            let base_bits = tap_bits(j0, coeffs[j0]);
            let mut best = (0i128, 0i16);
            for step in [-1i16, 1] {
                let next = coeffs[j0] + step;
                if next < min || next > max {
                    continue;
                }
                let d_sse = (f64::from(step) * linear + diag[index]) * sse_scale;
                let d_bits = i128::from(tap_bits(j0, next)) - i128::from(base_bits);
                let d_rd = d_sse.round() as i128 + d_bits * bit_cost;
                if d_rd < best.0 {
                    best = (d_rd, step);
                }
            }
            if best.1 != 0 {
                let d = f64::from(best.1);
                for &j in group {
                    coeffs[j] += best.1;
                }
                for (g_idx, g) in groups.iter().enumerate() {
                    row_a[g_idx] += d * group_a(stats, g, group);
                }
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// The predicted squared-error change of filtering the samples of `stats`
/// with `coeffs`: `c^T A c / 2^14 - 2 c.b / 2^7`, plus the `1/12` per sample
/// that rounding the output to integers adds.
pub(super) fn predicted_delta(stats: &WeightedStats, coeffs: &[i16]) -> i64 {
    if coeffs.iter().all(|&c| c == 0) {
        return 0;
    }
    stats.sse_delta(coeffs) as i64 + (stats.samples as i64 + 6) / 12
}

pub(super) fn one_class_bank(
    subset: usize,
    sym: bool,
    coeffs: &[i16],
) -> Result<WienerNsFrameFilterBank> {
    bank_of(&[class_of(subset, sym, coeffs)?])
}

fn merged_class(match_index: usize, coeffs: &[i16]) -> Result<WienerNsFrameFilterClass> {
    Ok(WienerNsFrameFilterClass {
        match_index: match_index as u8,
        merged: true,
        subset: None,
        wiener_ns_uv_sym: false,
        coeffs: WienerNsCoeffs::from_iter_checked(coeffs.iter().copied()).ok_or_else(bad_bank)?,
    })
}

/// A coded class with `coeffs`, matched to the zero filter.
fn class_of(subset: usize, sym: bool, coeffs: &[i16]) -> Result<WienerNsFrameFilterClass> {
    Ok(WienerNsFrameFilterClass {
        match_index: 0,
        merged: false,
        subset: Some(subset as u8),
        wiener_ns_uv_sym: sym,
        coeffs: WienerNsCoeffs::from_iter_checked(coeffs.iter().copied()).ok_or_else(bad_bank)?,
    })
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

/// Exact § 5.20.10.6 bits of `bank` on `plane` against `refs`.
pub(super) fn bank_bits(
    bank: &WienerNsFrameFilterBank,
    plane: usize,
    refs: (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
) -> Result<u32> {
    let mut writer = BitWriter::new();
    write_frame_wiener_ns_filter(&mut writer, plane, refs, view, bank)
        .map_err(coding("Wiener-NS bank"))?;
    Ok(writer.bit_len() as u32)
}

#[cfg(test)]
mod tests {
    use super::super::{CHROMA_COEFFS, LUMA_COEFFS};
    use super::*;
    use crate::kernels::wiener::accumulate_scalar;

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
        accumulate_scalar(&rows, &target, &mut stats);
        stats.samples = 0;
        let wstats = WeightedStats::from_unweighted(&stats);
        let groups = tap_groups(LUMA_COEFFS, false, 3, false);
        let weights = solve(&wstats, &groups).unwrap();
        for (w, &c) in weights.iter().zip(&truth) {
            assert!((w * PREC - f64::from(c)).abs() < 0.3, "{} vs {c}", w * PREC);
        }
        let predicted = predicted_delta(&wstats, &truth) as f64;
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

    /// § 5.20.10.6 Group 0/1/2 dictionary matching round-trips through
    /// `write_lr_params_for_inter` and `parse_lr_params_for_inter` for both
    /// luma (including Group 2 `PC_WIENER_FILTERS[0]`) and chroma (Group 1
    /// cross-plane).
    #[test]
    fn dictionary_group_matching_round_trips_for_luma_and_chroma() {
        use crate::write::write_lr_params_for_inter;
        use splot_core::bitio::BitReader;
        use splot_core::headers::frame::{
            FrameRestorationType, LrGeometry, LrParams, LrPlaneParams, parse_lr_params_for_inter,
        };
        use splot_core::headers::sequence::SuperblockSize;

        let pcw_0 = dict_entry_coeffs(0, 4, 2, 2, &[None, None], &[], LUMA_COEFFS).unwrap();
        let ref_luma: [i16; LUMA_COEFFS] = [-4, 2, 1, -1, 3, 0, 2, 1, 0, -1, 2, 0, -2, 1, 0, 0];
        let mut s_ref = WienerStats::new(LUMA_COEFFS);
        s_ref.samples = 4096;
        let mut s_pcw = WienerStats::new(LUMA_COEFFS);
        s_pcw.samples = 4096;
        for c in 0..LUMA_COEFFS {
            let mut feat: [Vec<i32>; LUMA_COEFFS] = core::array::from_fn(|_| vec![0i32; 64]);
            let mut tgt_r = vec![0i32; 64];
            let mut tgt_p = vec![0i32; 64];
            for i in 0..64 {
                let v = if i % 2 == 0 { 220 } else { -190 };
                feat[c][i] = v;
                tgt_r[i] = (i32::from(ref_luma[c]) * v + 64).div_euclid(128);
                tgt_p[i] = (i32::from(pcw_0[c]) * v + 64).div_euclid(128);
            }
            let rf: [&[i32]; LUMA_COEFFS] = core::array::from_fn(|k| feat[k].as_slice());
            accumulate_scalar(&rf, &tgt_r, &mut s_ref);
            accumulate_scalar(&rf, &tgt_p, &mut s_pcw);
        }

        let view = SequenceFilterConfig {
            enable_restoration: true,
            ..SequenceFilterConfig::default()
        };
        let lambda = Lambda::from_qindex(128, splot_recon::BitDepth::Eight).unwrap();
        let ref_slice: [Option<&[i16]>; 2] = [Some(&ref_luma), None];
        let bank = fit_multi_class(
            &[
                WeightedStats::from_unweighted(&s_ref),
                WeightedStats::from_unweighted(&s_pcw),
            ],
            0,
            (2, &ref_slice),
            &view,
            lambda,
            true,
        )
        .unwrap()
        .unwrap()
        .1;
        assert_eq!(bank.classes[0].match_index, 2);
        assert!(bank.classes[0].merged);
        assert_eq!(bank.classes[1].match_index, 4);
        assert!(bank.classes[1].merged);

        let ref_uv: [i16; CHROMA_COEFFS] =
            [6, -3, 2, 1, -2, 2, 1, -1, 0, 2, -1, 1, 0, -1, 1, 0, 1, -1];
        let mut s_uv = WienerStats::new(CHROMA_COEFFS);
        s_uv.samples = 4096;
        for c in 0..CHROMA_COEFFS {
            let mut feat: [Vec<i32>; CHROMA_COEFFS] = core::array::from_fn(|_| vec![0i32; 256]);
            let mut tgt = vec![0i32; 256];
            for i in 0..256 {
                let v = if i % 2 == 0 { 220 } else { -190 };
                feat[c][i] = v;
                tgt[i] = (i32::from(ref_uv[c]) * v + 64).div_euclid(128);
            }
            let rf: [&[i32]; CHROMA_COEFFS] = core::array::from_fn(|k| feat[k].as_slice());
            accumulate_scalar(&rf, &tgt, &mut s_uv);
        }
        let uv_refs: [Option<&[i16]>; 2] = [Some(&ref_uv), None];
        let uv_bank = fit_one_class(
            &WeightedStats::from_unweighted(&s_uv),
            1,
            (2, &uv_refs),
            &view,
            lambda,
        )
        .unwrap()
        .unwrap()
        .1;
        assert_eq!(uv_bank.classes[0].match_index, 1);
        assert!(uv_bank.classes[0].merged);

        let lr_params = LrParams {
            uses_lr: true,
            loop_restoration_size: [128, 64, 64],
            planes: splot_core::tile::InlineVec::from_iter_checked([
                LrPlaneParams {
                    restoration_type: FrameRestorationType::WienerNonsep,
                    frame_filters_on: true,
                    rst_ref_pic_idx: None,
                    num_filter_classes: Some(2),
                    frame_filter_bank: Some(Box::new(bank)),
                },
                LrPlaneParams {
                    restoration_type: FrameRestorationType::WienerNonsep,
                    frame_filters_on: true,
                    rst_ref_pic_idx: None,
                    num_filter_classes: None,
                    frame_filter_bank: Some(Box::new(uv_bank)),
                },
                LrPlaneParams::default(),
            ])
            .unwrap(),
        };
        let lr_refs = LrReferenceFilters {
            num_ref_frames: 1,
            counts: [2, 2, 2],
            taps: [&ref_slice, &uv_refs, &uv_refs],
        };
        let geom = LrGeometry {
            sb_size: SuperblockSize::Block128x128,
            subsampling_x: 1,
            subsampling_y: 1,
        };
        let mut writer = BitWriter::new();
        write_lr_params_for_inter(&mut writer, &lr_params, (false, 3), &view, geom, lr_refs)
            .unwrap();
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes, splot_core::span::ByteOffset::new(0));
        let parsed = parse_lr_params_for_inter(
            &mut reader,
            false,
            3,
            &view,
            geom,
            1,
            [2, 2, 2],
            &[&ref_slice, &uv_refs, &uv_refs],
            &[0],
            None,
        )
        .unwrap();
        assert_eq!(parsed, lr_params);
        let _ = (wiener_group_counts, FrameLrRefs::as_write_refs);
    }
}
