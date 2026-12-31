// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast mode decision (`fast_md = 1..=3`): SATD-and-rate leaf selection, and
//! single-pass direct coding from level 2 when combined with
//! `fast_partition >= 4`; there, only level 2 codes trials of the leaves of
//! camera content.

mod block_costs;
mod first_pass;
mod intra;
mod partition;
mod residual_model;
mod screen_tree;
mod staged;
mod tip_satd;
mod zero;

use block_costs::BlockCosts;
pub(crate) use first_pass::FirstPass;
use intra::{
    IntraRates, PLAIN_INTRA_MODES, best_chroma_mode, choose_intra_leaf, maybe_pick_screen_intra,
    score_intra_modes, try_intrabc_leaf, widen_intra_modes,
};
pub(crate) use partition::FastSplitMask;
use partition::{FastLevels, guide_levels, select_fast_levels};
pub(crate) use residual_model::kernel_gain_bounds;

use crate::mode_decision::estimate_search::EstimateResidualCoder;
use crate::mode_decision::{
    Guide, SearchedLeaves, ShapeParts, ShapeSearch, SharesShapes, codable, filter_satd,
    guided_partition, luma_prediction_satd, node_hash, replays, run_search, two_pass_partition,
    with_filter,
};
pub(crate) use screen_tree::ScreenTree;
pub(crate) use staged::choose_leaf_shortlist;
pub(crate) use tip_satd::{TIP_VECTORS, TipSatds, tip_satd};
#[cfg(test)]
pub(crate) use zero::EMPTY_BLOCKS;
pub(crate) use zero::FastZeroCache;

use std::ops::Range;
use std::sync::Arc;

use splot_recon::{BitDepth, InterpolationFilter, secondary_transform_layout};

use crate::coded_state::{IntraCells, intra_leaves};
use crate::encoder_syntax::{
    CompoundMode, CompoundModes, CompoundType, INTERP_FILTERS, IntraTileSyntax, Ist, LeafBlock,
    MotionVector, PartitionNode, SyntaxSnapshot, TransformBlock, TxPartition, TxType,
};
use crate::error::{Error, Result, coding};
use crate::fast_hash::FastMap;
use crate::headers::EncoderSegmentation;
use crate::hme::FrameMotion;
use crate::intra_frame::{
    DEADZONE_ROUNDING_Q8, SourceResidualCoder, codable_children, hide, kernel,
};
use crate::kernels::kernels;
use crate::loop_filter::{CodedTile, FrameDecisions};
use crate::motion_search::MotionSearch;
use crate::preset::{FrameKind, PresetContext, PresetParams};
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, block_rate, typed_rate};
use crate::rd::partition::{
    Candidates, PartitionMemo, PartitionSearch, SearchedLeaf, search_guided_with_memo,
};
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::coeffs::{eob, known_eob};
use crate::tile_writer::{
    InterMode, InterModes, InterPrediction, KeyFrameTileWriter, LeafChoice, PARTITIONS, Partition,
    PartitionTree, Rival, SuperblockDecision, TileWriterError, Walk, leaf_distortion, snap_mv,
};
use crate::trace::{LeafCandidate, ModeOutcome, ModeStage, PartitionOutcome, SearchTrace};

/// Shared per-frame inputs needed by [`choose_leaf`] and superblock walkers.
pub(crate) struct FastMdInputs<'a> {
    pub(crate) preset: &'a PresetParams,
    pub(crate) context: PresetContext,
    pub(crate) motion: Option<&'a MotionSearch>,
    pub(crate) open_loop: &'a [Option<Arc<FrameMotion>>],
    pub(crate) reference_intra: Option<&'a IntraCells>,
    pub(crate) level: u8,
    /// Whether every reference is more than one frame away, as for the base
    /// frame of a mini-GOP with more than one frame. That whole mini-GOP
    /// predicts from it, so the single pass also searches its second reference.
    pub(crate) far_references: bool,
}

impl<'a> FastMdInputs<'a> {
    /// The inputs of the first search with the preset `guide`.
    pub(crate) fn for_guide(&self, guide: &'a PresetParams) -> Self {
        Self {
            preset: guide,
            level: 1,
            ..*self
        }
    }
}

/// Resolves the superblock quantizer target and lambda from `sb_quant` and
/// `segments`, returning `(lambda, delta_q_target, block_qindex)`.
#[allow(clippy::too_many_arguments, reason = "borrows the state in parts")]
pub(crate) fn resolve_superblock_quant(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    superblock: (PartitionNode, usize),
    preset: &PresetParams,
    segmentation: Option<&EncoderSegmentation>,
    sb_quant: Option<(i16, i16)>,
    segment: Option<u8>,
    (qindex, bit_depth, lambda): (u32, BitDepth, Lambda),
    wavefront: bool,
) -> Result<(Lambda, Option<u32>, u32)> {
    if sb_quant.is_none() && segment.is_none() {
        coder.start_superblock(superblock, (qindex, lambda));
        return Ok((lambda, None, qindex));
    }
    let (offset, mut lambda_log2) = sb_quant.map_or((0, 0), |(o, l)| (o, i32::from(l)));
    let mut block_qindex = qindex;
    let mut target = None;
    if sb_quant.is_some() && syntax.codes_delta_q() {
        let mut want = qindex.saturating_add_signed(i32::from(offset));
        if wavefront {
            let step = 1 << preset.delta_q_res;
            let max_q = splot_recon::max_quantizer_index(bit_depth);
            want = want.clamp(1 + (qindex - 1) % step, max_q - (max_q - qindex) % step);
        }
        block_qindex = syntax
            .set_superblock_qindex(want)
            .map_err(coding("delta-q"))?;
        target = Some(block_qindex);
    }
    if let Some(segment) = segment {
        block_qindex = syntax
            .set_superblock_segment(segment)
            .map_err(coding("segment"))?;
        lambda_log2 += crate::segmentation::segment_lambda_log2(preset, segmentation, segment);
    }
    let applied = 2 * (block_qindex as i32 - qindex as i32);
    let clip_slack = (1 << preset.delta_q_res) + 1;
    let per_octave = crate::tpl::QINDEX_PER_IMPORTANCE_OCTAVE as i32;
    let lambda_log2 = lambda_log2.clamp(
        (applied - clip_slack) * 128 / per_octave,
        (applied + clip_slack) * 128 / per_octave,
    );
    let lambda = lambda.scaled(lambda_log2);
    coder.start_superblock(superblock, (block_qindex, lambda));
    Ok((lambda, target, block_qindex))
}

/// The row and column of a node in 4x4 units, its width and its height.
type NodeKey = (usize, usize, usize, usize);

/// The least cost that a first search completed at each node, by [`node_key`],
/// and for each shape there; a chroma tree has none.
#[derive(Default, Clone)]
pub(crate) struct ShapeCosts {
    costs: FastMap<(NodeKey, Option<Partition>), u128>,
    /// How much more than the best shape of its node a shape may cost, in
    /// percent.
    margin: u8,
}

impl ShapeCosts {
    pub(crate) fn new(margin: u8) -> Self {
        let costs = FastMap::default();
        Self { costs, margin }
    }

    pub(crate) fn clear(&mut self) {
        self.costs.clear();
    }

    /// Adds the costs of `other`.
    pub(crate) fn extend(&mut self, other: &Self) {
        for (&at, &cost) in &other.costs {
            self.lower(at, cost);
        }
    }

    fn lower(&mut self, at: (NodeKey, Option<Partition>), cost: u128) {
        let least = self.costs.entry(at).or_insert(cost);
        *least = cost.min(*least);
    }

    /// The most that a shape may cost beside one of cost `best`.
    fn most(&self, best: u128) -> u128 {
        best * (100 + u128::from(self.margin)) / 100
    }

    pub(crate) fn record(&mut self, node: PartitionNode, shape: Partition, cost: u128) {
        if let (false, Ok(key)) = (node.is_chroma_part(), node_key(node)) {
            self.lower((key, None), cost);
            self.lower((key, Some(shape)), cost);
        }
    }

    /// Whether the margin admits `shape` at `node`; a node that the first
    /// search has no cost for admits every shape.
    pub(crate) fn admits(&self, node: PartitionNode, shape: Partition) -> bool {
        let key = node_key(node).ok().filter(|_| !node.is_chroma_part());
        let cost = |shape| self.costs.get(&(key?, shape)).copied();
        cost(None).is_none_or(|best| cost(Some(shape)).is_some_and(|cost| cost <= self.most(best)))
    }
}

/// The coder of the search of preset `guide` in the superblock of `coder`.
pub(crate) fn guide_coder<'a>(
    coder: &SourceResidualCoder<'a>,
    guide: &'a PresetParams,
    lambda: Lambda,
) -> SourceResidualCoder<'a> {
    let (subsampling, qindex) = (coder.subsampling, coder.qindex);
    let mut first = SourceResidualCoder::new(subsampling, qindex, coder.bit_depth, guide, lambda);
    first.lossless = coder.lossless;
    first.importance = coder.importance;
    first.context = coder.context;
    first.opfl_refine_type = coder.opfl_refine_type;
    first.cancel = coder.cancel;
    first.workers.clone_from(&coder.workers);
    first
}

/// The costs of the search of preset `guide` in the superblock at `root`, which `told` gets
/// block by block; `syntax` keeps its state.
pub(crate) fn guide_costs<'a>(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'a>,
    lambda: Lambda,
    (inputs, guide): (&FastMdInputs<'_>, &'a PresetParams),
    (root, told): (PartitionNode, &Arc<Guide>),
) -> core::result::Result<ShapeCosts, TileWriterError> {
    let mut first_coder = guide_coder(coder, guide, lambda);
    let start = syntax.snapshot(root)?;
    let first = inputs.for_guide(guide);
    let mut costs = ShapeCosts::new(inputs.preset.guide_margin.at(inputs.context));
    staged_search(
        syntax,
        &mut first_coder,
        lambda,
        &first,
        (root, Some((&mut costs, told))),
    )?;
    syntax.restore(&start)?;
    Ok(costs)
}

