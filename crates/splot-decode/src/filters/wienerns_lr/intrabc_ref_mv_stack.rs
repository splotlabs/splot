// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.12.2 IntrABC (IBC) reference-block-vector stack derivation.

use splot_core::headers::sequence::DrlReorder;

use super::intrabc_records::IntrabcRefSelection;
use crate::prediction::inter::{FixedStack, MotionVector};

const REF_MV_BANK_SIZE: usize = 4;
const MAX_SMVP_AXIS_MI: usize = 16;
const MI_SIZE: i32 = 4;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RmbCandBounds {
    mi_row: i32,
    mi_col: i32,
    block_w: i32,
    block_h: i32,
    frame_w: i32,
    frame_h: i32,
}

const MAX_PR_NUM: u32 = 16;
/// AV2 § 3 `MAX_REF_MV_STACK_SIZE` (`docs/spec/av2/1.0.0/03-symbols.md:514`).
const MAX_REF_MV_STACK_SIZE: usize = 6;

/// Capacity of one § 7.12.2.6 / § 7.12.2.5 spatial IntrABC scan.
///
/// The parse-time capture records every coded probe: seven scan-point calls
/// and two scan-col calls, each appending at most one entry.
/// `SpatialIntrabcProbes::resolve` applies the § 7.12.2.6 stop at
/// `MAX_REF_MV_STACK_SIZE`.
const MAX_SPATIAL_INTRABC_CANDIDATES: usize = 12;

pub(crate) type SpatialBvStack = FixedStack<WeightedBv, MAX_SPATIAL_INTRABC_CANDIDATES>;

#[inline]
fn merge_or_push_weighted(
    candidates: &mut SpatialBvStack,
    mv: MotionVector,
    weight: u16,
    comparisons: &mut u32,
) {
    let matched = (*comparisons < MAX_PR_NUM).then(|| {
        let found = candidates.iter().position(|entry| entry.mv == mv);
        *comparisons = comparisons.saturating_add(match found {
            Some(at) => at as u32 + 1,
            None => candidates.len() as u32,
        });
        found
    });
    if let Some(Some(at)) = matched {
        candidates[at].weight = candidates[at].weight.saturating_add(weight);
    } else {
        let pushed = candidates.try_push(WeightedBv { mv, weight });
        debug_assert!(
            pushed,
            "spatial IntrABC scan exceeded MAX_SPATIAL_INTRABC_CANDIDATES"
        );
    }
}

fn budgeted_dedup_finds(stack: &[MotionVector], cand: MotionVector, comparisons: &mut u32) -> bool {
    if *comparisons >= MAX_PR_NUM {
        return false;
    }
    for (visited, entry) in stack.iter().enumerate() {
        if *entry == cand {
            *comparisons = comparisons.saturating_add(visited as u32 + 1);
            return true;
        }
    }
    *comparisons = comparisons.saturating_add(stack.len() as u32);
    false
}

