// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.12.2 IntrABC (IBC) reference-block-vector stack derivation.

use splot_core::headers::sequence::DrlReorder;

use super::intrabc_records::IntrabcRefSelection;
use crate::prediction::inter::{FixedStack, MotionVector, find_mv_stack::REF_MV_BANK_SIZE};

/// Ordered IntraBC references addressable by the current DRL syntax.
pub type IntrabcRefMvs = FixedStack<MotionVector, REF_MV_BANK_SIZE>;
const MAX_SMVP_AXIS_MI: usize = 16;
const MI_SIZE: i32 = 4;
const MAX_PR_NUM: u32 = 16;
const MAX_REF_MV_STACK_SIZE: usize = 6;
const MAX_SPATIAL_INTRABC_CANDIDATES: usize = 12;
const ADJACENT_SMVP_WEIGHT: u16 = 1;
const OTHER_SMVP_WEIGHT: u16 = 0;
const PROBE_SERIAL_SHIFT: u32 = 16;
const PROBE_COL_MASK: i32 = (1 << PROBE_SERIAL_SHIFT) - 1;
const INTRABC_DELAY_PIXELS: i32 = 256;

pub(crate) type SpatialBvStack = FixedStack<WeightedBv, MAX_SPATIAL_INTRABC_CANDIDATES>;

gen_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct IntrabcStackGeometry { pub mi_row: usize, pub mi_col: usize, pub n4w: usize, pub n4h: usize, pub sb_samples: i32, pub frame_w: i32, pub frame_h: i32 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct SpatialScanGeometry { pub mi_row: usize, pub mi_col: usize, pub n4w: usize, pub n4h: usize, pub mi_rows: usize, pub mi_cols: usize, pub sb_size4: usize }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct WeightedBv { pub(crate) mv: MotionVector, pub(crate) weight: u16 }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct SpatialIntrabcScan { pub(crate) candidates: SpatialBvStack, pub(crate) nearest_len: usize, pub(crate) comparisons: u32 }
    /// Parse-time record of spatial IBC probes, replayed once neighbours resolve.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct SpatialIntrabcProbes { probes: SpatialBvStack, nearest_len: usize }
}

impl SpatialIntrabcProbes {
    def_fns! {
        pub fn resolve(&self, lookup: impl Fn(usize, usize) -> Option<MotionVector>) -> SpatialIntrabcScan => {
            let (mut candidates, mut nearest_len, mut comparisons) = (SpatialBvStack::new(), 0, 0u32);
            for (index, probe) in self.probes.iter().enumerate() {
                if index == self.nearest_len { nearest_len = candidates.len(); }
                if candidates.len() >= MAX_REF_MV_STACK_SIZE { continue; }
                let Some(mv) = usize::try_from(probe.mv.row).ok().zip(usize::try_from(probe.mv.col & PROBE_COL_MASK).ok()).and_then(|(r, c)| lookup(r, c)) else { continue; };
                merge_or_push_weighted(&mut candidates, mv, probe.weight, &mut comparisons);
            }
            if self.nearest_len == self.probes.len() { nearest_len = candidates.len(); }
            SpatialIntrabcScan { candidates, nearest_len, comparisons }
        };
    }
}