/// The partition tree of the superblock at `root`, searched at `inputs.level`
/// (when single-pass direct coding is inactive).
pub(crate) fn search_superblock(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    root: PartitionNode,
) -> core::result::Result<PartitionTree, TileWriterError> {
    if let (Some(workers), Some(_)) = (&coder.workers, &coder.intrabc) {
        workers.share_sources(syntax)?;
    }
    if inputs.level == 0 {
        if coder.guide.is_some() && !syntax.leaf_segment_forces_globalmv() {
            return guided_partition(
                syntax,
                coder,
                (inputs.preset, lambda),
                inputs.motion,
                (root, inputs.reference_intra),
                (None, None, Some(inputs)),
            );
        }
        return two_pass_partition(
            syntax,
            coder,
            (inputs.preset, lambda),
            (inputs.motion, inputs.open_loop),
            (root, inputs.reference_intra),
        );
    }
    if syntax.leaf_segment_forces_globalmv() {
        return crate::segmentation::forced_globalmv_tree(syntax, root, inputs.preset);
    }
    staged_search(syntax, coder, lambda, inputs, (root, None))
}

/// The partition tree of the superblock at `root` from quick trials of each
/// block, which also go to `costs`.
fn staged_search(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    (root, costs): (PartitionNode, Option<(&mut ShapeCosts, &Arc<Guide>)>),
) -> core::result::Result<PartitionTree, TileWriterError> {
    let mut first_pass = coder.first_pass.take();
    let levels = guide_levels(
        &mut first_pass,
        syntax,
        coder,
        (inputs.motion, inputs.open_loop),
        root.dimensions()
            .ok()
            .map(|(w, _)| (root.col4() * 4, root.row4() * 4, w)),
        lambda,
        (inputs.preset, inputs.context),
    )?;
    if let Some(types) = &mut coder.types {
        types.clear()?;
    }
    let mut memo = PartitionMemo::default();
    let (costs, told) = costs.unzip();
    let limits = (
        told.map_or_else(Arc::default, Arc::clone),
        costs.as_ref().map(|costs| costs.margin),
    );
    let mut trial = FastPartitionCoder::new(syntax, coder, (inputs, lambda), costs);
    let mut parts = trial.parts();
    let helped = parts.share_search(inputs.preset, (lambda, levels.as_ref()), limits);
    let (preset, levels) = (inputs.preset, levels.as_ref());
    let search = search_guided_with_memo(
        &mut trial as &mut dyn SharesShapes<'_>,
        root,
        preset,
        lambda,
        levels,
        &mut memo,
    );
    let result = run_search(helped.as_ref(), search);
    trial.parts().end_tasks();
    coder.first_pass = first_pass;
    Ok(result?.0)
}

/// Parameters shared across superblocks of one tile in [`code_tile_single_pass`].
pub(crate) struct SinglePassTile<'a> {
    pub(crate) writer: KeyFrameTileWriter,
    pub(crate) coder: SourceResidualCoder<'a>,
    pub(crate) inputs: &'a FastMdInputs<'a>,
    pub(crate) base_lambda: Lambda,
    pub(crate) qindex: u32,
    pub(crate) bit_depth: BitDepth,
    pub(crate) sb: usize,
    pub(crate) sb_cols: usize,
    pub(crate) superblocks: usize,
    pub(crate) sb_quant: &'a [(i16, i16)],
    pub(crate) segments: &'a [u8],
    pub(crate) segmentation: Option<&'a EncoderSegmentation>,
    pub(crate) may_replay: bool,
    pub(crate) publishes: bool,
    pub(crate) intra: &'a std::sync::Mutex<Vec<(usize, usize, usize, usize)>>,
    pub(crate) cancel: &'a crate::cancel::CancelToken,
    pub(crate) progress: &'a crate::progress::Progress,
    pub(crate) trace: Option<&'a crate::trace::FrameCollector>,
}

/// Codes a complete tile in a single pass with `fast_md >= 2 && fast_partition >= 4`,
/// eliminating `TrialCoder` and (when `!may_replay`) `FrameDecisions` replay
/// recording.
pub(crate) fn code_tile_single_pass(tile: SinglePassTile<'_>) -> Result<CodedTile> {
    let SinglePassTile {
        mut writer,
        mut coder,
        inputs,
        base_lambda,
        qindex,
        bit_depth,
        sb,
        sb_cols,
        superblocks,
        sb_quant,
        segments,
        segmentation,
        may_replay,
        publishes,
        intra,
        cancel,
        progress,
        trace,
    } = tile;
    coder
        .fast_zero_cache
        .set_screen(inputs.preset.palette || inputs.preset.fsc);
    let mut decisions = if may_replay {
        FrameDecisions::default()
    } else {
        FrameDecisions::without_replay()
    };
    let mut blocks = Vec::with_capacity(8);
    let mut intra_out = Vec::new();
    let mut luma_partitions = FastMap::default();
    let mut first_pass = None;
    let depth = u32::from(bit_depth.bits()) - 8;

    while let Some(root) = writer.next_superblock_root() {
        cancel.check()?;
        let index = root.row4() / (sb / 4) * sb_cols + root.col4() / (sb / 4);
        let segment = segments.get(index).copied();
        let sb_q = sb_quant.get(index).copied();
        let (lambda, target, block_qindex) = resolve_superblock_quant(
            writer.syntax_mut(),
            &mut coder,
            (root, sb),
            inputs.preset,
            segmentation,
            sb_q,
            segment,
            (qindex, bit_depth, base_lambda),
            false,
        )?;
        let sb_trace =
            trace.and_then(|t| t.superblock(writer.tile(), root, (block_qindex, lambda, segment)));

        if writer.syntax().leaf_segment_forces_globalmv() {
            let tree = writer
                .search_superblock(|syntax, r| {
                    crate::segmentation::forced_globalmv_tree(syntax, r, inputs.preset)
                })
                .map_err(coding("superblock search"))?;
            if let (Some(t), Some(mut searched)) = (trace, sb_trace) {
                searched.committed(writer.syntax(), root, &tree);
                t.collect(index, searched);
            }
            if publishes {
                intra_leaves(writer.syntax(), root, &tree, &mut intra_out)
                    .map_err(coding("intra cells"))?;
            }
            decisions
                .write_superblock(
                    &mut writer,
                    (
                        SuperblockDecision {
                            tree,
                            segment,
                            bru_mode: None,
                        },
                        target,
                        None,
                    ),
                    &mut coder,
                )
                .map_err(coding("superblock"))?;
            progress.superblock(superblocks);
            continue;
        }

        let rect = root
            .dimensions()
            .ok()
            .map(|(w, _)| (root.col4() * 4, root.row4() * 4, w));
        let camera = FirstPass::serves(inputs.preset, coder.lossless);
        let presets = (inputs.preset, inputs.context);
        let syntax = writer.syntax_mut();
        let tree = ScreenTree::search(
            &mut first_pass,
            syntax,
            &coder,
            presets,
            root,
            inputs.motion,
        )
        .map_err(coding("first partition pass"))?;
        let levels = if let Some(tree) = tree {
            FastLevels::Tree(tree)
        } else if let Some(rect) = rect.filter(|_| camera) {
            FastLevels::Mask(Box::new(
                first_pass
                    .get_or_insert_with(|| FirstPass::new(bit_depth))
                    .split_mask(writer.syntax_mut(), lambda, inputs.motion, rect, presets)
                    .map_err(coding("first partition pass"))?,
            ))
        } else {
            select_fast_levels(
                inputs.level,
                inputs.motion.map(|_| inputs.open_loop),
                (&writer.syntax().samples, coder.intrabc),
                rect,
                (lambda, depth),
                (inputs.preset, inputs.context),
            )
            .map_err(coding("first partition pass"))?
        };
        luma_partitions.clear();
        coder.trace = sb_trace;
        let tree = writer
            .write_fast_superblock(|walk, root| {
                if walk.syntax.sdp_roots(root).is_none() {
                    walk.write_lr_units(root)?;
                }
                let mut state = SinglePassWalk {
                    coder: &mut coder,
                    inputs,
                    lambda,
                    levels: &levels,
                    blocks: &mut blocks,
                    decisions: &mut decisions,
                    luma_partitions: &mut luma_partitions,
                    intra_leaves: publishes.then_some(&mut intra_out),
                    record: may_replay,
                };
                write_fast_node(walk, &mut state, root, false)
            })
            .map_err(coding("superblock"))?;
        let sb_trace = coder.trace.take();

        if let Some(tree) = tree {
            if let (Some(t), Some(mut searched)) = (trace, sb_trace) {
                searched.committed(writer.syntax(), root, &tree);
                t.collect(index, searched);
            }
            if may_replay {
                decisions.push_superblock((
                    SuperblockDecision {
                        tree,
                        segment,
                        bru_mode: None,
                    },
                    target,
                ));
            }
        } else if let (Some(t), Some(searched)) = (trace, sb_trace) {
            t.collect(index, searched);
        }
        progress.superblock(superblocks);
    }

    if publishes && !intra_out.is_empty() {
        intra
            .lock()
            .map_err(|_| Error::Unsupported {
                what: "intra cells of a search that panicked",
            })?
            .extend(intra_out);
    }
    CodedTile::finish(writer, decisions).map_err(coding("tile finish"))
}

struct SinglePassWalk<'a, 'b> {
    coder: &'a mut SourceResidualCoder<'b>,
    inputs: &'a FastMdInputs<'a>,
    lambda: Lambda,
    levels: &'a FastLevels,
    blocks: &'a mut Vec<TransformBlock>,
    decisions: &'a mut FrameDecisions,
    luma_partitions: &'a mut FastMap<NodeKey, Partition>,
    intra_leaves: Option<&'a mut Vec<(usize, usize, usize, usize)>>,
    record: bool,
}