fn check_rmb_cand(
    cand: MotionVector,
    stack: &[MotionVector],
    bounds: RmbCandBounds,
    comparisons: &mut u32,
) -> bool {
    if budgeted_dedup_finds(stack, cand, comparisons) {
        return false;
    }
    let ref_x = bounds.mi_col * MI_SIZE + cand.col / 8;
    let ref_y = bounds.mi_row * MI_SIZE + cand.row / 8;
    ref_x > -bounds.block_w
        && ref_y > -bounds.block_h
        && ref_x < bounds.frame_w
        && ref_y < bounds.frame_h
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcStackGeometry {
    pub mi_row: usize,
    pub mi_col: usize,
    pub n4w: usize,
    pub n4h: usize,
    pub sb_samples: i32,
    pub frame_w: i32,
    pub frame_h: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpatialScanGeometry {
    pub mi_row: usize,
    pub mi_col: usize,
    pub n4w: usize,
    pub n4h: usize,
    pub mi_rows: usize,
    pub mi_cols: usize,
    pub sb_size4: usize,
}

const ADJACENT_SMVP_WEIGHT: u16 = 1;
const OTHER_SMVP_WEIGHT: u16 = 0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WeightedBv {
    pub(crate) mv: MotionVector,
    pub(crate) weight: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpatialIntrabcScan {
    pub(crate) candidates: SpatialBvStack,
    pub(crate) nearest_len: usize,
    /// § 7.12.2 `PruneCount` after the spatial scan: every duplicate-check
    /// comparison spends this budget, and once `MAX_PR_NUM` is spent later
    /// stages append without checking for duplicates.
    pub(crate) comparisons: u32,
}

/// Parse-time record of which neighbours the spatial scan visited, replayed
/// against resolved block vectors once the neighbours are decoded.
///
/// Each probe carries its grid position in `WeightedBv::mv` under the
/// `PROBE_SERIAL_SHIFT` encoding that `capture_spatial_intrabc_probes` applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpatialIntrabcProbes {
    probes: SpatialBvStack,
    nearest_len: usize,
}

impl SpatialIntrabcProbes {
    pub fn resolve(
        &self,
        lookup: impl Fn(usize, usize) -> Option<MotionVector>,
    ) -> SpatialIntrabcScan {
        let mut candidates = SpatialBvStack::new();
        let mut nearest_len = 0;
        let mut comparisons = 0u32;
        for (index, probe) in self.probes.iter().enumerate() {
            if index == self.nearest_len {
                nearest_len = candidates.len();
            }
            if candidates.len() >= MAX_REF_MV_STACK_SIZE {
                continue;
            }
            let Some(mv) = decode_probe_position(probe.mv).and_then(|(row, col)| lookup(row, col))
            else {
                continue;
            };
            merge_or_push_weighted(&mut candidates, mv, probe.weight, &mut comparisons);
        }
        if self.nearest_len == self.probes.len() {
            nearest_len = candidates.len();
        }
        SpatialIntrabcScan {
            candidates,
            nearest_len,
            comparisons,
        }
    }
}

const PROBE_SERIAL_SHIFT: u32 = 16;
const PROBE_COL_MASK: i32 = (1 << PROBE_SERIAL_SHIFT) - 1;

fn decode_probe_position(encoded: MotionVector) -> Option<(usize, usize)> {
    let row = usize::try_from(encoded.row).ok()?;
    let col = usize::try_from(encoded.col & PROBE_COL_MASK).ok()?;
    Some((row, col))
}

pub fn capture_spatial_intrabc_probes(
    geometry: SpatialScanGeometry,
    is_coded: impl Fn(usize, usize) -> bool,
    block_base_col: impl Fn(usize, usize) -> Option<usize>,
) -> SpatialIntrabcProbes {
    let is_coded = &is_coded;
    let serial = core::cell::Cell::new(0i32);
    let encoded = spatial_intrabc_scan_with_base_col(
        geometry,
        |row, col| {
            if !is_coded(row, col) {
                return None;
            }
            let tag = serial.get();
            serial.set(tag.wrapping_add(1));
            Some(MotionVector {
                row: i32::try_from(row).ok()?,
                col: i32::try_from(col)
                    .ok()
                    .filter(|&col| col <= PROBE_COL_MASK)?
                    | (tag << PROBE_SERIAL_SHIFT),
            })
        },
        is_coded,
        block_base_col,
    );
    SpatialIntrabcProbes {
        nearest_len: encoded.nearest_len,
        probes: encoded.candidates,
    }
}

pub(crate) fn spatial_intrabc_scan_with_base_col(
    geometry: SpatialScanGeometry,
    lookup: impl Fn(usize, usize) -> Option<MotionVector>,
    is_coded: impl Fn(usize, usize) -> bool,
    block_base_col: impl Fn(usize, usize) -> Option<usize>,
) -> SpatialIntrabcScan {
    let (row, col, bw4, bh4) = (geometry.mi_row, geometry.mi_col, geometry.n4w, geometry.n4h);
    let mut candidates = SpatialBvStack::new();
    let mut comparisons = 0u32;
    let push = |candidates: &mut SpatialBvStack,
                comparisons: &mut u32,
                r: usize,
                c: usize,
                weight: u16| {
        if r < geometry.mi_rows
            && c < geometry.mi_cols
            && let Some(mv) = lookup(r, c)
        {
            merge_or_push_weighted(candidates, mv, weight, comparisons);
        }
    };
    let sb_col = |raw: i32| -> Option<usize> {
        let aligned = i32::try_from((col >> 1) << 1).ok()?.checked_add(raw)?;
        usize::try_from(aligned)
            .ok()
            .filter(|&c| row > 0 && c < geometry.mi_cols)
    };
    let tile_col = |c: Option<usize>| c.filter(|&c| row > 0 && c < geometry.mi_cols);
    let [step8, step10, step12, step14] = if let Some(above_row) = row.checked_sub(1) {
        if geometry.sb_size4 != 0 && row.is_multiple_of(geometry.sb_size4) {
            [
                sb_col(i32::try_from(bw4.saturating_sub(2)).unwrap_or(i32::MAX)),
                (!matches!(bw4, 1 | 2)).then(|| sb_col(0)).flatten(),
                (bw4 <= MAX_SMVP_AXIS_MI)
                    .then(|| sb_col(i32::try_from(bw4.max(2)).unwrap_or(i32::MAX)))
                    .flatten(),
                sb_col(-2),
            ]
        } else {
            let has_tr = geometry.sb_size4 != 0
                && (col % geometry.sb_size4) + bw4 < geometry.sb_size4
                && col.checked_add(bw4).is_some_and(|tr| {
                    above_row < geometry.mi_rows && tr < geometry.mi_cols && is_coded(above_row, tr)
                });
            [
                tile_col(col.checked_add(bw4.saturating_sub(1))),
                (bw4 != 1).then(|| tile_col(Some(col))).flatten(),
                (bw4 <= MAX_SMVP_AXIS_MI && has_tr)
                    .then(|| tile_col(col.checked_add(bw4)))
                    .flatten(),
                tile_col(col.checked_sub(1)),
            ]
        }
    } else {
        [None; 4]
    };
    let push_above = |candidates: &mut SpatialBvStack, comparisons: &mut u32, c: Option<usize>| {
        if let (Some(above), Some(c)) = (row.checked_sub(1), c) {
            push(
                candidates,
                comparisons,
                above,
                c,
                if c < col {
                    OTHER_SMVP_WEIGHT
                } else {
                    ADJACENT_SMVP_WEIGHT
                },
            );
        }
    };
    if let (Some(lc), Some(r)) = (col.checked_sub(1), row.checked_add(bh4.saturating_sub(1))) {
        push(
            &mut candidates,
            &mut comparisons,
            r,
            lc,
            ADJACENT_SMVP_WEIGHT,
        );
    }
    push_above(&mut candidates, &mut comparisons, step8);
    if bh4 >= 2
        && let Some(lc) = col.checked_sub(1)
    {
        push(
            &mut candidates,
            &mut comparisons,
            row,
            lc,
            ADJACENT_SMVP_WEIGHT,
        );
    }
    push_above(&mut candidates, &mut comparisons, step10);
    if bh4 <= MAX_SMVP_AXIS_MI
        && let (Some(lc), Some(r)) = (col.checked_sub(1), row.checked_add(bh4))
    {
        push(
            &mut candidates,
            &mut comparisons,
            r,
            lc,
            ADJACENT_SMVP_WEIGHT,
        );
    }
    push_above(&mut candidates, &mut comparisons, step12);
    push_above(&mut candidates, &mut comparisons, step14);
    let nearest_len = candidates.len();
    let delta_col = -3 + if bw4 == 1 { (col & 1) as i32 } else { 0 };
    for mv_row in [
        row.checked_add(bh4.saturating_sub(1)),
        (bh4 > 1).then_some(row),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(other_col) = col.checked_sub(1)
            && let Some(mv_col) = i32::try_from(col)
                .ok()
                .and_then(|c| c.checked_add(delta_col))
                .and_then(|c| usize::try_from(c).ok())
            && mv_row < geometry.mi_rows
            && mv_col < geometry.mi_cols
            && let (Some(cand_base), Some(other_base)) = (
                block_base_col(mv_row, mv_col),
                block_base_col(mv_row, other_col),
            )
            && cand_base != other_base
        {
            push(
                &mut candidates,
                &mut comparisons,
                mv_row,
                mv_col,
                OTHER_SMVP_WEIGHT,
            );
        }
    }
    SpatialIntrabcScan {
        candidates,
        nearest_len,
        comparisons,
    }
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
        spatial.iter().copied(),
        spatial_comparisons,
        REF_MV_BANK_SIZE,
    )
    .as_slice()
    .to_vec()
}

struct IntrabcRefMvStack {
    entries: [MotionVector; REF_MV_BANK_SIZE],
    len: usize,
}

impl IntrabcRefMvStack {
    const fn new() -> Self {
        Self {
            entries: [MotionVector { row: 0, col: 0 }; REF_MV_BANK_SIZE],
            len: 0,
        }
    }

    fn push(&mut self, mv: MotionVector, max_count: usize) {
        if self.len < max_count {
            self.entries[self.len] = mv;
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[MotionVector] {
        &self.entries[..self.len]
    }

    const fn selected(&self, selection: IntrabcRefSelection) -> MotionVector {
        match selection.index() {
            0 => self.entries[0],
            1 => self.entries[1],
            2 => self.entries[2],
            _ => self.entries[3],
        }
    }
}

fn build_intrabc_ref_mv_stack(
    bank_candidates: &[MotionVector],
    geometry: IntrabcStackGeometry,
    enable_refmvbank: bool,
    spatial: impl IntoIterator<Item = MotionVector>,
    spatial_comparisons: u32,
    max_count: usize,
) -> IntrabcRefMvStack {
    let block_w = i32::try_from(geometry.n4w.saturating_mul(4)).unwrap_or(i32::MAX);
    let block_h = i32::try_from(geometry.n4h.saturating_mul(4)).unwrap_or(i32::MAX);
    let mi_row = i32::try_from(geometry.mi_row).unwrap_or(i32::MAX);
    let mi_col = i32::try_from(geometry.mi_col).unwrap_or(i32::MAX);

    let bounds = RmbCandBounds {
        mi_row,
        mi_col,
        block_w,
        block_h,
        frame_w: geometry.frame_w,
        frame_h: geometry.frame_h,
    };
    let mut stack = IntrabcRefMvStack::new();

    for cand in spatial {
        if stack.len >= max_count {
            break;
        }
        stack.push(cand, max_count);
    }

    let mut comparisons = spatial_comparisons;
    if enable_refmvbank {
        for &cand in bank_candidates {
            if stack.len >= max_count {
                break;
            }
            if check_rmb_cand(cand, stack.as_slice(), bounds, &mut comparisons) {
                stack.push(cand, max_count);
            }
        }
    }

    let sb = geometry.sb_samples;
    let w = block_w;
    let h = block_h;
    let defaults = [
        add_to_ref_bv(0, -sb),
        add_to_ref_bv(-sb - INTRABC_DELAY_PIXELS, 0),
        add_to_ref_bv(0, -h),
        add_to_ref_bv(-w, 0),
    ];
    for mv in defaults {
        if stack.len >= max_count {
            break;
        }
        stack.push(mv, max_count);
    }
    stack
}

const fn use_sort(drl_reorder: DrlReorder, nearest: usize) -> bool {
    match drl_reorder {
        DrlReorder::Disabled => false,
        DrlReorder::Constraint => nearest >= 4,
        DrlReorder::Always => true,
    }
}

pub(crate) fn sort_nearest_max_weight_to_slot0(candidates: &mut [WeightedBv]) {
    let Some((first, rest)) = candidates.split_first() else {
        return;
    };
    let mut max_weight = first.weight;
    let mut max_idx = 0usize;
    for (offset, entry) in rest.iter().enumerate() {
        if entry.weight > max_weight {
            max_weight = entry.weight;
            max_idx = offset + 1;
        }
    }
    if max_idx != 0 {
        candidates.swap(0, max_idx);
    }
}

pub fn select_intrabc_ref_mv_from_candidates(
    bank_candidates: &[MotionVector],
    geometry: IntrabcStackGeometry,
    spatial: &SpatialIntrabcScan,
    enable_refmvbank: bool,
    drl_reorder: DrlReorder,
    selection: IntrabcRefSelection,
) -> MotionVector {
    let mut ordered = spatial.candidates;
    let nearest_len = spatial.nearest_len.min(ordered.len());
    if use_sort(drl_reorder, nearest_len) && nearest_len > 1 {
        sort_nearest_max_weight_to_slot0(&mut ordered[..nearest_len]);
    }
    build_intrabc_ref_mv_stack(
        bank_candidates,
        geometry,
        enable_refmvbank,
        ordered.iter().map(|entry| entry.mv),
        spatial.comparisons,
        selection.max_count(),
    )
    .selected(selection)
}

const INTRABC_DELAY_PIXELS: i32 = 256;

const fn add_to_ref_bv(dx: i32, dy: i32) -> MotionVector {
    MotionVector {
        row: dy * 8,
        col: dx * 8,
    }
}

#[cfg(test)]
#[path = "intrabc_ref_mv_stack_tests.rs"]
mod tests;