def_fns! {
    #[inline]
    fn merge_or_push_weighted(candidates: &mut SpatialBvStack, mv: MotionVector, weight: u16, comparisons: &mut u32) => {
        let matched = budgeted_match(candidates.iter().map(|e| e.mv), mv, comparisons);
        if let Some(at) = matched { candidates[at].weight = candidates[at].weight.saturating_add(weight); }
        else { let pushed = candidates.try_push(WeightedBv { mv, weight }); debug_assert!(pushed, "spatial IntrABC scan exceeded MAX_SPATIAL_INTRABC_CANDIDATES"); }
    };
    fn budgeted_match(mut entries: impl ExactSizeIterator<Item = MotionVector>, cand: MotionVector, comparisons: &mut u32) -> Option<usize> => {
        if *comparisons >= MAX_PR_NUM { return None; }
        let (len, found) = (entries.len(), entries.position(|mv| mv == cand));
        *comparisons = comparisons.saturating_add(found.map_or(len, |i| i + 1) as u32);
        found
    };
    pub fn capture_spatial_intrabc_probes(geometry: SpatialScanGeometry, is_coded: impl Fn(usize, usize) -> bool, block_base_col: impl Fn(usize, usize) -> Option<usize>) -> SpatialIntrabcProbes => {
        let (is_coded, serial) = (&is_coded, core::cell::Cell::new(0i32));
        let encoded = spatial_intrabc_scan_with_base_col(geometry, |row, col| {
            if !is_coded(row, col) { return None; }
            let tag = serial.get();
            serial.set(tag.wrapping_add(1));
            Some(MotionVector { row: i32::try_from(row).ok()?, col: i32::try_from(col).ok().filter(|&c| c <= PROBE_COL_MASK)? | (tag << PROBE_SERIAL_SHIFT) })
        }, is_coded, block_base_col);
        SpatialIntrabcProbes { nearest_len: encoded.nearest_len, probes: encoded.candidates }
    };
    pub(crate) fn spatial_intrabc_scan_with_base_col(geometry: SpatialScanGeometry, lookup: impl Fn(usize, usize) -> Option<MotionVector>, is_coded: impl Fn(usize, usize) -> bool, block_base_col: impl Fn(usize, usize) -> Option<usize>) -> SpatialIntrabcScan => {
        let ((row, col, bw4, bh4), mut candidates, mut comparisons) = ((geometry.mi_row, geometry.mi_col, geometry.n4w, geometry.n4h), SpatialBvStack::new(), 0u32);
        let push = |cands: &mut SpatialBvStack, comps: &mut u32, r: usize, c: usize, w: u16| {
            if r < geometry.mi_rows && c < geometry.mi_cols && let Some(mv) = lookup(r, c) { merge_or_push_weighted(cands, mv, w, comps); }
        };
        let sb_col = |raw: i32| usize::try_from(i32::try_from((col >> 1) << 1).ok()?.checked_add(raw)?).ok().filter(|&c| row > 0 && c < geometry.mi_cols);
        let tile_col = |c: Option<usize>| c.filter(|&c| row > 0 && c < geometry.mi_cols);
        let [step8, step10, step12, step14] = if let Some(above_row) = row.checked_sub(1) {
            if geometry.sb_size4 != 0 && row.is_multiple_of(geometry.sb_size4) {
                [sb_col(i32::try_from(bw4.saturating_sub(2)).unwrap_or(i32::MAX)), (!matches!(bw4, 1 | 2)).then(|| sb_col(0)).flatten(),
                 (bw4 <= MAX_SMVP_AXIS_MI).then(|| sb_col(i32::try_from(bw4.max(2)).unwrap_or(i32::MAX))).flatten(), sb_col(-2)]
            } else {
                let has_tr = geometry.sb_size4 != 0 && (col % geometry.sb_size4) + bw4 < geometry.sb_size4
                    && col.checked_add(bw4).is_some_and(|tr| above_row < geometry.mi_rows && tr < geometry.mi_cols && is_coded(above_row, tr));
                [tile_col(col.checked_add(bw4.saturating_sub(1))), (bw4 != 1).then(|| tile_col(Some(col))).flatten(),
                 (bw4 <= MAX_SMVP_AXIS_MI && has_tr).then(|| tile_col(col.checked_add(bw4))).flatten(), tile_col(col.checked_sub(1))]
            }
        } else { [None; 4] };
        let push_above = |cands: &mut SpatialBvStack, comps: &mut u32, c: Option<usize>| {
            if let (Some(above), Some(c)) = (row.checked_sub(1), c) { push(cands, comps, above, c, if c < col { OTHER_SMVP_WEIGHT } else { ADJACENT_SMVP_WEIGHT }); }
        };
        if let (Some(lc), Some(r)) = (col.checked_sub(1), row.checked_add(bh4.saturating_sub(1))) { push(&mut candidates, &mut comparisons, r, lc, ADJACENT_SMVP_WEIGHT); }
        push_above(&mut candidates, &mut comparisons, step8);
        if bh4 >= 2 && let Some(lc) = col.checked_sub(1) { push(&mut candidates, &mut comparisons, row, lc, ADJACENT_SMVP_WEIGHT); }
        push_above(&mut candidates, &mut comparisons, step10);
        if bh4 <= MAX_SMVP_AXIS_MI && let (Some(lc), Some(r)) = (col.checked_sub(1), row.checked_add(bh4)) { push(&mut candidates, &mut comparisons, r, lc, ADJACENT_SMVP_WEIGHT); }
        push_above(&mut candidates, &mut comparisons, step12);
        push_above(&mut candidates, &mut comparisons, step14);
        let (nearest_len, delta_col) = (candidates.len(), -3 + if bw4 == 1 { (col & 1) as i32 } else { 0 });
        for mv_row in [row.checked_add(bh4.saturating_sub(1)), (bh4 > 1).then_some(row)].into_iter().flatten() {
            if let Some(other_col) = col.checked_sub(1)
                && let Some(mv_col) = i32::try_from(col).ok().and_then(|c| c.checked_add(delta_col)).and_then(|c| usize::try_from(c).ok())
                && mv_row < geometry.mi_rows && mv_col < geometry.mi_cols
                && let (Some(cb), Some(ob)) = (block_base_col(mv_row, mv_col), block_base_col(mv_row, other_col)) && cb != ob
            { push(&mut candidates, &mut comparisons, mv_row, mv_col, OTHER_SMVP_WEIGHT); }
        }
        SpatialIntrabcScan { candidates, nearest_len, comparisons }
    };
}