fn write_fast_node(
    walk: &mut Walk<'_>,
    state: &mut SinglePassWalk<'_, '_>,
    node: PartitionNode,
    is_chroma_sdp: bool,
) -> crate::tile_writer::Result<Option<PartitionTree>> {
    if !walk.syntax.in_frame(node) {
        return Ok(state.record.then_some(PartitionTree::Leaf(LeafChoice::DC)));
    }
    if let Some((luma_root, chroma_root)) = walk.syntax.sdp_roots(node) {
        let superblock = node.dimensions()?.0 == walk.syntax.superblock_size4() * 4;
        if superblock {
            walk.write_lr_units(luma_root)?;
        }
        let luma = write_fast_node(walk, state, luma_root, false)?;
        if superblock {
            walk.write_lr_units(chroma_root)?;
        }
        let chroma = write_fast_node(walk, state, chroma_root, true)?;
        return Ok(match (luma, chroma) {
            (Some(l), Some(c)) => Some(PartitionTree::Sdp {
                luma: Box::new(l),
                chroma: Box::new(c),
            }),
            _ => None,
        });
    }

    let chroma_merge = if is_chroma_sdp && state.inputs.preset.sdp_chroma_search == 0 {
        state.luma_partitions.get(&node_key(node)?).copied()
    } else {
        None
    };
    let options = walk.syntax.partition_options(node)?;
    let mut partition = pick_fast_partition(
        walk.syntax,
        node,
        options,
        state.inputs.preset,
        state.inputs.context,
        state.levels,
        chroma_merge,
    )?;
    if walk.syntax.inter_frame()
        && !is_chroma_sdp
        && partition != Partition::None
        && (state.inputs.preset.palette || state.inputs.preset.fsc)
        && let Ok((nw, nh)) = node.dimensions()
        && nw == nh
        && nw <= 64
        && (u32::from(state.inputs.preset.min_block_log2.at(state.inputs.context))
            ..=u32::from(state.inputs.preset.max_block_log2))
            .contains(&nw.ilog2())
        && options.allows(Partition::None)
        && codable_children(walk.syntax, node, Partition::None)?.is_some()
        && state
            .inputs
            .motion
            .is_some_and(|m| m.zero_sad((node.col4() * 4, node.row4() * 4, nw, nh)) == Some(0))
    {
        partition = Partition::None;
    }
    if !is_chroma_sdp && state.inputs.preset.sdp_chroma_search == 0 && !walk.syntax.inter_frame() {
        state.luma_partitions.insert(node_key(node)?, partition);
    }
    walk.write_partition_with_options(node, options, partition)?;
    if partition != Partition::None && walk.syntax.codes_region_type(node, partition)? {
        walk.syntax
            .write_region_type(node, partition, false, walk.sink.as_dyn())?;
    }

    if partition == Partition::None {
        let leaf = walk.syntax.leaf(node)?;
        let is_screen =
            state.inputs.preset.palette || state.inputs.preset.fsc || state.coder.intrabc.is_some();
        let tries = is_screen || state.inputs.level == 2 && walk.syntax.inter_frame();
        let mut trials = Vec::new();
        let mut choice = choose_leaf_candidates(
            walk.syntax,
            state.coder,
            state.lambda,
            state.inputs,
            &leaf,
            (tries && !is_chroma_sdp).then_some(&mut trials),
        )?;
        if trials.len() >= 2 {
            choice = pick_tried_leaf(walk.syntax, state, node, &leaf, &trials, choice)?;
        }
        let (lw, lh) = leaf.dimensions()?;
        if !is_chroma_sdp
            && choice.inter_pred().is_none()
            && let Some(out) = state.intra_leaves.as_deref_mut()
        {
            out.push((leaf.col4() * 4, leaf.row4() * 4, lw, lh));
        }
        crate::tile_writer::ResidualCoder::start_leaf(state.coder, &leaf)?;
        let tree = if state.record {
            let mut recording = state.decisions.recorder(state.coder);
            walk.write_leaf(&leaf, choice, &mut recording, 0..3)?;
            Some(PartitionTree::Leaf(choice))
        } else {
            state.decisions.record_leaf(&choice);
            walk.write_leaf_into(&leaf, choice, state.coder, 0..3, state.blocks)?;
            None
        };
        state.coder.set_quantizer(state.coder.qindex, state.lambda);
        return Ok(tree);
    }

    let calls = walk.syntax.children(node, partition)?;
    if state.record {
        let mut children = Vec::with_capacity(calls.len());
        for call in calls {
            if let Some(child) = write_fast_node(walk, state, call, is_chroma_sdp)? {
                children.push(child);
            }
        }
        return Ok(Some(PartitionTree::Split {
            kind: partition,
            children,
        }));
    }
    for call in calls {
        write_fast_node(walk, state, call, is_chroma_sdp)?;
    }
    Ok(None)
}

fn node_key(node: PartitionNode) -> crate::tile_writer::Result<NodeKey> {
    let (w, h) = node.dimensions()?;
    Ok((node.row4(), node.col4(), w, h))
}

/// The part of the lambda that prices the screen candidates of an intra frame
/// and its first pass. The inter frames after it copy its samples with their
/// loss. At 9 frames, 12, 25 and 50 save bits on text, credits and scrolled
/// pages; 100 loses 4% on a fast scroll. In the first pass, 50 and 100 save no
/// bits on credits.
const INTRA_SCREEN_LAMBDA_PCT: u16 = 25;

/// Inter candidates of a camera leaf that get a real trial. On the leaves of
/// eight clips the best estimate costs 4.2% more than the best of six trials.
const TRIALS: usize = 3;
/// Least estimated cost of the residual of a camera leaf with trials, in 1/256
/// bit per sample. The leaves below it hold 60% of the trials and a third of
/// the gain.
const TRIAL_FLOOR_Q8: u64 = 75;

/// The candidate of `cands` with the least cost of a real trial.
#[inline(never)]
fn pick_tried_leaf(
    syntax: &mut IntraTileSyntax,
    state: &mut SinglePassWalk<'_, '_>,
    node: PartitionNode,
    leaf: &LeafBlock,
    cands: &[LeafChoice],
    fallback: LeafChoice,
) -> crate::tile_writer::Result<LeafChoice> {
    let start = syntax.snapshot(node)?;
    let prev_cand = state.coder.candidate;
    let prev_scalar = state.coder.scalar;
    state.coder.candidate = true;
    state.coder.scalar = true;
    let mut best_rd: Option<(u128, LeafChoice)> = None;
    let traced = state.coder.trace.as_ref().map_or(0, SearchTrace::len);
    let mut recorded = 0usize;
    let mut best_trial = None;
    let lambda = if syntax.inter_frame() {
        state.lambda
    } else {
        state.lambda.with_scale_pct(INTRA_SCREEN_LAMBDA_PCT)
    };
    for (idx, &cand) in cands.iter().enumerate() {
        if idx > 0 {
            syntax.restore(&start)?;
        }
        let mut sink = RateSink::adapting();
        let mut trial = Walk::trial(syntax, &mut sink);
        if let Some(blocks) = codable(trial.write_leaf(leaf, cand, state.coder, 0..3))? {
            let distortion = leaf_distortion(syntax, &blocks)?;
            let rd = RdCost {
                distortion,
                rate: sink.bits,
            };
            let cost = rd.cost(lambda);
            if let Some(trace) = &mut state.coder.trace {
                trace.mode_trial(leaf, cand, (0..3, ModeStage::Deadzone), (rd, lambda));
            }
            if best_rd.is_none_or(|(b, _)| cost < b) {
                best_rd = Some((cost, cand));
                best_trial = Some(recorded);
            }
            recorded += 1;
        }
    }
    if let Some(trace) = &mut state.coder.trace {
        trace.settle(
            traced,
            best_trial,
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
    state.coder.candidate = prev_cand;
    state.coder.scalar = prev_scalar;
    syntax.restore(&start)?;
    Ok(best_rd.map_or(fallback, |(_, best_c)| best_c))
}

/// Picks the open-loop partition at `node` under `fast_partition >= 4`.
fn pick_fast_partition(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    options: crate::encoder_syntax::PartitionOptions,
    preset: &PresetParams,
    context: PresetContext,
    levels: &FastLevels,
    chroma_merge: Option<Partition>,
) -> crate::tile_writer::Result<Partition> {
    if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
        return Ok(implied);
    }
    let min_log2 = u32::from(preset.min_block_log2.at(context));
    let max_log2 = u32::from(preset.max_block_log2);
    let (nw, nh) = node.dimensions()?;
    let (w, h) = (nw.ilog2(), nh.ilog2());
    if w.max(h) <= min_log2 && options.allows(Partition::None) {
        return Ok(Partition::None);
    }
    if let FastLevels::Tree(tree) = levels {
        let wanted = chroma_merge.unwrap_or_else(|| tree.partition(node));
        for partition in [wanted, Partition::None] {
            if options.allows(partition) && codable_children(syntax, node, partition)?.is_some() {
                return Ok(partition);
            }
        }
    }

    let check_partition = |p: Partition| -> crate::tile_writer::Result<Option<(bool, bool)>> {
        if !options.allows(p) || !chroma_merge.is_none_or(|m| p == Partition::None || p == m) {
            return Ok(None);
        }
        if p == Partition::None {
            return Ok(codable_children(syntax, node, p)?.map(|_| (w.max(h) <= max_log2, true)));
        }
        let mut fits_min = true;
        let mut all_floor = true;
        let origin = (node.col4() * 4, node.row4() * 4);
        let bounds = levels.wants_split(origin, (w, h));
        for child in syntax.children(node, p)? {
            if syntax.in_frame(child) {
                let leaf = syntax.leaf(child)?;
                if !syntax.intra_allowed(&leaf) && !syntax.inter_allowed(&leaf) {
                    return Ok(None);
                }
                let (cw, ch) = child.dimensions()?;
                let (cwl, chl) = (cw.ilog2(), ch.ilog2());
                if cwl.min(chl) < min_log2 {
                    fits_min = false;
                }
                if bounds
                    && all_floor
                    && !levels.allows_child((child.col4() * 4, child.row4() * 4), (cwl, chl))
                {
                    all_floor = false;
                }
            }
        }
        Ok(Some((fits_min, bounds && all_floor)))
    };

    if w != h {
        let origin = (node.col4() * 4, node.row4() * 4);
        let halves_long = if w > h {
            Partition::Vert
        } else {
            Partition::Horz
        };
        let order = if levels.keeps_half(origin, (w, h)) {
            [Partition::None, halves_long]
        } else {
            [halves_long, Partition::None]
        };
        for partition in order {
            if let Some((true, _)) = check_partition(partition)? {
                return Ok(partition);
            }
        }
    } else {
        if let Some((true, _)) = check_partition(Partition::None)? {
            if let Some(preferred) =
                levels.preferred_split((node.col4() * 4, node.row4() * 4), (w, h))
            {
                let order = match preferred {
                    Partition::Horz => [Partition::Horz, Partition::Split, Partition::Vert],
                    Partition::Vert => [Partition::Vert, Partition::Split, Partition::Horz],
                    _ => [Partition::Split, Partition::Horz, Partition::Vert],
                };
                for p in order {
                    if let Some((fits_min, all_floor)) = check_partition(p)?
                        && fits_min
                    {
                        return Ok(if all_floor { p } else { Partition::None });
                    }
                }
            }
            return Ok(Partition::None);
        }
        for p in [Partition::Split, Partition::Horz, Partition::Vert] {
            if let Some((true, _)) = check_partition(p)? {
                return Ok(p);
            }
        }
    }

    let mut first_allowed = None;
    for partition in PARTITIONS {
        let Some((fits_min, _)) = check_partition(partition)? else {
            continue;
        };
        first_allowed.get_or_insert(partition);
        if fits_min {
            return Ok(partition);
        }
    }
    first_allowed.ok_or(TileWriterError::Shape("no valid partition"))
}

/// Picks the winning [`LeafChoice`] for `leaf` without running transform/quantize/entropy trials.
#[inline(never)]
pub(crate) fn choose_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
) -> crate::tile_writer::Result<LeafChoice> {
    choose_leaf_candidates(syntax, coder, lambda, inputs, leaf, None)
}

