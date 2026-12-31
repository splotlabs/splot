// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-superblock leaf mode cache and stage gating for [`super::TrialCoder`].

use crate::encoder_syntax::{Block, LeafBlock, MotionVector};
use crate::fast_hash::FastMap;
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
    u64,
);

/// Per-superblock mode decision cache for leaf modes and `NEWMV` searches.
#[derive(Default)]
pub(crate) struct MdModeCache {
    entries: FastMap<Block, CachedLeafModes>,
    mvs: FastMap<MvCacheKey, MotionVector>,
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
        mvp_stack_hash: u64,
    ) -> Option<MotionVector> {
        let key = (
            ref_frame,
            leaf.row4(),
            leaf.col4(),
            leaf.block_size(),
            pred,
            seed0,
            mvp_stack_hash,
        );
        self.mvs.get(&key).copied()
    }

    pub(crate) fn record_mv(
        &mut self,
        ref_frame: usize,
        leaf: &LeafBlock,
        pred: MotionVector,
        seed0: Option<MotionVector>,
        mvp_stack_hash: u64,
        found: MotionVector,
    ) {
        let key = (
            ref_frame,
            leaf.row4(),
            leaf.col4(),
            leaf.block_size(),
            pred,
            seed0,
            mvp_stack_hash,
        );
        self.mvs.insert(key, found);
    }

    pub(crate) fn get(&self, leaf: &LeafBlock) -> Option<&[Option<LeafChoice>]> {
        let cached = self.entries.get(&leaf.block());
        cached.map(CachedLeafModes::as_slice)
    }

    pub(crate) fn record(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        winner: LeafChoice,
    ) {
        let mut cached = CachedLeafModes::default();
        cached.push(winner);
        if winner.inter_pred().is_some() {
            if let Some(&alt) = candidates
                .iter()
                .find(|c| c.inter_pred().is_none() && c.intrabc_modes().is_none())
            {
                cached.push(alt);
            }
            if let Some(&ibc) = candidates.iter().find(|c| c.intrabc_modes().is_some()) {
                cached.push(ibc);
            }
        } else if let Some(&inter) = candidates.iter().find(|c| c.inter_pred().is_some()) {
            cached.push(inter);
        } else if let Some(&alt) = candidates.iter().find(|&&c| c != winner) {
            cached.push(alt);
        }
        self.entries.insert(leaf.block(), cached);
    }
}

/// Compact FNV-1a hash of the active MVP stack (`global`, `near`) and precision
/// configuration for [`MdModeCache`] MV keying.
pub(crate) fn mvp_stack_hash(mvs: &crate::encoder_syntax::SingleMvs, prec_config: u64) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mix = |h: u64, w: u64| (h ^ w).wrapping_mul(PRIME);
    let mv = |h: u64, v: MotionVector| mix(mix(h, v.row as i64 as u64), v.col as i64 as u64);
    let mut h = mix(OFFSET, prec_config);
    h = mv(h, mvs.global);
    for &v in &mvs.near {
        h = mv(h, v);
    }
    h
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{IntraTileSyntax, SingleMvs};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::test_support::refs_for;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    #[test]
    fn mv_cache_key_distinguishes_mvp_stack_and_precision_config() {
        let params = EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags::default(),
        };
        let seq = build_encoder_sequence_header(&params).unwrap();
        let core = build_key_frame_header(
            &seq,
            90,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = refs_for(&seq);
        let syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        let leaf = syntax.leaf(syntax.superblock_root(0, 0)).unwrap();

        let pred = MotionVector { row: 8, col: 0 };
        let seed0 = Some(MotionVector { row: 8, col: 0 });
        let mvs_a = SingleMvs {
            global: MotionVector { row: 0, col: 0 },
            near: vec![
                MotionVector { row: 8, col: 0 },
                MotionVector { row: 16, col: 0 },
            ],
            new_bases: vec![pred],
            stack: Vec::new(),
        };
        let mvs_b = SingleMvs {
            near: vec![
                MotionVector { row: 8, col: 0 },
                MotionVector { row: -24, col: 8 },
            ],
            ..mvs_a.clone()
        };
        let hash_a = mvp_stack_hash(&mvs_a, 6);
        let hash_b = mvp_stack_hash(&mvs_b, 6);
        let hash_c = mvp_stack_hash(&mvs_a, 5);
        assert_ne!(hash_a, hash_b);
        assert_ne!(hash_a, hash_c);

        let mut cache = MdModeCache::default();
        let found_a = MotionVector { row: 12, col: 4 };
        cache.record_mv(0, &leaf, pred, seed0, hash_a, found_a);
        assert_eq!(cache.get_mv(0, &leaf, pred, seed0, hash_a), Some(found_a));
        assert_eq!(cache.get_mv(0, &leaf, pred, seed0, hash_b), None);
        assert_eq!(cache.get_mv(0, &leaf, pred, seed0, hash_c), None);
    }
}