#[cfg(test)]
pub(crate) fn build_intrabc_ref_mv_stack_from_candidates(
    bank_candidates: &[MotionVector],
    geometry: IntrabcStackGeometry,
    enable_refmvbank: bool,
    spatial: &[MotionVector],
    spatial_comparisons: u32,
) -> Vec<MotionVector> {
    build_intrabc_ref_mv_stack(
        bank_candidates,
        geometry,
        enable_refmvbank,
        IntrabcRefMvs::from_entries(spatial.iter().copied()),
        spatial_comparisons,
        REF_MV_BANK_SIZE,
    )
    .to_vec()
}

def_fns! {
    #[inline]
    fn build_intrabc_ref_mv_stack(bank_candidates: &[MotionVector], geometry: IntrabcStackGeometry, enable_refmvbank: bool, mut stack: IntrabcRefMvs, mut comparisons: u32, max_count: usize) -> IntrabcRefMvs => {
        let (block_w, block_h) = (i32::try_from(geometry.n4w.saturating_mul(4)).unwrap_or(i32::MAX), i32::try_from(geometry.n4h.saturating_mul(4)).unwrap_or(i32::MAX));
        let (mi_row, mi_col) = (i32::try_from(geometry.mi_row).unwrap_or(i32::MAX), i32::try_from(geometry.mi_col).unwrap_or(i32::MAX));
        if enable_refmvbank {
            for &cand in bank_candidates {
                if stack.len() >= max_count { break; }
                if budgeted_match(stack.iter().copied(), cand, &mut comparisons).is_none() {
                    let (ref_x, ref_y) = (mi_col * MI_SIZE + cand.col / 8, mi_row * MI_SIZE + cand.row / 8);
                    if ref_x > -block_w && ref_y > -block_h && ref_x < geometry.frame_w && ref_y < geometry.frame_h { let _ = stack.try_push(cand); }
                }
            }
        }
        let sb = geometry.sb_samples;
        for (dx, dy) in [(0, -sb), (-sb - INTRABC_DELAY_PIXELS, 0), (0, -block_h), (-block_w, 0)].into_iter().take(max_count - stack.len()) {
            let _ = stack.try_push(MotionVector { row: dy * 8, col: dx * 8 });
        }
        stack
    };
    fn ordered_spatial(spatial: &SpatialIntrabcScan, drl_reorder: DrlReorder) -> impl Iterator<Item = MotionVector> + Clone + '_ => {
        let entries = &spatial.candidates;
        let nearest_len = spatial.nearest_len.min(entries.len());
        let reorder = matches!(drl_reorder, DrlReorder::Always) || (matches!(drl_reorder, DrlReorder::Constraint) && nearest_len >= 4);
        let top = if reorder && nearest_len > 1 {
            entries[..nearest_len].iter().enumerate().min_by_key(|(_, bv)| core::cmp::Reverse(bv.weight)).map_or(0, |(i, _)| i)
        } else { 0 };
        entries.iter().enumerate().map(move |(i, bv)| {
            if i == 0 { entries[top].mv } else if i == top { entries[0].mv } else { bv.mv }
        })
    };
    /// Resolve every coded DRL slot. A neighbour beyond the retained prefix may still be promoted.
    pub fn intrabc_ref_mv_stack(bank_candidates: &[MotionVector], geometry: IntrabcStackGeometry, spatial: &SpatialIntrabcScan, enable_refmvbank: bool, drl_reorder: DrlReorder, selection: IntrabcRefSelection) -> IntrabcRefMvs => {
        let ordered = ordered_spatial(spatial, drl_reorder).take(selection.max_count());
        build_intrabc_ref_mv_stack(bank_candidates, geometry, enable_refmvbank, IntrabcRefMvs::from_entries(ordered), spatial.comparisons, selection.max_count())
    };
    pub fn select_intrabc_ref_mv_from_candidates(bank_candidates: &[MotionVector], geometry: IntrabcStackGeometry, spatial: &SpatialIntrabcScan, enable_refmvbank: bool, drl_reorder: DrlReorder, selection: IntrabcRefSelection) -> MotionVector => {
        let ordered = ordered_spatial(spatial, drl_reorder);
        if let Some(mv) = ordered.clone().nth(selection.index()) { return mv; }
        build_intrabc_ref_mv_stack(bank_candidates, geometry, enable_refmvbank, IntrabcRefMvs::from_entries(ordered), spatial.comparisons, selection.index() + 1)[selection.index()]
    };
}

#[cfg(test)]
#[path = "intrabc_ref_mv_stack_tests.rs"]
mod tests;