fn choose_leaf_candidates(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    trials: Option<&mut Vec<LeafChoice>>,
) -> crate::tile_writer::Result<LeafChoice> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let inter_ok = syntax.inter_frame()
        && syntax.inter_allowed(leaf)
        && (inputs.preset.large_inter || w.max(h) <= 64);

    if inter_ok && let Some(motion) = inputs.motion {
        return choose_inter_leaf(syntax, coder, lambda, inputs, leaf, rect, motion, trials);
    }

    choose_intra_leaf(syntax, coder, lambda, inputs, leaf, trials)
}

/// An inter candidate of the single pass: its cost and SATD, its mode bits
/// without vectors, and its choice.
type FastInterCandidate = (u64, u64, u32, LeafChoice);

/// Fast inter leaf selection by SATD and mode bits: skip mode, single
/// references, TIP, compounds, optical flow and the best type of the best
/// compound, the interpolation filter of the best candidate, and intra modes.
/// Only an exact match ends it early: exits at a small SATD per sample cost
/// more rate than the time they save buys elsewhere. `trials` takes the
/// candidates that a real trial may put first.
/// Screen content takes neither the second skip-mode index nor compounds: at
/// preset 10 they cost it 0.6% and 0.4%.
/// A block with compounds can always code references 0 and 1, and each list of
/// a near or global compound has the vectors of its reference alone.
#[allow(clippy::too_many_arguments, reason = "borrows the state in parts")]
#[inline(never)]
fn choose_inter_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    motion: &MotionSearch,
    mut trials: Option<&mut Vec<LeafChoice>>,
) -> crate::tile_writer::Result<LeafChoice> {
    let traced = coder.trace.as_ref().map_or(0, SearchTrace::len);
    let choice = choose_inter_leaf_inner(
        syntax,
        coder,
        lambda,
        inputs,
        leaf,
        rect,
        motion,
        trials.as_deref_mut(),
    )?;
    if let Some(trace) = &mut coder.trace {
        settle_inter_leaf(trace, traced, trials.as_deref().map(Vec::as_slice), choice);
    }
    Ok(choice)
}

