// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-superblock leaf mode cache and stage gating for [`super::TrialCoder`].

use std::collections::HashMap;

use crate::encoder_syntax::{LeafBlock, MotionVector};
use crate::preset::{Levels, PresetContext, PresetParams};
use crate::tile_writer::LeafChoice;

const MAX_CACHED: usize = 3;

/// Cached winning choices for a block from its first full leaf search.
#[derive(Clone, Copy, Default)]
pub(crate) struct CachedLeafModes {
    choices: [Option<LeafChoice>; MAX_CACHED],
    len: u8,
}

impl CachedLeafModes {
    fn push(&mut self, choice: LeafChoice) {
        let len = usize::from(self.len);
        if self.choices[..len].contains(&Some(choice)) || len >= MAX_CACHED {
            return;
        }
        self.choices[len] = Some(choice);
        self.len += 1;
    }

    pub(crate) fn as_slice(&self) -> &[Option<LeafChoice>] {
        &self.choices[..usize::from(self.len)]
    }
}

type MvCacheKey = (
    usize,
    usize,
    usize,
    usize,
    MotionVector,
    Option<MotionVector>,
);

type ModeCacheEntries = HashMap<(usize, usize, usize), Vec<(LeafBlock, CachedLeafModes)>>;

/// Per-superblock mode decision cache for leaf modes and `NEWMV` searches.
#[derive(Default)]
pub(crate) struct MdModeCache {
    entries: ModeCacheEntries,
    mvs: HashMap<MvCacheKey, MotionVector>,
}

impl MdModeCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.mvs.clear();
    }

    pub(crate) fn get_mv(
        &self,
        ref_frame: usize,
        leaf: &LeafBlock,
        pred: MotionVector,
        seed0: Option<MotionVector>,
    ) -> Option<MotionVector> {
        let key = (
            ref_frame,
            leaf.row4(),
            leaf.col4(),
            leaf.block_size(),
            pred,
            seed0,
        );
        self.mvs.get(&key).copied()
    }

    pub(crate) fn record_mv(
        &mut self,
        ref_frame: usize,
        leaf: &LeafBlock,
        pred: MotionVector,
        seed0: Option<MotionVector>,
        found: MotionVector,
    ) {
        let key = (
            ref_frame,
            leaf.row4(),
            leaf.col4(),
            leaf.block_size(),
            pred,
            seed0,
        );
        self.mvs.insert(key, found);
    }

    pub(crate) fn get(&self, leaf: &LeafBlock) -> Option<&[Option<LeafChoice>]> {
        let key = (leaf.row4(), leaf.col4(), leaf.block_size());
        self.entries.get(&key).and_then(|seen| {
            seen.iter()
                .find(|(block, _)| block.same_block(leaf))
                .map(|(_, cached)| cached.as_slice())
        })
    }

    pub(crate) fn record(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        winner: LeafChoice,
    ) {
        let key = (leaf.row4(), leaf.col4(), leaf.block_size());
        let mut cached = CachedLeafModes::default();
        cached.push(winner);
        if winner.inter.is_some() {
            if let Some(&alt) = candidates
                .iter()
                .find(|c| c.inter.is_none() && c.intrabc.is_none())
            {
                cached.push(alt);
            }
            if let Some(&ibc) = candidates.iter().find(|c| c.intrabc.is_some()) {
                cached.push(ibc);
            }
        } else if let Some(&inter) = candidates.iter().find(|c| c.inter.is_some()) {
            cached.push(inter);
        } else if let Some(&alt) = candidates.iter().find(|&&c| c != winner) {
            cached.push(alt);
        }
        let seen = self.entries.entry(key).or_default();
        match seen.iter_mut().find(|(block, _)| block.same_block(leaf)) {
            Some(entry) => entry.1 = cached,
            None => seen.push((*leaf, cached)),
        }
    }
}

/// Whether screen-content coding tools are enabled in `preset`.
pub(crate) const fn screen_tools_enabled(preset: &PresetParams) -> bool {
    preset.palette || preset.fsc || preset.idtx_intra || preset.intrabc
}

/// Whether coarse-to-fine staged mode decision is active for `preset` in `context`.
/// A row that gates intra in some frame kinds stages the decision in all of them.
pub(crate) fn staged_md_active(preset: &PresetParams, context: PresetContext) -> bool {
    preset.full_trials.at(context) == 0
        && (preset.tcq_type_trellis || preset.cctx)
        && (preset.none_breakout.at(context) > 0 || screen_tools_enabled(preset))
        && (screen_tools_enabled(preset)
            || preset.intra_gate != Levels::all(u8::MAX)
            || preset.chroma_fast.at(context)
            || preset.estimate_residual.at(context))
}

/// Effective MDS0 budgets for `preset` in `context`, clamping open `[255; 3]` on staged presets.
pub(crate) fn effective_mds0_budgets(preset: &PresetParams, context: PresetContext) -> [u8; 3] {
    let budgets = preset.mds0_budgets.at(context);
    if budgets == [u8::MAX; 3]
        && staged_md_active(preset, context)
        && (preset.tcq_type_trellis || preset.cctx || screen_tools_enabled(preset))
    {
        if preset.hme_ref_prune == 0 || preset.tx_partition_search.at(context) {
            [8, 3, 4]
        } else {
            [5, 2, 3]
        }
    } else {
        budgets
    }
}

/// Effective `newmv_ref_margin` (`(margin, is_explicit)`) for `preset` in `context`.
pub(crate) fn effective_newmv_ref_margin(
    preset: &PresetParams,
    context: PresetContext,
) -> (u8, bool) {
    let margin = preset.newmv_ref_margin.at(context);
    if margin == u8::MAX && staged_md_active(preset, context) && preset.hme_ref_prune > 0 {
        let clamped = if preset.tcq_type_trellis { 4 } else { 2 };
        (clamped, false)
    } else {
        (margin, true)
    }
}