/// Settles the estimated trials of one inter leaf: the candidates that go to
/// real trials advance, or else `winner` is selected.
#[cold]
#[inline(never)]
fn settle_inter_leaf(
    trace: &mut SearchTrace,
    traced: usize,
    trials: Option<&[LeafChoice]>,
    winner: LeafChoice,
) {
    if let Some(cands) = trials.filter(|c| c.len() >= 2) {
        let winners: Vec<LeafCandidate> = cands.iter().map(|&cand| cand.into()).collect();
        trace.settle_unsettled(
            traced,
            &winners,
            (ModeOutcome::Advanced, ModeOutcome::Pruned),
        );
    } else {
        trace.settle_unsettled(
            traced,
            &[winner.into()],
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
}

#[expect(clippy::too_many_arguments, reason = "borrows the state in parts")]
fn choose_inter_leaf_inner(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    motion: &MotionSearch,
    mut trials: Option<&mut Vec<LeafChoice>>,
) -> crate::tile_writer::Result<LeafChoice> {
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let (_, _, w, h) = rect;
    let rate_scale = crate::kernels::satd_tile(w, h);
    let area = (w * h) as u64;
    let size = (w.ilog2(), h.ilog2());

    let is_base = inputs.context.frame == FrameKind::Base;
    let mut best: Option<FastInterCandidate> = None;
    let mut ranked = [None; TRIALS];
    let ranks = trials.is_some() && !screen_tools;
    let mut consider = |best: &mut Option<FastInterCandidate>,
                        trace: Option<&mut SearchTrace>,
                        dist: u64,
                        bits_whole: u32,
                        extra_sad: u64,
                        choice: LeafChoice| {
        let rate_sad = rate_scale * (motion.bits_cost(Bits::whole(bits_whole)) + extra_sad);
        let cost = dist.saturating_add(rate_sad);
        if let Some(trace) = trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            trace_estimated(trace, leaf, scale, 0..1, choice, (dist, rate_sad));
        }
        if best.is_none_or(|(b_cost, ..)| cost < b_cost) {
            *best = Some((cost, dist, bits_whole, choice));
        }
        if ranks {
            rank_trial(&mut ranked, (cost, dist, choice));
        }
        cost
    };

    let mut costs = BlockCosts::new(motion, rect);
    if screen_tools && syntax.skip_mode_allowed(leaf) {
        let pred = InterPrediction::SkipMode { drl: 0 };
        if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
            && let Some(refs) = syntax.skip_mode_refs(leaf)
        {
            let lists = [(refs.0, mvs[0]), (refs.1, mvs[1])];
            let score = costs.average_satd(syntax, lists)?;
            let choice = LeafChoice::inter(pred);
            consider(&mut best, coder.trace.as_mut(), score, 2, 0, choice);
            if score == 0 {
                return Ok(choice);
            }
        }
    }

    let ref_count = syntax.reference_count();
    let bru_ref = syntax.bru_ref();
    let ref0_mvs = if ref_count > 0 && bru_ref != Some(0) {
        Some(syntax.single_mvs(leaf, 0)?)
    } else {
        None
    };

    let has_future = syntax.ref_backward_mask() != 0;
    let mut searched = [None; 2];
    let mut new_ref0 = None;
    let mut best_sad = u64::MAX;
    if let Some(mvs) = ref0_mvs.as_ref() {
        let near_cap = 2;
        for (drl, &mv) in mvs.near.iter().take(near_cap).enumerate() {
            let modes = single_inter_modes(0, InterMode::Near, drl, MotionVector::default());
            let cand_sad = costs.sad(syntax, (0, mv))?;
            if drl > 0 && best_sad != u64::MAX && cand_sad > best_sad {
                continue;
            }
            let bits = 3 + drl as u32;
            let score = costs.satd(syntax, (0, mv))?;
            if drl == 0 && score == 0 {
                let choice = LeafChoice::inter(InterPrediction::Single(modes));
                if let Some(trace) = &mut coder.trace {
                    let scale = (lambda, rate_scale * motion.sad_lambda_q8());
                    let rate_sad = rate_scale * motion.bits_cost(Bits::whole(3));
                    trace_estimated(trace, leaf, scale, 0..1, choice, (0, rate_sad));
                }
                return Ok(choice);
            }
            let prev_best_cost = best.map_or(u64::MAX, |(c, ..)| c);
            consider(
                &mut best,
                coder.trace.as_mut(),
                score,
                bits,
                0,
                LeafChoice::inter(InterPrediction::Single(modes)),
            );
            if (drl == 0 || best.is_some_and(|(c, ..)| c < prev_best_cost)) && cand_sad != u64::MAX
            {
                best_sad = cand_sad;
            }
        }
        if !screen_tools && syntax.skip_mode_allowed(leaf) {
            for drl in 0..syntax.drl_count().min(2) {
                let pred = InterPrediction::SkipMode { drl };
                if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
                    && let Some(refs) = syntax.skip_mode_refs(leaf)
                {
                    let s0 = costs.sad(syntax, (refs.0, mvs[0]))?;
                    let s1 = costs.sad(syntax, (refs.1, mvs[1]))?;
                    let sad_cap = if best_sad != u64::MAX {
                        best_sad.saturating_add(best_sad >> 2)
                    } else {
                        best.map_or(u64::MAX, |(_, d, ..)| d.saturating_add(d >> 1))
                    };
                    if s0.min(s1) <= sad_cap {
                        let lists = [(refs.0, mvs[0]), (refs.1, mvs[1])];
                        let satd = costs.average_satd(syntax, lists)?;
                        let choice = LeafChoice::inter(pred);
                        consider(
                            &mut best,
                            coder.trace.as_mut(),
                            satd,
                            2 + drl as u32,
                            0,
                            choice,
                        );
                    }
                }
            }
        }
        if !mvs.near.iter().take(near_cap).any(|&n| n == mvs.global) {
            let mut g_sad = u64::MAX;
            let pass_sad = best.is_none_or(|(_, d, ..)| {
                costs.sad(syntax, (0, mvs.global)).is_ok_and(|sad| {
                    g_sad = sad;
                    let cap = if best_sad != u64::MAX { best_sad } else { d };
                    sad <= cap.saturating_add(if is_base { cap >> 4 } else { 0 })
                })
            });
            if pass_sad {
                let global_modes =
                    single_inter_modes(0, InterMode::Global, 0, MotionVector::default());
                let score = costs.satd(syntax, (0, mvs.global))?;
                let prev_best_cost = best.map_or(u64::MAX, |(c, ..)| c);
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    score,
                    4,
                    0,
                    LeafChoice::inter(InterPrediction::Single(global_modes)),
                );
                if best.is_some_and(|(c, ..)| c < prev_best_cost) && g_sad != u64::MAX {
                    best_sad = g_sad;
                }
            }
        }

        let mut seeds = [MotionVector::default(); 8];
        let mut seed_len = 0usize;
        for &mv in mvs.near.iter().chain(&mvs.stack) {
            if !seeds[..seed_len].contains(&mv) && seed_len < seeds.len() {
                seeds[seed_len] = mv;
                seed_len += 1;
            }
        }
        let base = mvs.new_bases.first().copied().unwrap_or_default();
        if let Some((_, 0, _, choice)) = best {
            return Ok(choice);
        }
        let cutoff = if best_sad != u64::MAX {
            best_sad.saturating_add(best_sad >> 3)
        } else {
            best.map_or(u64::MAX, |(b_cost, ..)| b_cost)
        };
        let (found, found_sad) =
            motion.search_fast_sad_cost(syntax, 0, rect, &seeds[..seed_len], base, cutoff)?;
        let snapped = snap_mv(found, base, syntax.mv_step());
        let dup_zero = snapped == mvs.global || mvs.near.first().is_some_and(|&n| snapped == n);
        let mut mvd_sad = motion.rate(snapped, base);
        searched[0] = Some((snapped, mvd_sad));
        let mut drl = 0;
        for (index, &other) in mvs.new_bases.iter().enumerate().skip(1) {
            let rate = motion.rate(snapped, other) + motion.bits_cost(Bits::whole(index as u32));
            if rate < mvd_sad && snap_mv(snapped, other, syntax.mv_step()) == snapped {
                (mvd_sad, drl) = (rate, index);
            }
        }
        new_ref0 = Some((InterMode::New, drl, snapped, mvd_sad));
        let skip_hopeless = found_sad != u64::MAX
            && ((best_sad != u64::MAX && found_sad > best_sad.saturating_add(best_sad >> 4))
                || best.is_some_and(|(b_cost, ..)| found_sad > b_cost.saturating_mul(2)));
        if !dup_zero && !skip_hopeless {
            let new_modes = single_inter_modes(0, InterMode::New, drl, snapped);
            let score = costs.satd(syntax, (0, snapped))?;
            consider(
                &mut best,
                coder.trace.as_mut(),
                score,
                4,
                mvd_sad,
                LeafChoice::inter(InterPrediction::Single(new_modes)),
            );
        }
        if let Some((_, 0, _, choice)) = best {
            return Ok(choice);
        }
    }

    for ref_frame in 1..ref_count.min(3) {
        if bru_ref == Some(ref_frame) {
            continue;
        }
        let mvs = syntax.single_mvs(leaf, ref_frame)?;
        let ref_penalty = ref_frame as u32;
        for (drl, &mv) in mvs.near.iter().take(2).enumerate() {
            let pass_sad = best.is_none_or(|(_, d, ..)| {
                costs.sad(syntax, (ref_frame, mv)).is_ok_and(|sad| {
                    let cap = if best_sad != u64::MAX { best_sad } else { d };
                    sad <= cap.saturating_add(if is_base { cap >> 4 } else { 0 })
                })
            });
            if pass_sad {
                let modes =
                    single_inter_modes(ref_frame, InterMode::Near, drl, MotionVector::default());
                let score = costs.satd(syntax, (ref_frame, mv))?;
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    score,
                    4 + ref_penalty + drl as u32,
                    0,
                    LeafChoice::inter(InterPrediction::Single(modes)),
                );
            }
        }
        if (has_future || (is_base && inputs.far_references))
            && (ref_frame == 1 || screen_tools || inputs.level == 2)
        {
            let mut seeds = [MotionVector::default(); 6];
            let mut seed_len = 0usize;
            for &mv in mvs.near.iter().chain(&mvs.stack) {
                if !seeds[..seed_len].contains(&mv) && seed_len < seeds.len() {
                    seeds[seed_len] = mv;
                    seed_len += 1;
                }
            }
            let base = mvs.new_bases.first().copied().unwrap_or_default();
            let cutoff = if best_sad != u64::MAX {
                best_sad.saturating_add(best_sad >> 3)
            } else {
                best.map_or(u64::MAX, |(b_cost, ..)| b_cost)
            };
            let (found, _) = motion.search_fast_sad_cost(
                syntax,
                ref_frame,
                rect,
                &seeds[..seed_len],
                base,
                cutoff,
            )?;
            let snapped = snap_mv(found, base, syntax.mv_step());
            let mvd_sad = motion.rate(snapped, base);
            if ref_frame == 1 {
                searched[1] = Some((snapped, mvd_sad));
            }
            if mvs.near.first().is_none_or(|&n| snapped != n) {
                let new_modes = single_inter_modes(ref_frame, InterMode::New, 0, snapped);
                let score = costs.satd(syntax, (ref_frame, snapped))?;
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    score,
                    5 + ref_penalty,
                    mvd_sad,
                    LeafChoice::inter(InterPrediction::Single(new_modes)),
                );
            }
        }
    }

    if let Some((_, 0, _, choice)) = best {
        return Ok(choice);
    }
    let alone = motion.skips_compound(rect);
    if inputs.preset.tip > 0 && !alone && syntax.tip_allowed(leaf)? {
        let near = syntax.single_mvs(leaf, ref_count)?.near;
        for (drl, &mv) in near.iter().take(syntax.drl_count().min(2)).enumerate() {
            let modes =
                single_inter_modes(ref_count, InterMode::Near, drl, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            if let Some(satd) = tip_satd(syntax, coder, (leaf, rect), (pred, mv))? {
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    satd,
                    4 + drl as u32,
                    0,
                    LeafChoice::inter(pred),
                );
            }
        }
    }

    let skip_intra = inputs
        .reference_intra
        .is_some_and(|cells| !cells.near(rect, inputs.preset.ref_intra_margin));
    let can_intra = !skip_intra && syntax.intra_allowed(leaf);
    let has_compound = inputs.preset.compound_candidates > 0
        && (inputs.context.frame == FrameKind::Leaf || has_future)
        && ref_count >= 2
        && bru_ref != Some(0)
        && bru_ref != Some(1)
        && syntax.compound_allowed(leaf);

    if has_compound
        && !screen_tools
        && !alone
        && let Some(first_list) = &ref0_mvs
    {
        let second_list = syntax.single_mvs(leaf, 1)?;
        let base_comp = CompoundModes {
            refs: (0, 1),
            mode: CompoundMode::NearNear,
            drl: [0, 0],
            mvs: [MotionVector::default(); 2],
            jmvd_scale_mode: 0,
            amvd: false,
            filter: InterpolationFilter::EightTap,
            optflow: false,
            refinemv: false,
            local_warp: false,
            blend: CompoundType::default(),
        };
        let mut best_comp: Option<(u64, u64, u32, u64, CompoundModes)> = None;
        let mut try_comp = |syntax: &mut IntraTileSyntax,
                            trace: Option<&mut SearchTrace>,
                            comp: CompoundModes,
                            known: Option<[MotionVector; 2]>,
                            bits: u32,
                            vectors: u64| {
            let pred = InterPrediction::Compound(comp);
            if let Some(mvs) = known.or_else(|| syntax.inter_mvs(leaf, pred).ok()) {
                let lists = [(0, mvs[0]), (1, mvs[1])];
                let dist = costs.average_satd(syntax, lists)?;
                let cost = consider(
                    &mut best,
                    trace,
                    dist,
                    bits,
                    vectors,
                    LeafChoice::inter(pred),
                );
                if best_comp.is_none_or(|(least, ..)| cost < least) {
                    best_comp = Some((cost, dist, bits, vectors, comp));
                }
            }
            Ok::<(), TileWriterError>(())
        };
        let searches = inputs.preset.compound_candidates > 1;
        let pairs = [([0, 0], 4), ([0, 1], 5), ([1, 0], 5), ([1, 1], 6)];
        for (drl, bits) in pairs.into_iter().take(3 + usize::from(searches)) {
            let lists = (first_list.near.get(drl[0]), second_list.near.get(drl[1]));
            if let (Some(&first), Some(&second)) = lists {
                let comp = CompoundModes { drl, ..base_comp };
                try_comp(
                    syntax,
                    coder.trace.as_mut(),
                    comp,
                    Some([first, second]),
                    bits,
                    0,
                )?;
            }
        }
        let global = CompoundModes {
            mode: CompoundMode::GlobalGlobal,
            ..base_comp
        };
        let global_mvs = [first_list.global, second_list.global];
        try_comp(syntax, coder.trace.as_mut(), global, Some(global_mvs), 4, 0)?;
        if searches {
            let [first, second] = searched;
            let near = MotionVector::default();
            let both = first.zip(second);
            for (mode, mvs, vectors) in [
                first.map(|(mv, rate)| (CompoundMode::NewNear, [mv, near], rate)),
                second.map(|(mv, rate)| (CompoundMode::NearNew, [near, mv], rate)),
                both.map(|((a, r), (b, s))| (CompoundMode::NewNew, [a, b], r + s)),
                both.map(|((a, r), (b, s))| (CompoundMode::JointNew, [a, b], r.min(s))),
            ]
            .into_iter()
            .flatten()
            {
                let comp = CompoundModes {
                    mode,
                    mvs,
                    ..base_comp
                };
                try_comp(syntax, coder.trace.as_mut(), comp, None, 6, vectors)?;
            }
        }
        if coder.opfl_refine_type == crate::gop::REFINE_SWITCHABLE
            && let Some((_, dist, bits, vectors, comp)) = best_comp
            && best.is_some_and(|(_, d, ..)| dist <= d.saturating_mul(5) / 4)
        {
            let pred = InterPrediction::Compound(CompoundModes {
                optflow: true,
                ..comp
            });
            if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
                let choice = LeafChoice::inter(pred);
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    satd,
                    bits + 1,
                    vectors,
                    choice,
                );
            }
        }
        if inputs.preset.compound_types > 0
            && let Some((_, dist, bits, vectors, comp)) = best_comp
            && best.is_some_and(|(_, d, ..)| dist <= d.saturating_mul(3) / 2)
            && let Some(blend) = staged::eval_compound_blend(syntax, leaf, comp, dist)?
        {
            let type_bits = match blend {
                CompoundType::Wedge { .. } => 7,
                _ => 2,
            };
            let pred = InterPrediction::Compound(CompoundModes { blend, ..comp });
            if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
                let choice = LeafChoice::inter(pred);
                consider(
                    &mut best,
                    coder.trace.as_mut(),
                    satd,
                    bits + type_bits,
                    vectors,
                    choice,
                );
            }
        }
    }

    if motion.matched(0)
        && inputs.context.frame != FrameKind::Leaf
        && let Some(mvs) = &ref0_mvs
    {
        let near = &mvs.near[..mvs.near.len().min(2)];
        let zero = MotionVector::default();
        let nears = (0..near.len()).map(|drl| (InterMode::Near, drl, zero, 0));
        let new = new_ref0.filter(|(_, _, mv, _)| !near.contains(mv));
        for (mode, drl, mv, rate) in nears.chain(new) {
            let modes = single_inter_modes(0, mode, drl, mv);
            if let Some((pred, satd)) = staged::bawp_satd(syntax, leaf, modes, None)? {
                let bits = if mode == InterMode::Near {
                    4 + drl as u32
                } else {
                    5
                };
                let choice = LeafChoice::inter(pred);
                consider(&mut best, coder.trace.as_mut(), satd, bits, rate, choice);
            }
        }
    }

    if inputs.preset.interp_filter_search > 0
        && inputs.preset.fast_me.at(inputs.context) < 3
        && !screen_tools
        && let Some(found) = best
        && let Some(filtered) = pick_filter(
            syntax,
            motion,
            leaf,
            found,
            rate_scale,
            coder.trace.as_mut().map(|t| (t, lambda)),
        )?
    {
        best = Some(filtered);
        if let Some(trace) = &mut coder.trace
            && filtered.3 != found.3
        {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            let (cost, satd, _, choice) = filtered;
            trace_estimated(trace, leaf, scale, 0..1, choice, (satd, cost - satd));
        }
        for entry in ranked.iter_mut().flatten() {
            if entry.2 == found.3 {
                *entry = (filtered.0, filtered.1, filtered.3);
            }
        }
    }
    if !screen_tools {
        let floor = RdCost {
            distortion: 0,
            rate: Bits(TRIAL_FLOOR_Q8 * area),
        };
        trials = trials.filter(|_| {
            best.is_some_and(|(_, satd, ..)| {
                rd_from_satd(lambda, satd, size, 0).cost(lambda) >= floor.cost(lambda)
            })
        });
    }
    if let Some(cands) = trials.as_deref_mut()
        && let Some((cost, _, _, inter_choice)) = best
    {
        if screen_tools {
            cands.push(inter_choice);
        } else {
            let close = ranked.iter().flatten();
            let close = close.take_while(|r| r.0 <= cost.saturating_add(cost / 8));
            cands.extend(close.map(|r| r.2));
        }
    }

    if let Some((ibc_choice, ibc_cost, ibc_sse)) = try_intrabc_leaf(
        syntax,
        coder,
        inputs,
        leaf,
        best.map_or(u64::MAX, |(_, d, ..)| d),
    )? {
        if let Some(trace) = &mut coder.trace {
            trace.mode_trial(
                leaf,
                ibc_choice,
                (0..1, ModeStage::Estimated),
                (ibc_cost, lambda),
            );
        }
        if let Some(cands) = trials.as_deref_mut()
            && best.is_none_or(|(_, d, ..)| ibc_sse <= d.saturating_mul(2))
        {
            cands.push(ibc_choice);
        }
        if ibc_sse == 0
            || (trials.is_none()
                && best.is_none_or(|(_, d, bits, ..)| {
                    ibc_cost.cost(lambda) < rd_from_satd(lambda, d, size, bits).cost(lambda)
                }))
        {
            return Ok(ibc_choice);
        }
    }

    let need_intra = screen_tools
        || best.is_none_or(|(_, satd, ..)| satd > rate_scale * motion.bits_cost(Bits::whole(5)));
    if can_intra && need_intra {
        let intra_modes = &PLAIN_INTRA_MODES[..if is_base { 4 } else { 3 }];
        let rates = IntraRates::new(syntax, lambda, leaf)?;
        let trace = coder.trace.as_mut();
        let scores = score_intra_modes(syntax, trace, &rates, leaf, intra_modes, 1)?;
        let intra = widen_intra_modes(
            syntax,
            coder.trace.as_mut(),
            &rates,
            leaf,
            (intra_modes.len(), best.map(|(_, satd, ..)| satd)),
            &scores,
        )?;
        let (mut intra_choice, mut intra_satd) = (intra.choice, intra.satd);
        if screen_tools
            && let Some(screen_satd) = maybe_pick_screen_intra(
                syntax,
                coder,
                lambda,
                inputs,
                leaf,
                intra_satd,
                &mut intra_choice,
            )?
        {
            intra_satd = screen_satd;
        }
        let palette = intra_choice.intra_modes().palette.is_some();
        let intra_rate_sad = rate_scale * motion.bits_cost(Bits::whole(6));
        let intra_total = intra_satd.saturating_add(intra_rate_sad);
        let inter_beats = best.is_some_and(|(b_cost, ..)| b_cost <= intra_total);
        let trials = trials.filter(|_| {
            palette
                || best.is_none_or(|(cost, d, ..)| {
                    if screen_tools {
                        intra_satd <= d.saturating_mul(2)
                    } else {
                        intra_total <= cost.saturating_mul(8) / 5
                    }
                })
        });
        if leaf.has_chroma()
            && !palette
            && (screen_tools || is_base || trials.is_some() || !inter_beats)
            && let Some(m) = intra_choice.intra_modes_mut()
        {
            m.uv_mode = best_chroma_mode(syntax, coder, leaf, *m)?;
        }
        if let Some(trace) = &mut coder.trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            let score = (intra_satd, intra_rate_sad);
            trace_estimated(trace, leaf, scale, 0..1, intra_choice, score);
        }
        if let Some(cands) = trials {
            cands.push(intra_choice);
        }
        if !inter_beats {
            return Ok(intra_choice);
        }
    }

    if let Some((.., choice)) = best {
        return Ok(choice);
    }
    choose_intra_leaf(syntax, coder, lambda, inputs, leaf, None)
}

/// `best` with the filter of the least SATD and rate; `None` for a leaf that
/// reads no filter, and for BAWP, optical flow and masks, whose SATD is not
/// that of the filters alone. The cost of `best` holds no filter rate and the
/// price of a compound holds bits that the cost has, so a filter costs what it
/// codes above the cheapest one.
fn pick_filter(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    (cost, dist, bits, choice): FastInterCandidate,
    rate_scale: u64,
    mut trace: Option<(&mut SearchTrace, Lambda)>,
) -> crate::tile_writer::Result<Option<FastInterCandidate>> {
    let pred = match choice.inter_pred() {
        Some(pred @ InterPrediction::Single(modes)) if modes.bawp.is_none() => pred,
        Some(pred @ InterPrediction::Compound(modes))
            if !modes.optflow && modes.blend == CompoundType::default() =>
        {
            pred
        }
        _ => return Ok(None),
    };
    let mut rates = [Bits::default(); INTERP_FILTERS.len()];
    for (rate, filter) in rates.iter_mut().zip(INTERP_FILTERS) {
        let mut sink = RateSink::adapting();
        if !syntax.price_interp_filter(leaf, with_filter(pred, filter), &mut sink)? {
            return Ok(None);
        }
        *rate = sink.bits;
    }
    let least = rates.iter().map(|rate| rate.0).min().unwrap_or(0);
    let from = trace.as_ref().map_or(0, |(t, _)| t.len());
    let mut best: Option<FastInterCandidate> = None;
    for (rate, filter) in rates.into_iter().zip(INTERP_FILTERS) {
        let pred = with_filter(pred, filter);
        let satd = if filter == InterpolationFilter::EightTap {
            dist
        } else {
            filter_satd(syntax, motion, leaf, pred)?.unwrap_or(dist)
        };
        let cost = satd + (cost - dist) + rate_scale * motion.bits_cost(Bits(rate.0 - least));
        if let Some((trace, lambda)) = &mut trace {
            let scale = (*lambda, rate_scale * motion.sad_lambda_q8());
            let choice = LeafChoice::inter(pred);
            trace_estimated(trace, leaf, scale, 0..1, choice, (satd, cost - satd));
        }
        if best.is_none_or(|(least, ..)| cost < least) {
            best = Some((cost, satd, bits, LeafChoice::inter(pred)));
        }
    }
    if let (Some((trace, _)), Some((.., winner))) = (trace, best) {
        trace.settle_unsettled(
            from,
            &[winner.into()],
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
    Ok(best)
}

/// Inserts `candidate`, a cost, a SATD and a choice, into `ranked` in the order
/// of the costs. Two with one SATD mostly have one prediction: only the cheaper
/// stays.
fn rank_trial(
    ranked: &mut [Option<(u64, u64, LeafChoice)>; TRIALS],
    candidate: (u64, u64, LeafChoice),
) {
    let cost = |r: &Option<(u64, u64, LeafChoice)>| r.map_or(u64::MAX, |r| r.0);
    let same = ranked
        .iter()
        .position(|r| r.is_some_and(|r| r.1 == candidate.1));
    let slot = same.unwrap_or(TRIALS - 1);
    if candidate.0 < cost(&ranked[slot]) {
        ranked[slot] = Some(candidate);
        crate::sort_small_by_key(ranked, cost);
    }
}

#[inline]
pub(super) const fn single_inter_modes(
    ref_frame: usize,
    mode: InterMode,
    drl: usize,
    mv: MotionVector,
) -> InterModes {
    InterModes {
        ref_frame,
        mode,
        drl,
        mv,
        filter: InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    }
}

#[inline]
pub(super) fn rd_from_satd(
    lambda: Lambda,
    satd: u64,
    size: (u32, u32),
    mode_bits_whole: u32,
) -> RdCost {
    RdCost {
        distortion: lambda.residual_estimate(satd, size),
        rate: Bits::whole(mode_bits_whole),
    }
}

/// Records a [`ModeStage::Estimated`] trial of `choice` that the search scored
/// as `satd + rate_sad`, where a bit costs `sad_per_bit_q8 / 2^8`. Distortion
/// and rate take one scale, so that `J` at `lambda` is proportional to that
/// score.
#[cold]
#[inline(never)]
pub(super) fn trace_estimated(
    trace: &mut SearchTrace,
    leaf: &LeafBlock,
    (lambda, sad_per_bit_q8): (Lambda, u64),
    planes: Range<usize>,
    choice: LeafChoice,
    (satd, rate_sad): (u64, u64),
) {
    let per_bit = u128::from(sad_per_bit_q8);
    let saturate = |value: u128| u64::try_from(value).unwrap_or(u64::MAX);
    let rd =
        match (u128::from(satd) * u128::from(lambda.sse_per_bit_q16())).checked_div(per_bit << 8) {
            Some(distortion) => RdCost {
                distortion: saturate(distortion),
                rate: Bits(saturate((u128::from(rate_sad) << 16) / per_bit)),
            },
            None => RdCost {
                distortion: satd,
                rate: Bits::default(),
            },
        };
    trace.mode_trial(leaf, choice, (planes, ModeStage::Estimated), (rd, lambda));
}

/// [`PartitionSearch`] implementation for `fast_md = 1` (or `fast_md = 2` with
/// `fast_partition < 4`): estimates leaf RD costs via [`choose_leaf`] without
/// candidate transform/entropy trials.
pub(crate) struct FastPartitionCoder<'a, 'b> {
    syntax: &'a mut IntraTileSyntax,
    coder: &'a mut SourceResidualCoder<'b>,
    inputs: &'a FastMdInputs<'a>,
    lambda: Lambda,
    pub(crate) luma_tree: FastMap<u64, Partition>,
    leaves: SearchedLeaves,
    coded: bool,
    costs: Option<&'a mut ShapeCosts>,
    shape_search: Option<ShapeSearch>,
}

impl<'a, 'b> FastPartitionCoder<'a, 'b> {
    pub(crate) fn new(
        syntax: &'a mut IntraTileSyntax,
        coder: &'a mut SourceResidualCoder<'b>,
        (inputs, lambda): (&'a FastMdInputs<'a>, Lambda),
        costs: Option<&'a mut ShapeCosts>,
    ) -> Self {
        Self {
            syntax,
            coder,
            inputs,
            lambda,
            luma_tree: FastMap::default(),
            leaves: SearchedLeaves::default(),
            coded: false,
            costs,
            shape_search: None,
        }
    }

    /// The rival of a trial after `best`, unless a trace wants the cost of each
    /// one.
    fn rival(&self, best: RdCost, kept: u64) -> Option<Rival> {
        self.coder.trace.is_none().then(|| Rival {
            cost: best.cost(self.lambda),
            lambda: self.lambda,
            kept,
        })
    }

    /// Codes the trial `choice` at `node`, which ends early once it cannot cost
    /// less than `rival`.
    fn code_leaf_against(
        &mut self,
        node: PartitionNode,
        choice: LeafChoice,
        rival: Option<Rival>,
    ) -> crate::tile_writer::Result<RdCost> {
        if !self.syntax.in_frame(node) {
            self.coded = false;
            return Ok(RdCost::default());
        }
        let leaf = self.syntax.leaf(node)?;
        let mut sink = RateSink::adapting();
        if self.inputs.level >= 2 {
            let (sx, sy) = self.coder.subsampling;
            let mut est = EstimateResidualCoder {
                coder: self.coder,
                lambda: self.lambda,
                chroma_lambda: self
                    .lambda
                    .for_chroma(self.inputs.preset.chroma_lambda_pct, sx, sy),
                planes: 0..3,
                distortion: 0,
                coded: false,
            };
            let mut walk = Walk::trial(self.syntax, &mut sink);
            let blocks = walk.write_leaf(&leaf, choice, &mut est, 0..3)?;
            if choice.inter_pred().is_some() || choice.intrabc_modes().is_some() {
                for tx in &blocks {
                    crate::tile_writer::ResidualCoder::reconstructed(&mut est, self.syntax, tx)?;
                }
            }
            self.coded = est.coded;
            return Ok(RdCost {
                distortion: est.distortion,
                rate: sink.bits,
            });
        }
        let prev_cand = self.coder.candidate;
        let prev_scalar = self.coder.scalar;
        self.coder.candidate = true;
        self.coder.scalar = true;
        let mut walk = Walk::trial(self.syntax, &mut sink);
        walk.rival = rival;
        let blocks = walk.write_leaf(&leaf, choice, self.coder, 0..3);
        self.coder.candidate = prev_cand;
        self.coder.scalar = prev_scalar;
        let blocks = blocks?;
        self.coded = walk.coded;
        let distortion = match walk.distortion {
            Some(distortion) => distortion,
            None => leaf_distortion(self.syntax, &blocks)?,
        };
        Ok(RdCost {
            distortion,
            rate: sink.bits,
        })
    }

    /// Saves the start of the leaf `node`; only its partition symbols come
    /// between `before`, the live save of the node, and this one. The shortlist
    /// comes later: it writes samples of the block and enters the vector banks
    /// of its superblock.
    fn save_leaf_start(
        &mut self,
        node: PartitionNode,
        before: Option<&SyntaxSnapshot>,
    ) -> crate::tile_writer::Result<SyntaxSnapshot> {
        match before {
            Some(before) => Ok(self.syntax.snapshot_after_partition(before)?),
            None => self.save(node, None),
        }
    }

    fn record_luma(
        &mut self,
        node: PartitionNode,
        tree: &PartitionTree,
    ) -> crate::tile_writer::Result<()> {
        match tree {
            PartitionTree::Split { kind, children } => {
                self.luma_tree.insert(node_hash(node), *kind);
                for (child, subtree) in self.syntax.children(node, *kind)?.into_iter().zip(children)
                {
                    self.record_luma(child, subtree)?;
                }
            }
            PartitionTree::Leaf(_) => {
                self.luma_tree.insert(node_hash(node), Partition::None);
            }
            _ => {}
        }
        Ok(())
    }
}

impl<'b> SharesShapes<'b> for FastPartitionCoder<'_, 'b> {
    fn parts(&mut self) -> ShapeParts<'_, 'b> {
        ShapeParts {
            syntax: self.syntax,
            coder: self.coder,
            leaves: &mut self.leaves,
            luma: &self.luma_tree,
            costs: self.costs.as_deref_mut(),
            reuse: u8::MAX,
            least: 16 * 16,
            search: &mut self.shape_search,
        }
    }
}

impl PartitionSearch for FastPartitionCoder<'_, '_> {
    fn replays(&self, tree: &PartitionTree) -> bool {
        replays(self.syntax, tree)
    }

    type Node = PartitionNode;
    type Saved = SyntaxSnapshot;
    type Error = TileWriterError;

    fn in_frame(&self, node: Self::Node) -> bool {
        self.syntax.in_frame(node)
    }

    fn sdp_roots(&self, node: Self::Node) -> Option<(Self::Node, Self::Node)> {
        self.syntax.sdp_roots(node)
    }

    fn follow_luma(
        &mut self,
        luma: Option<(Self::Node, &PartitionTree)>,
    ) -> crate::tile_writer::Result<()> {
        self.luma_tree.clear();
        if let Some((node, tree)) = luma {
            self.record_luma(node, tree)?;
        }
        Ok(())
    }

    fn block_log2(&self, node: Self::Node) -> crate::tile_writer::Result<(u32, u32)> {
        let (w, h) = node.dimensions()?;
        Ok((w.ilog2(), h.ilog2()))
    }

    fn origin(&self, node: Self::Node) -> (usize, usize) {
        (node.col4() * 4, node.row4() * 4)
    }

    fn context(&self) -> PresetContext {
        self.inputs.context
    }

    fn partitions(&self, node: Self::Node) -> crate::tile_writer::Result<Candidates<Self::Node>> {
        let options = self.syntax.partition_options(node)?;
        if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
            let children = match implied {
                Partition::None => Vec::new(),
                _ => self.syntax.children(node, implied)?,
            };
            return Ok(vec![(implied, children)]);
        }
        let mut allowed = Vec::with_capacity(PARTITIONS.len());
        for partition in PARTITIONS.into_iter().filter(|&p| options.allows(p)) {
            if let Some(children) = codable_children(self.syntax, node, partition)? {
                allowed.push((partition, children));
            }
        }
        if node.is_chroma_part()
            && !self.luma_tree.is_empty()
            && self.inputs.preset.sdp_chroma_search == 0
        {
            let luma = self.luma_tree.get(&node_hash(node)).copied();
            let merges = |&(p, _): &(Partition, _)| p == Partition::None || Some(p) == luma;
            if allowed.iter().any(merges) {
                allowed.retain(merges);
            }
        }
        Ok(allowed)
    }

    fn children(
        &self,
        node: Self::Node,
        partition: Partition,
    ) -> crate::tile_writer::Result<Vec<Self::Node>> {
        Ok(self.syntax.children(node, partition)?)
    }

    fn region_children(
        &self,
        node: Self::Node,
        partition: Partition,
    ) -> crate::tile_writer::Result<(Vec<Self::Node>, Self::Node)> {
        Ok(self.syntax.region_children(node, partition)?)
    }

    fn save(
        &mut self,
        node: Self::Node,
        since: Option<&Self::Saved>,
    ) -> crate::tile_writer::Result<Self::Saved> {
        Ok(match since {
            Some(start) => self.syntax.snapshot_since(start, node)?,
            None => self.syntax.snapshot(node)?,
        })
    }

    fn restore(&mut self, saved: &Self::Saved) -> crate::tile_writer::Result<()> {
        Ok(self.syntax.restore(saved)?)
    }

    fn partition_rate(
        &mut self,
        node: Self::Node,
        partition: Partition,
    ) -> crate::tile_writer::Result<Bits> {
        let mut sink = RateSink::adapting();
        Walk::trial(self.syntax, &mut sink).write_partition(node, partition)?;
        Ok(sink.bits)
    }

    fn region_rate(
        &mut self,
        node: Self::Node,
        partition: Partition,
        intra: bool,
    ) -> crate::tile_writer::Result<Option<Bits>> {
        if !self.syntax.codes_region_type(node, partition)? {
            return Ok(None);
        }
        let mut sink = RateSink::adapting();
        self.syntax
            .write_region_type(node, partition, intra, &mut sink)?;
        Ok(Some(sink.bits))
    }

    fn evaluate_leaf(
        &mut self,
        node: Self::Node,
    ) -> crate::tile_writer::Result<(RdCost, LeafChoice)> {
        let (cost, choice, end) = self.evaluate_leaf_from(node, None)?;
        if let Some(end) = &end {
            self.restore(end)?;
        }
        Ok((cost, choice))
    }

    #[inline(never)]
    fn evaluate_leaf_from(
        &mut self,
        node: Self::Node,
        before: Option<&Self::Saved>,
    ) -> crate::tile_writer::Result<SearchedLeaf<Self::Saved>> {
        let leaf = self.syntax.leaf(node)?;
        if let Some(choice) = self.parts().known_leaf(&leaf) {
            let start = self.save_leaf_start(node, before)?;
            let prev_cand = self.coder.candidate;
            self.coder.candidate = true;
            let rd = self.code_leaf(node, choice);
            self.coder.candidate = prev_cand;
            match rd {
                Ok(rd_cost) => {
                    return Ok((rd_cost, choice, None));
                }
                Err(
                    TileWriterError::Unsupported(_)
                    | TileWriterError::Syntax(
                        crate::encoder_syntax::EncoderSyntaxError::Unsupported(_),
                    ),
                ) => {
                    self.restore(&start)?;
                }
                Err(error) => return Err(error),
            }
        }
        let (rd_cost, choice, end) = if self.inputs.level == 1 {
            let (lw, lh) = leaf.dimensions()?;
            let area = (lw * lh) as u64;
            let start = self.save_leaf_start(node, before)?;
            let (shortlist, count) = staged::choose_leaf_shortlist(
                self.syntax,
                self.coder,
                self.lambda,
                self.inputs,
                &leaf,
            )?;
            let tx_split = lw.max(lh) >= 8
                && self
                    .inputs
                    .preset
                    .tx_partition_search
                    .at(self.inputs.context);
            let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
            let mut recorded = 0usize;
            let mut best_trial = None;
            let mut best: Option<(RdCost, LeafChoice, bool, Option<SyntaxSnapshot>)> = None;
            for (idx, &cand) in shortlist[..count].iter().enumerate() {
                let rival = best.as_ref().and_then(|(rd, ..)| self.rival(*rd, area));
                if idx > 0 {
                    if let Some((.., end @ None)) = &mut best {
                        *end = Some(self.save(node, before.or(Some(&start)))?);
                    }
                    self.restore(&start)?;
                }
                let prev_cand = self.coder.candidate;
                self.coder.candidate = true;
                let res = self.code_leaf_against(node, cand, rival);
                self.coder.candidate = prev_cand;
                let rd = match res {
                    Ok(rd) => rd,
                    Err(
                        TileWriterError::Beaten
                        | TileWriterError::Unsupported(_)
                        | TileWriterError::Syntax(
                            crate::encoder_syntax::EncoderSyntaxError::Unsupported(_),
                        ),
                    ) => {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let j = rd.cost(self.lambda);
                if let Some(trace) = &mut self.coder.trace {
                    trace.mode_trial(&leaf, cand, (0..3, ModeStage::Deadzone), (rd, self.lambda));
                }
                let coded = self.coded;
                let better = best
                    .as_ref()
                    .is_none_or(|(b_rd, ..)| j < b_rd.cost(self.lambda));
                if better {
                    best = Some((rd, cand, coded, None));
                    best_trial = Some(recorded);
                }
                recorded += 1;
                if !coded && rd.distortion <= area {
                    break;
                }
            }
            let (mut best_rd, mut best_choice, mut best_coded, mut best_snap) = best.ok_or(
                TileWriterError::Unsupported("no codable shortlist candidate"),
            )?;
            if best_coded
                && tx_split
                && (best_choice.inter_pred().is_none() || self.inputs.preset.inter_tx_split > 0)
                && let Ok(parts) = self.syntax.luma_tx_partitions(&leaf)
                && parts.len() >= 2
            {
                if best_snap.is_none() {
                    best_snap = Some(self.save(node, before.or(Some(&start)))?);
                }
                self.restore(&start)?;
                let mut residual = core::mem::take(&mut self.coder.scratch[0]);
                let extracted = crate::tx_partition::choice_luma_residual(
                    self.syntax,
                    &leaf,
                    best_choice,
                    &mut residual,
                )?;
                let part_costs =
                    crate::tx_partition::luma_tx_partition_costs(self.syntax, &leaf, &parts)?;
                let ranked = if extracted {
                    crate::tx_partition::rank_tx_partitions(
                        (&residual, lw, (lw, lh)),
                        &parts,
                        &part_costs,
                        self.lambda.sse_per_bit_q16(),
                        2,
                    )
                } else {
                    splot_core::tile::InlineVec::empty(TxPartition::None)
                };
                self.coder.scratch[0] = residual;
                for &tx_part in &*ranked {
                    if tx_part == best_choice.tx_partition {
                        continue;
                    }
                    let split_cand = LeafChoice {
                        tx_partition: tx_part,
                        ..best_choice
                    };
                    if best_snap.is_none() {
                        best_snap = Some(self.save(node, before.or(Some(&start)))?);
                    }
                    self.restore(&start)?;
                    let rival = self.rival(best_rd, 0);
                    let p_idx = parts.iter().position(|&p| p == tx_part).unwrap_or(0);
                    let p_cost = part_costs.get(p_idx).copied().unwrap_or(0);
                    let total_luma = crate::tx_partition::partition_subblock_count(tx_part);
                    let rd = if self.coder.trace.is_none() && total_luma > 1 {
                        let prev_cand = self.coder.candidate;
                        self.coder.candidate = true;
                        let mut sink = RateSink::adapting();
                        let res = {
                            let mut cutoff = crate::tx_partition::SubBlockCutoff::new(
                                self.coder,
                                self.lambda,
                                best_rd.cost(self.lambda),
                                p_cost,
                                total_luma,
                            );
                            let mut walk = Walk::trial(self.syntax, &mut sink);
                            walk.rival = rival;
                            walk.write_leaf(&leaf, split_cand, &mut cutoff, 0..3)
                                .map(|blocks| (blocks, walk.coded, walk.distortion))
                        };
                        self.coder.candidate = prev_cand;
                        match res {
                            Ok((blocks, coded, dist)) => {
                                self.coded = coded;
                                let distortion = match dist {
                                    Some(d) => d,
                                    None => leaf_distortion(self.syntax, &blocks)?,
                                };
                                Some(RdCost {
                                    distortion,
                                    rate: sink.bits,
                                })
                            }
                            Err(TileWriterError::Beaten) => None,
                            Err(error) => return Err(error),
                        }
                    } else {
                        let prev_cand = self.coder.candidate;
                        self.coder.candidate = true;
                        let res = self.code_leaf_against(node, split_cand, rival);
                        self.coder.candidate = prev_cand;
                        match res {
                            Err(TileWriterError::Beaten) => None,
                            res => codable(res)?,
                        }
                    };
                    if let Some(rd) = rd {
                        let j = rd.cost(self.lambda);
                        if let Some(trace) = &mut self.coder.trace {
                            trace.mode_trial(
                                &leaf,
                                split_cand,
                                (0..3, ModeStage::Deadzone),
                                (rd, self.lambda),
                            );
                        }
                        if j < best_rd.cost(self.lambda) {
                            best_rd = rd;
                            best_choice = split_cand;
                            best_coded = self.coded;
                            best_snap = None;
                            best_trial = Some(recorded);
                        }
                    }
                    recorded += 1;
                }
            }
            if let Some(trace) = &mut self.coder.trace {
                trace.settle(
                    traced,
                    best_trial,
                    (ModeOutcome::Selected, ModeOutcome::Rejected),
                );
            }
            self.coded = best_coded;
            (best_rd, best_choice, best_snap)
        } else {
            let (lw, lh) = leaf.dimensions()?;
            let allow_tx_split = lw.max(lh) >= 8
                && self
                    .inputs
                    .preset
                    .tx_partition_search
                    .at(self.inputs.context)
                && !self.syntax.dpcm_allowed();
            let parts = if allow_tx_split {
                self.syntax.luma_tx_partitions(&leaf)?
            } else {
                Vec::new()
            };
            let start = if parts.len() >= 2 {
                Some(self.save_leaf_start(node, before)?)
            } else {
                None
            };
            let mut choice = choose_leaf(self.syntax, self.coder, self.lambda, self.inputs, &leaf)?;
            if let Some(prediction) = choice.inter_pred() {
                choice.prediction = crate::tile_writer::LeafPrediction::Inter(
                    crate::tile_writer::snap_prediction(self.syntax, &leaf, prediction)?,
                );
            }
            let can_split = parts.len() >= 2
                && (choice.inter_pred().is_none() || self.inputs.preset.inter_tx_split > 0)
                && choice.intra_modes().palette.is_none()
                && !choice.intra_modes().fsc
                && choice.intrabc_modes().is_none();
            let start = start.filter(|_| can_split);
            let prev_cand = self.coder.candidate;
            self.coder.candidate = true;
            let mut best_rd = self.code_leaf(node, choice)?;
            let mut best_choice = choice;
            let mut best_coded = self.coded;
            let mut best_snap = None;
            if best_coded && let Some(start) = &start {
                let end_snap = self.save(node, before.or(Some(start)))?;
                self.restore(start)?;
                let alt_part = if choice.tx_partition != TxPartition::None {
                    Some(TxPartition::None)
                } else {
                    let mut residual = core::mem::take(&mut self.coder.scratch[0]);
                    let extracted = crate::tx_partition::choice_luma_residual(
                        self.syntax,
                        &leaf,
                        choice,
                        &mut residual,
                    )?;
                    let part_costs =
                        crate::tx_partition::luma_tx_partition_costs(self.syntax, &leaf, &parts)?;
                    let picked = if extracted {
                        let ranked = crate::tx_partition::rank_tx_partitions(
                            (&residual, lw, (lw, lh)),
                            &parts,
                            &part_costs,
                            self.lambda.sse_per_bit_q16(),
                            1,
                        );
                        ranked.first().copied().filter(|&p| p != TxPartition::None)
                    } else {
                        None
                    };
                    self.coder.scratch[0] = residual;
                    picked
                };
                if let Some(alt_part) = alt_part {
                    self.restore(start)?;
                    let alt_choice = LeafChoice {
                        tx_partition: alt_part,
                        ..choice
                    };
                    if let Ok(alt_rd) = self.code_leaf(node, alt_choice)
                        && alt_rd.cost(self.lambda) < best_rd.cost(self.lambda)
                    {
                        best_rd = alt_rd;
                        best_choice = alt_choice;
                        best_coded = self.coded;
                    } else {
                        best_snap = Some(end_snap);
                    }
                } else {
                    best_snap = Some(end_snap);
                }
            }
            self.coder.candidate = prev_cand;
            self.coded = best_coded;
            (best_rd, best_choice, best_snap)
        };
        self.parts().keep_leaf(&leaf, choice);
        Ok((rd_cost, choice, end))
    }

    fn leaf_coded(&self) -> bool {
        self.coded
    }

    fn try_code_leaf(
        &mut self,
        node: Self::Node,
        choice: LeafChoice,
    ) -> crate::tile_writer::Result<Option<RdCost>> {
        let prev_cand = core::mem::replace(&mut self.coder.candidate, true);
        let cost = self.code_leaf(node, choice);
        self.coder.candidate = prev_cand;
        codable(cost)
    }

    #[inline(never)]
    fn code_leaf(
        &mut self,
        node: Self::Node,
        choice: LeafChoice,
    ) -> crate::tile_writer::Result<RdCost> {
        self.code_leaf_against(node, choice, None)
    }

    fn slack(&self, best: u128) -> u128 {
        self.costs.as_ref().map_or(best, |costs| costs.most(best))
    }

    fn trace_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        cost: Option<RdCost>,
        outcome: PartitionOutcome,
    ) -> Option<usize> {
        if let (Some(costs), Some(cost)) = (&mut self.costs, cost) {
            costs.record(node, partition, cost.cost(self.lambda));
        }
        self.coder
            .trace
            .as_mut()?
            .partition_trial(node, partition, cost, self.lambda, outcome)
    }

    fn trace_selected(&mut self, trial: usize) {
        if let Some(trace) = &mut self.coder.trace {
            trace.select_partition(trial);
        }
    }

    fn traces(&self) -> bool {
        self.coder.trace.is_some()
    }
}
