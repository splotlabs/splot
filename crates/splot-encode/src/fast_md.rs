// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast mode decision (`fast_md = 1..=2`): SATD-and-rate leaf selection
//! without candidate trial coding, and single-pass direct coding when combined
//! with `fast_partition >= 3`.

mod partition;
mod zero;

use partition::{FastLevels, select_fast_levels};

use crate::mode_decision::estimate_search::EstimateResidualCoder;
pub(crate) use zero::FastZeroCache;

use std::collections::HashMap;
use std::sync::Arc;

use splot_recon::{BitDepth, InterpolationFilter, secondary_transform_layout};

use crate::coded_state::{IntraCells, intra_leaves};
use crate::encoder_syntax::{
    ChromaMode, CompoundMode, CompoundModes, CompoundType, IntraMode, IntraModes, IntraTileSyntax,
    IntrabcModes, Ist, LeafBlock, MotionVector, PALETTE_COLORS, PartitionNode, RowReferences,
    SyntaxSnapshot, TransformBlock, TxPartition, TxType,
};
use crate::error::{Error, Result, coding};
use crate::headers::EncoderSegmentation;
use crate::hme::FrameMotion;
use crate::intra_frame::{
    DEADZONE_ROUNDING_Q8, SourceResidualCoder, codable_children, hide, kernel,
};
use crate::kernels::{BlockDims, kernels};
use crate::loop_filter::{CodedTile, FrameDecisions};
use crate::motion_search::MotionSearch;
use crate::preset::{FrameKind, PresetContext, PresetParams};
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, block_rate};
use crate::rd::partition::{
    PartitionMemo, PartitionSearch, search_guided_with_memo, select_first_pass_levels,
};
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::coeffs::eob;
use crate::tile_writer::{
    InterMode, InterModes, InterPrediction, KeyFrameTileWriter, LeafChoice, PARTITIONS, Partition,
    PartitionTree, ResidualCoder, SuperblockDecision, TileWriterError, Walk, snap_mv,
};
use crate::trace::PartitionOutcome;
use crate::tx_choice;

/// Intra modes ranked at `fast_md = 1` before angle-delta probing.
const INTRA_MODES_L1: [IntraMode; 13] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::D45,
    IntraMode::D135,
    IntraMode::D113,
    IntraMode::D157,
    IntraMode::D203,
    IntraMode::D67,
    IntraMode::Smooth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
    IntraMode::Paeth,
];

/// Compact intra mode set ranked at `fast_md >= 2`.
const INTRA_MODES_L2: [IntraMode; 9] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Paeth,
    IntraMode::Smooth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
    IntraMode::D45,
    IntraMode::D135,
];

/// Compact intra modes tested on intra-gated inter leaves.
const INTER_INTRA_MODES: [IntraMode; 5] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Smooth,
    IntraMode::Paeth,
];

/// Shared per-frame inputs needed by [`choose_leaf`] and superblock walkers.
pub(crate) struct FastMdInputs<'a> {
    pub(crate) preset: &'a PresetParams,
    pub(crate) context: PresetContext,
    pub(crate) motion: Option<&'a MotionSearch>,
    pub(crate) open_loop: &'a [Option<Arc<FrameMotion>>],
    pub(crate) reference_intra: Option<&'a IntraCells>,
    pub(crate) row_refs: Option<&'a RowReferences<'a, u16>>,
    pub(crate) level: u8,
}

/// Resolves the superblock quantizer target and lambda from `sb_quant` and
/// `segments`, returning `(lambda, delta_q_target, block_qindex)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_superblock_quant(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    preset: &PresetParams,
    segmentation: Option<&EncoderSegmentation>,
    sb_quant: Option<(i16, i16)>,
    segment: Option<u8>,
    (qindex, bit_depth, lambda): (u32, BitDepth, Lambda),
    wavefront: bool,
) -> Result<(Lambda, Option<u32>, u32)> {
    if sb_quant.is_none() && segment.is_none() {
        return Ok((lambda, None, qindex));
    }
    let (offset, mut lambda_log2) = sb_quant.map_or((0, 0), |(o, l)| (o, i32::from(l)));
    let mut block_qindex = qindex;
    let mut target = None;
    if sb_quant.is_some() {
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
    coder.set_quantizer(block_qindex, lambda);
    Ok((lambda, target, block_qindex))
}

/// Runs fast mode decision under `PartitionSearch` (`fast_md >= 1` when
/// single-pass direct coding is inactive).
pub(crate) fn search_superblock(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    root: PartitionNode,
) -> core::result::Result<PartitionTree, TileWriterError> {
    if syntax.leaf_segment_forces_globalmv() {
        return crate::segmentation::forced_globalmv_tree(syntax, root, inputs.preset);
    }
    let (luma, stride, ..) = coder.source.luma();
    let levels = select_first_pass_levels(
        inputs.motion.map(|_| inputs.open_loop),
        (luma, stride),
        root.dimensions()
            .ok()
            .map(|(w, _)| (root.col4() * 4, root.row4() * 4, w)),
        (lambda, u32::from(coder.bit_depth.bits()) - 8),
        (inputs.preset, inputs.context),
    );
    let mut memo = PartitionMemo::default();
    let mut search = FastPartitionCoder {
        syntax,
        coder,
        inputs,
        lambda,
        samples: Vec::new(),
        luma_tree: HashMap::new(),
        leaves: HashMap::new(),
        coded: false,
    };
    let result = search_guided_with_memo(
        &mut search,
        root,
        inputs.preset,
        lambda,
        levels.as_ref(),
        &mut memo,
    );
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

/// Codes a complete tile in a single pass with `fast_md >= 2 && fast_partition >= 3`,
/// eliminating `SyntaxSnapshot`, `TrialCoder`, `RateSink`, and (when
/// `!may_replay`) `FrameDecisions` replay recording.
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
    let mut samples = Vec::new();
    let mut blocks = Vec::with_capacity(8);
    let mut intra_out = Vec::new();
    let mut luma_partitions = HashMap::new();
    let depth = u32::from(bit_depth.bits()) - 8;

    while let Some(root) = writer.next_superblock_root() {
        cancel.check()?;
        let index = root.row4() / (sb / 4) * sb_cols + root.col4() / (sb / 4);
        let segment = segments.get(index).copied();
        let sb_q = sb_quant.get(index).copied();
        let (lambda, target, block_qindex) = resolve_superblock_quant(
            writer.syntax_mut(),
            &mut coder,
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
                .write_superblock_with_refs(
                    &mut writer,
                    (
                        SuperblockDecision {
                            tree,
                            segment,
                            bru_mode: None,
                        },
                        target,
                    ),
                    &mut coder,
                    inputs.row_refs,
                )
                .map_err(coding("superblock"))?;
            progress.superblock(superblocks);
            continue;
        }

        let levels = select_fast_levels(
            inputs.level,
            inputs.motion,
            inputs.motion.map(|_| inputs.open_loop),
            coder.source.luma(),
            root.dimensions()
                .ok()
                .map(|(w, _)| (root.col4() * 4, root.row4() * 4, w)),
            (lambda, depth, block_qindex),
            (inputs.preset, inputs.context),
        );
        luma_partitions.clear();
        let tree = writer
            .write_fast_superblock(inputs.row_refs, |walk, root| {
                if walk.syntax.sdp_roots(root).is_none() {
                    walk.write_lr_units(root)?;
                }
                let mut state = SinglePassWalk {
                    coder: &mut coder,
                    inputs,
                    lambda,
                    levels: &levels,
                    samples: &mut samples,
                    blocks: &mut blocks,
                    decisions: &mut decisions,
                    luma_partitions: &mut luma_partitions,
                    intra_leaves: publishes.then_some(&mut intra_out),
                    record: may_replay,
                };
                write_fast_node(walk, &mut state, root, false)
            })
            .map_err(coding("superblock"))?;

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
    samples: &'a mut Vec<u16>,
    blocks: &'a mut Vec<TransformBlock>,
    decisions: &'a mut FrameDecisions,
    luma_partitions: &'a mut HashMap<(usize, usize, usize, usize), Partition>,
    intra_leaves: Option<&'a mut Vec<(usize, usize, usize, usize)>>,
    record: bool,
}

fn write_fast_node<S: crate::symbol_encoder::SymbolSink>(
    walk: &mut Walk<'_, S>,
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
        && let Ok((nw, nh)) = node.dimensions()
        && nw == nh
    {
        let min_l2 = u32::from(state.inputs.preset.min_block_log2.at(state.inputs.context));
        let max_l2 = u32::from(state.inputs.preset.max_block_log2);
        let screen = state.inputs.preset.palette || state.inputs.preset.fsc;
        let max_zero_sad = if screen { 0 } else { (nw * nh) as u64 / 4 };
        if (min_l2..=max_l2).contains(&nw.ilog2())
            && options.allows(Partition::None)
            && codable_children(walk.syntax, node, Partition::None)?
            && state.inputs.motion.is_some_and(|m| {
                m.zero_sad((node.col4() * 4, node.row4() * 4, nw, nh), screen)
                    .is_some_and(|sad| sad <= max_zero_sad)
            })
        {
            partition = Partition::None;
        }
    }
    if !is_chroma_sdp && state.inputs.preset.sdp_chroma_search == 0 && !walk.syntax.inter_frame() {
        state.luma_partitions.insert(node_key(node)?, partition);
    }
    walk.write_partition_with_options(node, options, partition)?;
    if partition != Partition::None && walk.syntax.codes_region_type(node, partition)? {
        walk.syntax
            .write_region_type(node, partition, false, walk.sink)?;
    }

    if partition == Partition::None {
        let leaf = walk.syntax.leaf(node)?;
        let (choice, _, luma_satd) = choose_leaf(
            walk.syntax,
            state.coder,
            state.lambda,
            state.inputs,
            &leaf,
            state.samples,
        )?;
        let (lw, lh) = leaf.dimensions()?;
        state
            .coder
            .fast_zero_cache
            .set_pending_luma_satd((leaf.col4() * 4, leaf.row4() * 4, lw, lh), luma_satd);
        if !is_chroma_sdp
            && choice.inter.is_none()
            && let Some(out) = state.intra_leaves.as_deref_mut()
        {
            out.push((leaf.col4() * 4, leaf.row4() * 4, lw, lh));
        }
        if state.record {
            let mut recording = state.decisions.recorder(state.coder);
            walk.write_leaf(&leaf, choice, &mut recording, 0..3)?;
            return Ok(Some(PartitionTree::Leaf(choice)));
        }
        state.decisions.record_leaf(&choice);
        walk.write_leaf_into(&leaf, choice, state.coder, 0..3, state.blocks)?;
        return Ok(None);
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

fn node_key(node: PartitionNode) -> crate::tile_writer::Result<(usize, usize, usize, usize)> {
    let (w, h) = node.dimensions()?;
    Ok((node.row4(), node.col4(), w, h))
}

/// Picks the open-loop quadtree partition at `node` under `fast_partition >= 3`.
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

    let check_partition = |p: Partition| -> crate::tile_writer::Result<Option<(bool, bool)>> {
        if !options.allows(p) || !chroma_merge.is_none_or(|m| p == Partition::None || p == m) {
            return Ok(None);
        }
        if p == Partition::None {
            return Ok(codable_children(syntax, node, p)?.then_some((w.max(h) <= max_log2, true)));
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
        let halves_long = if w > h {
            Partition::Vert
        } else {
            Partition::Horz
        };
        if let Some((true, _)) = check_partition(halves_long)? {
            return Ok(halves_long);
        }
        if let Some((true, _)) = check_partition(Partition::None)? {
            return Ok(Partition::None);
        }
    } else {
        if let Some((true, _)) = check_partition(Partition::None)? {
            if levels.wants_split((node.col4() * 4, node.row4() * 4), (w, h)) {
                for p in [Partition::Split, Partition::Horz, Partition::Vert] {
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

/// Picks the winning [`LeafChoice`], its estimated RD cost, and optional full-block
/// luma SATD for `leaf` without running transform/quantize/entropy trials.
pub(crate) fn choose_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, Option<u64>)> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let inter_ok = syntax.inter_frame()
        && syntax.inter_allowed(leaf)
        && (inputs.preset.large_inter || w.max(h) <= 64);

    if inter_ok && let Some(motion) = inputs.motion {
        return choose_inter_leaf(syntax, coder, lambda, inputs, leaf, rect, motion, samples);
    }

    let (choice, cost) = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, samples)?;
    Ok((choice, cost, None))
}

/// Fast inter leaf selection: `SkipMode`, `GLOBALMV`, `NEARMV`, `NEWMV` (`ref 0`,
/// plus secondary references when allowed), and intra gate when inter SATD is high.
#[allow(clippy::too_many_arguments)]
fn choose_inter_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    motion: &MotionSearch,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, Option<u64>)> {
    type FastInterCandidate = (u64, u64, u32, LeafChoice, Option<(usize, MotionVector)>);
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let (_, _, w, h) = rect;
    let eval_filter = InterpolationFilter::EightTap;
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let area = (w * h) as u64;
    let size = (w.ilog2(), h.ilog2());
    let zero_mvd_pruning_bound = rate_scale * motion.bits_cost(Bits::whole(5));

    let is_non_leaf = inputs.context.frame != FrameKind::Leaf;
    let sad_rank = inputs.level >= 2
        && (!screen_tools || coder.qindex >= 132)
        && (!is_non_leaf || (!screen_tools && coder.qindex >= 144));
    let sad_only = sad_rank && coder.qindex >= 144;
    let rank_scale = rate_scale;
    let mut best: Option<FastInterCandidate> = None;
    let consider = |best: &mut Option<FastInterCandidate>,
                    dist: u64,
                    bits_whole: u32,
                    extra_sad: u64,
                    choice: LeafChoice,
                    single: Option<(usize, MotionVector)>| {
        let rate_sad = rank_scale * (motion.bits_cost(Bits::whole(bits_whole)) + extra_sad);
        let cost = dist.saturating_add(rate_sad);
        if best.is_none_or(|(b_cost, ..)| cost < b_cost) {
            *best = Some((cost, dist, bits_whole, choice, single));
        }
    };

    if inputs.level < 2 && syntax.skip_mode_allowed(leaf) {
        let pred = InterPrediction::SkipMode { drl: 0 };
        if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
            && let Some(refs) = syntax.skip_mode_refs(leaf)
        {
            let lists = [(refs.0, mvs[0]), (refs.1, mvs[1])];
            let score = motion.prediction_satd(syntax, &lists, eval_filter, rect)?;
            let choice = LeafChoice::inter(pred);
            consider(&mut best, score, 2, 0, choice, None);
            let allow_skip_exit =
                (inputs.context.frame == FrameKind::Leaf && score <= area) || score == 0;
            if allow_skip_exit
                && score.saturating_add(rate_scale * motion.bits_cost(Bits::whole(2)))
                    <= zero_mvd_pruning_bound / 2
            {
                let est = rd_from_satd(lambda, score, size, 2);
                return Ok((choice, est, Some(score)));
            }
        }
    }

    let ref_count = syntax.reference_count();
    let bru_ref = syntax.bru_ref();
    let mut seen_mv = [(usize::MAX, MotionVector::default(), u64::MAX, u64::MAX); 8];
    let mut seen_len = 0usize;

    let eval_single_mv_satd = |syntax: &IntraTileSyntax,
                               ref_frame: usize,
                               mv: MotionVector|
     -> crate::tile_writer::Result<u64> {
        let satd = match motion.integer_satd(ref_frame, rect, mv) {
            Some(satd) => satd,
            None => motion.bilinear_satd(syntax, ref_frame, mv, eval_filter, rect)?,
        };
        Ok(satd)
    };
    let mut eval_single_mv_sad = |syntax: &IntraTileSyntax,
                                  ref_frame: usize,
                                  mv: MotionVector,
                                  want_sad: bool|
     -> crate::tile_writer::Result<(u64, u64)> {
        for &(r, m, satd, sad) in &seen_mv[..seen_len] {
            if r == ref_frame && m == mv {
                return Ok((satd, sad));
            }
        }
        let (satd, sad) = if sad_rank && !want_sad {
            let raw_sad = motion.mv_sad(syntax, ref_frame, rect, mv)?;
            (raw_sad, raw_sad)
        } else if want_sad {
            motion.single_satd_and_sad(syntax, ref_frame, mv, eval_filter, rect)?
        } else {
            let satd = match motion.integer_satd(ref_frame, rect, mv) {
                Some(satd) => satd,
                None if inputs.level >= 2 => {
                    motion.bilinear_satd(syntax, ref_frame, mv, eval_filter, rect)?
                }
                None => motion.prediction_satd(syntax, &[(ref_frame, mv)], eval_filter, rect)?,
            };
            (satd, u64::MAX)
        };
        if seen_len < seen_mv.len() {
            seen_mv[seen_len] = (ref_frame, mv, satd, sad);
            seen_len += 1;
        }
        Ok((satd, sad))
    };

    let ref0_mvs = if ref_count > 0 && bru_ref != Some(0) {
        Some(syntax.single_mvs(leaf, 0)?)
    } else {
        None
    };

    let has_future = syntax.ref_backward_mask() != 0;
    let is_base = inputs.context.frame == FrameKind::Base;
    let mut best_sad = u64::MAX;
    if let Some(mvs) = ref0_mvs.as_ref() {
        let near_cap = 2;
        let mut early_zero_score = None;
        for (drl, &mv) in mvs.near.iter().take(near_cap).enumerate() {
            let modes = single_inter_modes(0, InterMode::Near, drl, MotionVector::default());
            let cand_sad = if inputs.level >= 2 && !sad_rank {
                motion.mv_sad(syntax, 0, rect, mv)?
            } else {
                u64::MAX
            };
            if drl == 0 && cand_sad == 0 {
                let choice = LeafChoice::inter(InterPrediction::Single(modes));
                return Ok((choice, rd_from_satd(lambda, 0, size, 3), Some(0)));
            }
            if drl > 0
                && inputs.level >= 2
                && !sad_rank
                && best_sad != u64::MAX
                && cand_sad > best_sad.saturating_add(best_sad >> 4)
            {
                continue;
            }
            let bits = 3 + drl as u32;
            let (score, _) = eval_single_mv_sad(syntax, 0, mv, false)?;
            if drl == 0 && score == 0 {
                let choice = LeafChoice::inter(InterPrediction::Single(modes));
                return Ok((choice, rd_from_satd(lambda, 0, size, 3), Some(0)));
            }
            let prev_best_cost = best.map_or(u64::MAX, |(c, ..)| c);
            consider(
                &mut best,
                score,
                bits,
                0,
                LeafChoice::inter(InterPrediction::Single(modes)),
                Some((0, mv)),
            );
            if best.is_some_and(|(c, ..)| c < prev_best_cost) && cand_sad != u64::MAX {
                best_sad = cand_sad;
            }
            if drl == 0 {
                early_zero_score = Some(score);
                if inputs.level >= 2
                    && let Some((best_cost, best_dist, best_bits, choice, _)) = best
                    && best_cost <= zero_mvd_pruning_bound / 3
                {
                    return Ok((
                        choice,
                        rd_from_satd(lambda, best_dist, size, best_bits),
                        Some(if sad_rank && best_dist > 0 {
                            best_dist + (best_dist >> 1)
                        } else {
                            best_dist
                        }),
                    ));
                }
            }
        }
        if inputs.level >= 2
            && syntax.skip_mode_allowed(leaf)
            && best.is_none_or(|(_, d, ..)| is_base || screen_tools || d > area.saturating_mul(2))
        {
            let pred = InterPrediction::SkipMode { drl: 0 };
            if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
                && let Some(refs) = syntax.skip_mode_refs(leaf)
            {
                let s0 = motion.mv_sad(syntax, refs.0, rect, mvs[0])?;
                let s1 = motion.mv_sad(syntax, refs.1, rect, mvs[1])?;
                let pass_sad = best.is_none_or(|(_, d, ..)| s0.min(s1) < d.saturating_mul(2));
                if pass_sad {
                    let score = if sad_only {
                        (s0 + s1) >> 1
                    } else {
                        let lists = [(refs.0, mvs[0]), (refs.1, mvs[1])];
                        motion.prediction_satd(syntax, &lists, eval_filter, rect)?
                    };
                    let choice = LeafChoice::inter(pred);
                    consider(&mut best, score, 2, 0, choice, None);
                    if score.saturating_add(rank_scale * motion.bits_cost(Bits::whole(2)))
                        <= zero_mvd_pruning_bound / 2
                    {
                        let est = rd_from_satd(lambda, score, size, 2);
                        return Ok((choice, est, Some(score)));
                    }
                }
            }
        }
        let skip_dup_global =
            inputs.level >= 2 && mvs.near.first().is_some_and(|&n| n == mvs.global);
        if !skip_dup_global {
            let mut g_sad = u64::MAX;
            let pass_sad = inputs.level < 2
                || best.is_none_or(|(_, d, ..)| {
                    motion.mv_sad(syntax, 0, rect, mvs.global).is_ok_and(|sad| {
                        g_sad = sad;
                        let cap = if best_sad != u64::MAX { best_sad } else { d };
                        sad <= cap.saturating_add(if is_base { cap >> 4 } else { 0 })
                    })
                });
            if pass_sad {
                let global_modes =
                    single_inter_modes(0, InterMode::Global, 0, MotionVector::default());
                let (score, _) = eval_single_mv_sad(syntax, 0, mvs.global, false)?;
                let prev_best_cost = best.map_or(u64::MAX, |(c, ..)| c);
                consider(
                    &mut best,
                    score,
                    4,
                    0,
                    LeafChoice::inter(InterPrediction::Single(global_modes)),
                    Some((0, mvs.global)),
                );
                if best.is_some_and(|(c, ..)| c < prev_best_cost) && g_sad != u64::MAX {
                    best_sad = g_sad;
                }
                early_zero_score = Some(early_zero_score.map_or(score, |s| s.min(score)));
            }
        }

        let is_non_leaf = inputs.context.frame != FrameKind::Leaf;
        let max_early_dist = if is_non_leaf || coder.qindex < 96 {
            area
        } else {
            area.saturating_mul(2)
        };
        if let Some((best_cost, best_dist, best_bits, choice, _)) = best
            && early_zero_score.is_some()
            && ((!is_non_leaf && best_cost <= zero_mvd_pruning_bound / 2)
                || (inputs.level >= 2
                    && (!screen_tools || best_dist <= area)
                    && best_dist <= max_early_dist))
        {
            return Ok((
                choice,
                rd_from_satd(lambda, best_dist, size, best_bits),
                Some(if sad_rank && best_dist > 0 {
                    best_dist + (best_dist >> 1)
                } else {
                    best_dist
                }),
            ));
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
        if best.is_some_and(|(_, d, ..)| d == 0)
            && let Some((_, dist, bits, choice, _)) = best
        {
            return Ok((choice, rd_from_satd(lambda, dist, size, bits), Some(dist)));
        }
        let skip_screen_me =
            inputs.level >= 2 && screen_tools && best.is_some_and(|(_, d, ..)| d <= area * 2);
        let (found, found_sad) = if skip_screen_me {
            (base, u64::MAX)
        } else if inputs.level >= 2 {
            let cutoff = if best_sad != u64::MAX {
                best_sad.saturating_add(best_sad >> 3)
            } else {
                best.map_or(u64::MAX, |(b_cost, ..)| b_cost)
            };
            motion.search_fast_sad_cost(syntax, 0, rect, &seeds[..seed_len], base, cutoff)?
        } else {
            (
                motion.search(syntax, 0, rect, &seeds[..seed_len], base)?,
                u64::MAX,
            )
        };
        let snapped = snap_mv(found, base, syntax.mv_step());
        let dup_zero = snapped == mvs.global || mvs.near.first().is_some_and(|&n| snapped == n);
        let mvd_sad = motion.rate(snapped, base);
        let skip_hopeless = !sad_rank
            && found_sad != u64::MAX
            && ((best_sad != u64::MAX
                && found_sad
                    > best_sad
                        .saturating_add(best_sad >> 4)
                        .saturating_add(mvd_sad))
                || best.is_some_and(|(b_cost, ..)| found_sad > b_cost.saturating_mul(2)));
        if !skip_screen_me && !dup_zero && !skip_hopeless {
            let new_modes = single_inter_modes(0, InterMode::New, 0, snapped);
            let score = if found_sad == mvd_sad && snapped == found {
                0
            } else if sad_rank && snapped == found && found_sad != u64::MAX {
                found_sad.saturating_sub(mvd_sad)
            } else {
                eval_single_mv_sad(syntax, 0, snapped, false)?.0
            };
            consider(
                &mut best,
                score,
                4,
                mvd_sad,
                LeafChoice::inter(InterPrediction::Single(new_modes)),
                Some((0, snapped)),
            );
        }
        if inputs.level >= 2
            && let Some((_, dist, bits, choice, _)) = best
            && (dist == 0 || (screen_tools && dist <= area))
        {
            return Ok((choice, rd_from_satd(lambda, dist, size, bits), Some(dist)));
        }
    }

    let max_extra_refs = if inputs.level >= 2 {
        let keep_thresh = area.saturating_mul(if is_base {
            if has_future { 2 } else { 6 }
        } else if screen_tools && coder.qindex >= 144 {
            8
        } else {
            4
        });
        if (has_future || screen_tools) && best.is_none_or(|(_, dist, ..)| dist > keep_thresh) {
            2
        } else {
            1
        }
    } else {
        3
    };
    for ref_frame in 1..ref_count.min(max_extra_refs) {
        if bru_ref == Some(ref_frame) {
            continue;
        }
        let mvs = syntax.single_mvs(leaf, ref_frame)?;
        let ref_penalty = ref_frame as u32;
        if let Some(&mv) = mvs.near.first() {
            let pass_sad = inputs.level < 2
                || best.is_none_or(|(_, d, ..)| {
                    motion.mv_sad(syntax, ref_frame, rect, mv).is_ok_and(|sad| {
                        let cap = if best_sad != u64::MAX { best_sad } else { d };
                        sad <= cap.saturating_add(if is_base { cap >> 4 } else { 0 })
                    })
                });
            if pass_sad {
                let modes =
                    single_inter_modes(ref_frame, InterMode::Near, 0, MotionVector::default());
                let score = eval_single_mv_sad(syntax, ref_frame, mv, false)?.0;
                consider(
                    &mut best,
                    score,
                    4 + ref_penalty,
                    0,
                    LeafChoice::inter(InterPrediction::Single(modes)),
                    Some((ref_frame, mv)),
                );
            }
        }
        if inputs.level == 1
            || (has_future
                && (!sad_rank || screen_tools)
                && ref_frame == 1
                && best.is_none_or(|(_, d, ..)| {
                    d > area.saturating_mul(if is_base {
                        5
                    } else if screen_tools {
                        12
                    } else {
                        6
                    })
                }))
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
            let skip_ref1 = inputs.level >= 2
                && best.is_some_and(|(_, d, ..)| d <= area * 2 && (screen_tools || !is_base));
            if !skip_ref1 {
                let (found, found_sad) = if inputs.level >= 2 {
                    let cutoff = if best_sad != u64::MAX {
                        best_sad.saturating_add(best_sad >> 3)
                    } else {
                        best.map_or(u64::MAX, |(b_cost, ..)| b_cost)
                    };
                    motion.search_fast_sad_cost(
                        syntax,
                        ref_frame,
                        rect,
                        &seeds[..seed_len],
                        base,
                        cutoff,
                    )?
                } else {
                    (
                        motion.search(syntax, ref_frame, rect, &seeds[..seed_len], base)?,
                        u64::MAX,
                    )
                };
                let snapped = snap_mv(found, base, syntax.mv_step());
                if mvs.near.first().is_none_or(|&n| snapped != n) {
                    let new_modes = single_inter_modes(ref_frame, InterMode::New, 0, snapped);
                    if syntax
                        .inter_mvs(leaf, InterPrediction::Single(new_modes))
                        .is_ok()
                    {
                        let mvd_sad = motion.rate(snapped, base);
                        let score = if sad_rank && snapped == found && found_sad != u64::MAX {
                            found_sad.saturating_sub(mvd_sad)
                        } else {
                            eval_single_mv_sad(syntax, ref_frame, snapped, false)?.0
                        };
                        consider(
                            &mut best,
                            score,
                            5 + ref_penalty,
                            mvd_sad,
                            LeafChoice::inter(InterPrediction::Single(new_modes)),
                            Some((ref_frame, snapped)),
                        );
                    }
                }
            }
        }
    }

    let skip_intra = inputs
        .reference_intra
        .is_some_and(|cells| !cells.near(rect, inputs.preset.ref_intra_margin));
    let can_intra = !skip_intra && syntax.intra_allowed(leaf);
    if sad_rank
        && !sad_only
        && let Some((_, dist, bits, choice, Some((rf, mv)))) = best
        && (!is_base || dist > area.saturating_mul(4))
    {
        let satd = eval_single_mv_satd(syntax, rf, mv)?;
        let extra = match choice.inter {
            Some(InterPrediction::Single(m)) if m.mode == InterMode::New => {
                let mvd_base = syntax
                    .single_mvs(leaf, rf)?
                    .new_bases
                    .first()
                    .copied()
                    .unwrap_or_default();
                motion.rate(m.mv, mvd_base)
            }
            _ => 0,
        };
        let satd_cost =
            satd.saturating_add(rate_scale * (motion.bits_cost(Bits::whole(bits)) + extra));
        best = Some((satd_cost, satd, bits, choice, Some((rf, mv))));
    }

    let has_compound = inputs.preset.compound_candidates > 0
        && (inputs.context.frame == FrameKind::Leaf || has_future)
        && ref_count >= 2
        && bru_ref != Some(0)
        && bru_ref != Some(1)
        && syntax.compound_allowed(leaf);

    if has_compound
        && (inputs.level < 2
            || (!screen_tools && (!sad_only || coder.qindex < 160) && !motion.skips_compound(rect)))
        && best.is_some_and(|(_, dist, ..)| {
            if inputs.level == 1 {
                dist > area
            } else if inputs.context.frame == FrameKind::Leaf {
                dist > area.saturating_mul(10)
            } else {
                dist > area.saturating_mul(4)
            }
        })
    {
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
        let single_new =
            best.and_then(
                |(_, _, _, prev_choice, single)| match (prev_choice.inter, single) {
                    (
                        Some(InterPrediction::Single(InterModes {
                            mode: InterMode::New,
                            ..
                        })),
                        Some((rf, mv)),
                    ) => Some((rf, mv)),
                    _ => None,
                },
            );
        let mut try_comp = |comp: InterPrediction, bits: u32| -> crate::tile_writer::Result<()> {
            if let Ok(mvs) = syntax.inter_mvs(leaf, comp) {
                let dist = motion.prediction_satd(
                    syntax,
                    &[(0, mvs[0]), (1, mvs[1])],
                    eval_filter,
                    rect,
                )?;
                let rate_sad = rate_scale * motion.bits_cost(Bits::whole(bits));
                let cost = dist.saturating_add(rate_sad);
                if best.is_none_or(|(b_cost, ..)| cost < b_cost) {
                    best = Some((cost, dist, bits, LeafChoice::inter(comp), None));
                }
            }
            Ok(())
        };
        try_comp(InterPrediction::Compound(base_comp), 4)?;
        if inputs.level == 1 || (is_base && single_new.is_some()) {
            if inputs.level == 1 {
                try_comp(
                    InterPrediction::Compound(CompoundModes {
                        drl: [0, 1],
                        ..base_comp
                    }),
                    5,
                )?;
                try_comp(
                    InterPrediction::Compound(CompoundModes {
                        drl: [1, 0],
                        ..base_comp
                    }),
                    5,
                )?;
                try_comp(
                    InterPrediction::Compound(CompoundModes {
                        mode: CompoundMode::GlobalGlobal,
                        ..base_comp
                    }),
                    4,
                )?;
            }
            if let Some((rf, mv)) = single_new {
                let (mode, mvs) = if rf == 0 {
                    (CompoundMode::NewNear, [mv, MotionVector::default()])
                } else {
                    (CompoundMode::NearNew, [MotionVector::default(), mv])
                };
                try_comp(
                    InterPrediction::Compound(CompoundModes {
                        mode,
                        mvs,
                        ..base_comp
                    }),
                    6,
                )?;
            }
        }
    }

    let ibc_thresh = area.saturating_mul(if inputs.level >= 2 {
        if inputs.context.frame == FrameKind::Leaf {
            8
        } else {
            5
        }
    } else {
        1
    });
    if (inputs.level < 2 || coder.qindex < 160)
        && best.is_none_or(|(_, d, ..)| d > ibc_thresh)
        && let Some((ibc_choice, ibc_cost, ibc_sse)) = try_intrabc_leaf(
            syntax,
            coder,
            inputs,
            leaf,
            best.map_or(u64::MAX, |(_, d, ..)| d),
        )
        && best.is_none_or(|(_, d, bits, ..)| {
            ibc_sse == 0 || ibc_cost.cost(lambda) < rd_from_satd(lambda, d, size, bits).cost(lambda)
        })
    {
        return Ok((ibc_choice, ibc_cost, None));
    }

    let intra_satd_floor = if screen_tools {
        area.saturating_mul(if inputs.level >= 2 {
            (if inputs.context.frame == FrameKind::Leaf {
                18
            } else {
                12
            }) + u64::from(coder.qindex / 16)
        } else {
            2
        })
        .max(zero_mvd_pruning_bound)
    } else if inputs.level >= 2 {
        let base_mult = if !is_base {
            18
        } else if sad_only {
            12
        } else {
            10
        };
        area.saturating_mul(base_mult + u64::from(coder.qindex / 24))
            .max(zero_mvd_pruning_bound)
    } else {
        area.saturating_mul(6).max(zero_mvd_pruning_bound)
    };
    let need_intra = best.is_none_or(|(_, score, ..)| score > intra_satd_floor);
    if can_intra && need_intra {
        let intra_modes: &[IntraMode] = if inputs.level >= 2 && w.min(h) >= 16 && !screen_tools {
            &[IntraMode::Dc]
        } else if inputs.level >= 2 {
            &INTER_INTRA_MODES[..3]
        } else {
            &INTER_INTRA_MODES[..]
        };
        let (mut intra_choice, mut intra_cost, mut intra_satd) = score_intra_modes(
            syntax,
            coder,
            lambda,
            leaf,
            intra_modes,
            inputs.level >= 2,
            samples,
        )?;
        if screen_tools
            && (inputs.level < 2
                || inputs.context.frame != FrameKind::Leaf
                || intra_satd > area.saturating_mul(3))
            && let Some(screen_satd) = maybe_pick_screen_intra(
                syntax,
                coder,
                inputs,
                leaf,
                samples,
                intra_satd,
                &mut intra_choice,
            )?
        {
            intra_satd = screen_satd;
            intra_cost = rd_from_satd(lambda, intra_satd, size, 6);
        }
        let intra_rate_sad = rate_scale * motion.bits_cost(Bits::whole(6));
        let intra_total = intra_satd.saturating_add(intra_rate_sad);
        let inter_beats = best.is_some_and(|(b_cost, b_dist, ..)| {
            let cmp = if sad_only {
                b_cost.saturating_add(b_dist >> 1)
            } else {
                b_cost
            };
            cmp <= intra_total
        });
        if !inter_beats {
            if leaf.has_chroma() && intra_choice.modes.palette.is_none() {
                intra_choice.modes.uv_mode = if inputs.level >= 2 && !screen_tools {
                    ChromaMode::Intra(
                        if matches!(
                            intra_choice.modes.y_mode,
                            IntraMode::Dc | IntraMode::Vertical | IntraMode::Horizontal
                        ) {
                            intra_choice.modes.y_mode
                        } else {
                            IntraMode::Dc
                        },
                    )
                } else {
                    best_chroma_mode(syntax, coder, leaf, intra_choice.modes, false, samples)?
                };
            }
            return Ok((intra_choice, intra_cost, Some(intra_satd)));
        }
    }

    if let Some((_, satd, bits, choice, _)) = best {
        let satd_ret = Some(satd);
        return Ok((choice, rd_from_satd(lambda, satd, size, bits), satd_ret));
    }
    let (choice, cost) = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, samples)?;
    Ok((choice, cost, None))
}

/// Fast intra leaf selection (key frames or forced-intra leaves).
fn choose_intra_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost)> {
    if let Some((y_mode, angle_delta)) = leaf.chroma_part_luma() {
        let base = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let uv_mode = best_chroma_mode(syntax, coder, leaf, base, inputs.level >= 2, samples)?;
        let choice = LeafChoice::largest(IntraModes { uv_mode, ..base });
        let (w, h) = leaf.dimensions()?;
        return Ok((
            choice,
            RdCost {
                distortion: 0,
                rate: Bits::whole(2 + u32::from(w.min(h) > 4)),
            },
        ));
    }

    let is_key = inputs.context.frame == FrameKind::Key;
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let modes_slice: &[IntraMode] = if inputs.level >= 2 && !screen_tools && !is_key {
        &INTRA_MODES_L2[..8]
    } else if inputs.level >= 2 {
        &INTRA_MODES_L2
    } else {
        &INTRA_MODES_L1
    };
    let (mut choice, mut cost, best_satd) = score_intra_modes(
        syntax,
        coder,
        lambda,
        leaf,
        modes_slice,
        inputs.level >= 2,
        samples,
    )?;

    if (inputs.level == 1 || (inputs.level >= 2 && is_key && !screen_tools))
        && choice.modes.y_mode.is_directional()
    {
        let base_mode = choice.modes;
        let mut best_angle_satd = u64::MAX;
        for delta in [-1i8, 0, 1] {
            let cand = IntraModes {
                angle_delta: delta,
                ..base_mode
            };
            if let Ok(satd) = intra_luma_satd(syntax, coder, leaf, cand, samples)
                && satd < best_angle_satd
            {
                best_angle_satd = satd;
                choice.modes = cand;
            }
        }
    }

    if let Some((ibc, rd, _)) = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd) {
        return Ok((ibc, rd));
    }

    maybe_pick_screen_intra(syntax, coder, inputs, leaf, samples, best_satd, &mut choice)?;

    if leaf.has_chroma() && choice.modes.palette.is_none() {
        choice.modes.uv_mode = if inputs.level >= 2 && syntax.inter_frame() {
            ChromaMode::Intra(
                if matches!(
                    choice.modes.y_mode,
                    IntraMode::Dc | IntraMode::Vertical | IntraMode::Horizontal
                ) {
                    choice.modes.y_mode
                } else {
                    IntraMode::Dc
                },
            )
        } else {
            best_chroma_mode(
                syntax,
                coder,
                leaf,
                choice.modes,
                inputs.level >= 2,
                samples,
            )?
        };
    }
    cost.rate += Bits::whole(2);
    Ok((choice, cost))
}

fn try_intrabc_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    best_satd: u64,
) -> Option<(LeafChoice, RdCost, u64)> {
    let search = coder.intrabc?;
    let (w, h) = leaf.dimensions().ok()?;
    let area = (w * h) as u64;
    if inputs.level >= 2
        && best_satd <= area.saturating_mul(if syntax.inter_frame() { 4 } else { 1 })
    {
        return None;
    }
    let checker = syntax.intrabc_checker(leaf)?;
    let (luma, stride, ..) = coder.source.luma();
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let ([row, col], sse) = search.search(
        (luma, stride),
        rect,
        |[row, col]| checker.valid(MotionVector { row, col }),
        inputs.preset.intrabc_small,
    )?;
    if !(sse == 0
        || (sse <= area * 8 && sse.saturating_mul(32) < best_satd.saturating_mul(best_satd)))
    {
        return None;
    }
    let bv = MotionVector { row, col };
    let drl = syntax
        .intrabc_ref_bvs(leaf)
        .ok()
        .and_then(|refs| {
            (0..refs.len()).min_by_key(|&i| {
                (bv.row - refs[i].row).unsigned_abs() + (bv.col - refs[i].col).unsigned_abs()
            })
        })
        .unwrap_or(0);
    let ibc = LeafChoice {
        modes: IntraModes::DC,
        tx_partition: TxPartition::None,
        inter: None,
        intrabc: Some(IntrabcModes {
            bv,
            drl,
            morph: false,
        }),
        dpcm: crate::encoder_syntax::Dpcm::OFF,
        lossless_tx_size: false,
    };
    Some((
        ibc,
        RdCost {
            distortion: sse,
            rate: Bits::whole(8),
        },
        sse,
    ))
}

fn maybe_pick_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
    best_satd: u64,
    choice: &mut LeafChoice,
) -> crate::tile_writer::Result<Option<u64>> {
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    let mut picked_satd = None;
    let pal_thresh = area.saturating_mul(if inputs.level >= 2 {
        if syntax.inter_frame() { 8 } else { 1 }
    } else {
        0
    });
    let allow_pal_here = inputs.level < 2
        || (w.max(h) <= if syntax.inter_frame() { 16 } else { 32 }
            && best_satd > pal_thresh
            && (!syntax.inter_frame() || inputs.context.frame != FrameKind::Leaf));
    if inputs.preset.palette
        && allow_pal_here
        && syntax.palette_allowed(leaf)
        && let Ok(distinct) = coder.palette.count(coder.source, leaf)
        && distinct >= 2
    {
        if distinct <= PALETTE_COLORS
            && best_satd > (distinct as u64) * 8
            && let Some(pal) = coder.palette.palette(distinct)
        {
            choice.modes = IntraModes {
                palette: Some(pal),
                ..IntraModes::DC
            };
            picked_satd = Some((distinct as u64) * 4);
        } else if (inputs.level < 2 || !syntax.inter_frame())
            && distinct <= 32
            && best_satd > area * 3
            && let Ok(dims) = BlockDims::new(w, h)
            && syntax.fast_luma_intra_edges(leaf)?.is_some_and(|edges| {
                edges
                    .predict_luma(choice.modes.y_mode, choice.modes.angle_delta, samples)
                    .unwrap_or(false)
            })
            && let Some(pal) = coder.palette.palette(PALETTE_COLORS)
        {
            let (luma, stride, ..) = coder.source.luma();
            let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
            let intra_sad =
                u64::from(kernels().sad(&luma[y * stride + x..], stride, samples, w, dims));
            let colors = pal.colors();
            if let Ok(map) = coder.palette.map(coder.source, leaf, &pal) {
                let mut pal_sad = 0u64;
                for r in 0..h {
                    let row = &luma[(y + r) * stride + x..][..w];
                    let mrow = &map[r * w..][..w];
                    for c in 0..w {
                        pal_sad += u64::from(row[c].abs_diff(colors[usize::from(mrow[c])]));
                    }
                }
                if pal_sad.saturating_add((PALETTE_COLORS as u64) * 24) < intra_sad {
                    choice.modes = IntraModes {
                        palette: Some(pal),
                        ..IntraModes::DC
                    };
                    picked_satd = Some(pal_sad.saturating_add((PALETTE_COLORS as u64) * 16));
                }
            }
        }
    }

    if choice.modes.palette.is_none()
        && (inputs.preset.fsc || inputs.preset.idtx_intra)
        && syntax.fsc_allowed(leaf)
        && best_satd
            > area
                * if inputs.level >= 2 && syntax.inter_frame() {
                    8
                } else {
                    2
                }
        && (inputs.level < 2
            || !syntax.inter_frame()
            || (inputs.context.frame != FrameKind::Leaf && w.max(h) <= 16))
    {
        let dct_modes = choice.modes;
        let fsc_modes = IntraModes {
            fsc: true,
            ..dct_modes
        };
        if inputs.level >= 2 {
            let fast_eval = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes,
                             samples: &mut Vec<u16>|
             -> Option<(bool, u64)> {
                let blocks = syntax.plan_leaf(leaf, modes).ok()?;
                let tx = blocks.first().copied().filter(|t| t.plane == 0)?;
                syntax.predict_into(0, samples).ok()?;
                let prev_cand = coder.candidate;
                coder.candidate = true;
                let coded = coder.code(syntax, &tx, samples);
                coder.candidate = prev_cand;
                let d = coded.ok()?;
                let mut nz = 0u64;
                let mut mag = 0u64;
                for &v in &d.levels {
                    if v != 0 {
                        nz += 1;
                        mag += u64::from(v.unsigned_abs());
                    }
                }
                Some((d.levels.is_empty(), nz * 6 + mag))
            };
            if let Some((dct_empty, c_dct)) = fast_eval(syntax, coder, dct_modes, samples)
                && !dct_empty
                && let Some((_, c_fsc)) = fast_eval(syntax, coder, fsc_modes, samples)
                && c_fsc.saturating_add(4) < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        } else {
            let eval_mode = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes,
                             samples: &mut Vec<u16>|
             -> Option<u128> {
                let blocks = syntax.plan_leaf(leaf, modes).ok()?;
                let tx = blocks.first().copied().filter(|t| t.plane == 0)?;
                syntax.predict_into(0, samples).ok()?;
                let d = coder.code(syntax, &tx, samples).ok()?;
                coder.luma_cost(syntax, &tx, samples, &d.levels).ok()?
            };
            if let (Some(c_dct), Some(c_fsc)) = (
                eval_mode(syntax, coder, dct_modes, samples),
                eval_mode(syntax, coder, fsc_modes, samples),
            ) && c_fsc < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        }
    }
    Ok(picked_satd)
}

fn score_intra_modes(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    lambda: Lambda,
    leaf: &LeafBlock,
    modes_list: &[IntraMode],
    sad_shortlist: bool,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, u64)> {
    let (w, h) = leaf.dimensions()?;
    let size = (w.ilog2(), h.ilog2());
    let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let fast_edges = syntax.fast_luma_intra_edges(leaf)?;
    let (luma, stride, ..) = coder.source.luma();
    let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
    let dims = BlockDims::new(w, h).ok();

    let mut best: Option<(u64, u64, u32, IntraModes)> = None;
    if sad_shortlist
        && let (Some(edges), Some(dims)) = (fast_edges.as_ref(), dims)
        && modes_list.len() > 2
    {
        let mut ranked = [(u64::MAX, IntraMode::Dc, 2u32); 13];
        let mut rlen = 0usize;
        for &y_mode in modes_list {
            if edges.predict_luma(y_mode, 0, samples)? {
                let sad =
                    u64::from(kernels().sad(&luma[y * stride + x..], stride, samples, w, dims));
                let est_bits = match y_mode {
                    IntraMode::Dc => 2u32,
                    IntraMode::Vertical | IntraMode::Horizontal => 3,
                    _ => 5,
                };
                let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
                ranked[rlen] = (
                    sad.saturating_add((rate_scale >> 1) * bit_sad),
                    y_mode,
                    est_bits,
                );
                rlen += 1;
            }
        }
        let top_k = if modes_list.len() > 5 { 2 } else { 1 }.min(rlen);
        if top_k > 0 {
            ranked[..rlen].sort_unstable_by_key(|&(s, ..)| s);
            for &(_, y_mode, est_bits) in &ranked[..top_k] {
                if edges.predict_luma(y_mode, 0, samples)? {
                    let satd = kernels().satd(&luma[y * stride + x..], stride, samples, w, dims);
                    let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
                    let score = satd.saturating_add(rate_scale * bit_sad);
                    let modes = IntraModes {
                        y_mode,
                        ..IntraModes::DC
                    };
                    if best.is_none_or(|(b, ..)| score < b) {
                        best = Some((score, satd, est_bits, modes));
                    }
                }
            }
            if let Some((_, satd, bits, winner)) = best {
                return Ok((
                    LeafChoice::largest(winner),
                    rd_from_satd(lambda, satd, size, bits),
                    satd,
                ));
            }
        }
    }
    for &y_mode in modes_list {
        let satd = if let (Some(edges), Some(dims)) = (fast_edges.as_ref(), dims)
            && edges.predict_luma(y_mode, 0, samples)?
        {
            kernels().satd(&luma[y * stride + x..], stride, samples, w, dims)
        } else {
            if fast_edges.is_none()
                && modes_list.len() > 4
                && !matches!(
                    y_mode,
                    IntraMode::Dc | IntraMode::Vertical | IntraMode::Horizontal | IntraMode::Paeth
                )
            {
                continue;
            }
            let modes = IntraModes {
                y_mode,
                ..IntraModes::DC
            };
            let Ok(satd) = intra_luma_satd(syntax, coder, leaf, modes, samples) else {
                continue;
            };
            satd
        };
        let modes = IntraModes {
            y_mode,
            ..IntraModes::DC
        };
        let est_bits = match y_mode {
            IntraMode::Dc => 2u32,
            IntraMode::Vertical | IntraMode::Horizontal => 3,
            _ => 5,
        };
        let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
        let score = satd.saturating_add(rate_scale * bit_sad);
        if best.is_none_or(|(b, ..)| score < b) {
            best = Some((score, satd, est_bits, modes));
        }
    }
    let (_, satd, bits, winner) = best.ok_or(TileWriterError::Shape("no intra mode"))?;
    Ok((
        LeafChoice::largest(winner),
        rd_from_satd(lambda, satd, size, bits),
        satd,
    ))
}

fn intra_luma_satd(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    modes: IntraModes,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<u64> {
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let mut satd = 0u64;
    for (index, tx) in blocks.iter().enumerate() {
        if tx.plane == 0 {
            syntax.predict_into(index, samples)?;
            satd += coder.source.satd(tx, samples)?;
        }
    }
    Ok(satd)
}

fn best_chroma_mode(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
    fast_chroma: bool,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<ChromaMode> {
    let mut candidates = [ChromaMode::Intra(IntraMode::Dc); 4];
    let mut len = 1usize;
    let inter_fast = fast_chroma && syntax.inter_frame();
    let small_chroma = leaf.dimensions().is_ok_and(|(w, h)| w.max(h) < 32);
    if fast_chroma && !small_chroma && syntax.inter_frame() && !coder.fast_zero_cache.is_screen() {
        return Ok(ChromaMode::Intra(IntraMode::Dc));
    }
    let allow_cfl = syntax.cfl_allowed(leaf);
    if !inter_fast && base.y_mode != IntraMode::Dc {
        candidates[len] = ChromaMode::Intra(base.y_mode);
        len += 1;
    } else if !fast_chroma {
        candidates[len] = ChromaMode::Intra(IntraMode::Smooth);
        len += 1;
    }
    if allow_cfl {
        candidates[len] = ChromaMode::CflDerived;
        len += 1;
    } else if inter_fast && base.y_mode != IntraMode::Dc {
        candidates[len] = ChromaMode::Intra(base.y_mode);
        len += 1;
    }
    let uv_area = if leaf.has_chroma() {
        let (lw, lh) = leaf.dimensions()?;
        ((lw >> 1) * (lh >> 1)).max(1) as u64
    } else {
        1
    };
    let mut luma_ready = leaf.chroma_part_luma().is_some();
    let mut best = (u64::MAX, ChromaMode::Intra(IntraMode::Dc));
    for (cand_idx, &uv_mode) in candidates[..len].iter().enumerate() {
        let modes = IntraModes { uv_mode, ..base };
        let Ok(blocks) = syntax.plan_leaf(leaf, modes) else {
            continue;
        };
        if uv_mode == ChromaMode::CflDerived && !luma_ready {
            for (index, tx) in blocks.iter().enumerate() {
                if tx.plane == 0 {
                    syntax.predict_into(index, samples)?;
                }
            }
            luma_ready = true;
        }
        let mut satd = 0u64;
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane > 0 {
                syntax.predict_into(index, samples)?;
                satd += coder.source.satd(tx, samples)?;
            }
        }
        if satd < best.0 {
            best = (satd, uv_mode);
        }
        if fast_chroma && cand_idx == 0 && satd <= uv_area.saturating_mul(3) {
            return Ok(uv_mode);
        }
    }
    Ok(best.1)
}

#[inline]
const fn single_inter_modes(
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
fn rd_from_satd(lambda: Lambda, satd: u64, size: (u32, u32), mode_bits_whole: u32) -> RdCost {
    RdCost {
        distortion: lambda.residual_estimate(satd, size),
        rate: Bits::whole(mode_bits_whole),
    }
}

/// [`PartitionSearch`] implementation for `fast_md = 1` (or `fast_md = 2` with
/// `fast_partition < 3`): estimates leaf RD costs via [`choose_leaf`] without
/// candidate transform/entropy trials.
struct FastPartitionCoder<'a, 'b> {
    syntax: &'a mut IntraTileSyntax,
    coder: &'a mut SourceResidualCoder<'b>,
    inputs: &'a FastMdInputs<'a>,
    lambda: Lambda,
    samples: Vec<u16>,
    luma_tree: HashMap<(usize, usize, usize, usize), Partition>,
    leaves: HashMap<(usize, usize, usize), Vec<(LeafBlock, LeafChoice)>>,
    coded: bool,
}

impl FastPartitionCoder<'_, '_> {
    fn record_luma(
        &mut self,
        node: PartitionNode,
        tree: &PartitionTree,
    ) -> crate::tile_writer::Result<()> {
        match tree {
            PartitionTree::Split { kind, children } => {
                self.luma_tree.insert(node_key(node)?, *kind);
                for (child, subtree) in self.syntax.children(node, *kind)?.into_iter().zip(children)
                {
                    self.record_luma(child, subtree)?;
                }
            }
            PartitionTree::Leaf(_) => {
                self.luma_tree.insert(node_key(node)?, Partition::None);
            }
            _ => {}
        }
        Ok(())
    }
}

impl PartitionSearch for FastPartitionCoder<'_, '_> {
    fn replays(&self, tree: &PartitionTree) -> bool {
        !self.syntax.intrabc_local_area()
            || tree.count_leaves(&|choice: &LeafChoice| choice.intrabc.is_some()) == 0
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

    fn key(&self, node: Self::Node) -> u64 {
        let (w, h) = node.dimensions().unwrap_or_default();
        (node.row4() as u64) << 40 | (node.col4() as u64) << 16 | (w as u64) << 8 | h as u64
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

    fn partitions(&self, node: Self::Node) -> crate::tile_writer::Result<Vec<Partition>> {
        let options = self.syntax.partition_options(node)?;
        if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
            return Ok(vec![implied]);
        }
        let mut allowed = Vec::with_capacity(PARTITIONS.len());
        for partition in PARTITIONS.into_iter().filter(|&p| options.allows(p)) {
            if codable_children(self.syntax, node, partition)? {
                allowed.push(partition);
            }
        }
        if node.is_chroma_part()
            && !self.luma_tree.is_empty()
            && self.inputs.preset.sdp_chroma_search == 0
        {
            let luma = node_key(node)
                .ok()
                .and_then(|k| self.luma_tree.get(&k).copied());
            let merges: Vec<Partition> = allowed
                .iter()
                .copied()
                .filter(|&p| p == Partition::None || Some(p) == luma)
                .collect();
            if !merges.is_empty() {
                return Ok(merges);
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
        let leaf = self.syntax.leaf(node)?;
        let key = (leaf.row4(), leaf.col4(), leaf.block_size());
        if let Some(choice) = self.leaves.get(&key).and_then(|seen| {
            seen.iter()
                .find(|(block, _)| block.same_block(&leaf))
                .map(|&(_, choice)| choice)
        }) {
            let start = self.save(node, None)?;
            match self.code_leaf(node, choice) {
                Ok(rd_cost) => return Ok((rd_cost, choice)),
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
        let (mut choice, _, _) = choose_leaf(
            self.syntax,
            self.coder,
            self.lambda,
            self.inputs,
            &leaf,
            &mut self.samples,
        )?;
        self.coder.fast_zero_cache.clear_pending();
        if let Some(prediction) = choice.inter {
            choice.inter = Some(crate::tile_writer::snap_prediction(
                self.syntax,
                &leaf,
                prediction,
            )?);
        }
        let prev_cand = self.coder.candidate;
        self.coder.candidate = true;
        let rd_cost = self.code_leaf(node, choice);
        self.coder.candidate = prev_cand;
        let rd_cost = rd_cost?;
        let seen = self.leaves.entry(key).or_default();
        if let Some(entry) = seen.iter_mut().find(|(block, _)| block.same_block(&leaf)) {
            entry.1 = choice;
        } else {
            seen.push((leaf, choice));
        }
        Ok((rd_cost, choice))
    }

    fn leaf_coded(&self) -> bool {
        self.coded
    }

    fn code_leaf(
        &mut self,
        node: Self::Node,
        choice: LeafChoice,
    ) -> crate::tile_writer::Result<RdCost> {
        if !self.syntax.in_frame(node) {
            self.coded = false;
            return Ok(RdCost::default());
        }
        let leaf = self.syntax.leaf(node)?;
        let mut sink = RateSink::adapting();
        if self.inputs.level >= 2 {
            let (sx, sy) = self.coder.source.subsampling();
            let mut est = EstimateResidualCoder {
                coder: self.coder,
                lambda: self.lambda,
                chroma_lambda: self
                    .lambda
                    .for_chroma(self.inputs.preset.chroma_lambda_pct, sx, sy),
                psy_rd: self.inputs.preset.psy_rd,
                planes: 0..3,
                distortion: 0,
                coded: false,
            };
            let mut walk = Walk::trial(self.syntax, &mut sink);
            let blocks = walk.write_leaf(&leaf, choice, &mut est, 0..3)?;
            if choice.inter.is_some() || choice.intrabc.is_some() {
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
        let blocks = walk.write_leaf(&leaf, choice, self.coder, 0..3);
        self.coder.candidate = prev_cand;
        self.coder.scalar = prev_scalar;
        let blocks = blocks?;
        self.coded = walk.coded;
        let mut distortion = 0;
        for tx in &blocks {
            self.syntax.reconstruction_into(tx, &mut self.samples)?;
            distortion += self.coder.source.sse(tx, &self.samples)?;
        }
        Ok(RdCost {
            distortion,
            rate: sink.bits,
        })
    }

    fn trace_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        cost: Option<RdCost>,
        outcome: PartitionOutcome,
    ) -> Option<usize> {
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

impl SourceResidualCoder<'_> {
    /// The offered luma `types` of `tx`: the `keep` with the lowest
    /// [`Self::model_cost`] in symbol order, then the others in symbol order.
    pub(crate) fn model_order(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        types: &[TxType],
        keep: usize,
    ) -> core::result::Result<splot_core::tile::InlineVec<TxType, 16>, TileWriterError> {
        #[cfg(test)]
        tx_choice::record_tx_evals(types.len());
        let mut ranked = self.model_ranking(syntax, tx, prediction, types)?;
        let (best, rest) = ranked.split_at_mut(keep);
        best.sort_unstable_by_key(|&(_, index)| index);
        rest.sort_unstable_by_key(|&(_, index)| index);
        let mut ordered = splot_core::tile::InlineVec::empty(TxType::DctDct);
        for &(_, index) in &ranked {
            ordered
                .push(types[index])
                .ok_or(TileWriterError::Shape("more luma transform types than 16"))?;
        }
        Ok(ordered)
    }

    /// `(model cost, index)` of each of `types`, lowest cost first (ties in
    /// symbol order).
    pub(crate) fn model_ranking(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        types: &[TxType],
    ) -> core::result::Result<splot_core::tile::InlineVec<(u128, usize), 16>, TileWriterError> {
        let mut ranked = splot_core::tile::InlineVec::empty((0u128, 0usize));
        if types.is_empty() {
            return Ok(ranked);
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        let mut levels = core::mem::take(&mut self.pair[0]);
        syntax.set_scalar_trial(true);
        let found = self
            .source_residual(tx, prediction, &mut scratch[0])
            .and_then(|size| {
                for (index, &tx_type) in types.iter().enumerate() {
                    let tx = TransformBlock { tx_type, ..*tx };
                    let cost = self.model_cost(syntax, &tx, size, &mut scratch, &mut levels)?;
                    ranked
                        .push((cost.unwrap_or(u128::MAX), index))
                        .ok_or(TileWriterError::Shape("more luma transform types than 16"))?;
                }
                Ok(())
            });
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        self.scratch = scratch;
        self.pair[0] = levels;
        found?;
        ranked.sort_unstable();
        Ok(ranked)
    }

    /// Model cost in RDOQ units for one transform of the shared residual.
    fn model_cost(
        &self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        size: (u32, u32),
        [residual, coeffs, dequant]: &mut [Vec<i32>; 3],
        levels: &mut Vec<i32>,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let (params, forward) =
            self.forward_residual(tx, syntax, false, size, residual, (coeffs, None))?;
        let len = forward.coeff_width() * forward.coeff_height();
        let mut user_4x4 = [0u8; 16];
        let block = self.rdoq_block(tx, &params, &forward, &mut user_4x4)?;
        let lambda_q8 = self.coeff_lambda_q8(tx)?;
        let quantizer = block.quantizer(DEADZONE_ROUNDING_Q8).map_err(kernel)?;
        levels.resize(len, 0);
        if dequant.len() < len {
            dequant.resize(len, 0);
        }
        let dequant_slice = &mut dequant[..len];
        let (_, error) = kernels()
            .quantize_error(&quantizer, &coeffs[..len], levels, dequant_slice)
            .map_err(kernel)?;
        let parity = syntax.parity_hiding(tx);
        let moved = hide(
            parity,
            (&block, &coeffs[..len], lambda_q8),
            None::<&mut CdfCoeffRates>,
            (levels, dequant_slice),
        )?;
        let eob = eob(tx, levels)?;
        if eob > 0
            && syntax
                .inferred_luma_tx_type(tx, eob)?
                .is_some_and(|t| t != tx.tx_type)
        {
            return Ok(None);
        }
        let rate = block_rate(syntax, &mut RateSink::frozen(), tx, levels, false)?;
        if rate == Bits::IMPOSSIBLE {
            return Ok(None);
        }
        let error = u128::try_from((i128::from(error) << 16) + moved).unwrap_or(0);
        Ok(Some(error + u128::from(lambda_q8) * u128::from(rate.0)))
    }

    /// The secondary transform of the first `sets` sets whose outputs keep the
    /// most energy of the primary coefficients of `tx`.
    pub(crate) fn ist_choice(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        sets: u8,
    ) -> core::result::Result<Ist, TileWriterError> {
        let sets = sets.min(syntax.ist_sets(tx)?);
        let mut scratch = core::mem::take(&mut self.scratch);
        let [residual, coeffs, work] = &mut scratch;
        let found = self.forward(
            tx,
            syntax,
            syntax.uses_tcq(tx),
            prediction,
            residual,
            coeffs,
        );
        let mut best = (0, Ist::OFF);
        if let Ok((_, forward)) = &found {
            let len = forward.coeff_width() * forward.coeff_height();
            if work.len() < len {
                work.resize(len, 0);
            }
            for set in 0..sets {
                for sec_tx_type in 1..=3 {
                    let ist = Ist { sec_tx_type, set };
                    let Some(params) =
                        syntax.secondary_transform(&TransformBlock { ist, ..*tx })?
                    else {
                        continue;
                    };
                    let layout = secondary_transform_layout(&params)?;
                    work[..len].copy_from_slice(&coeffs[..len]);
                    kernels()
                        .forward_ist(&layout, &mut work[..len])
                        .map_err(kernel)?;
                    let energy: u64 = layout.inputs[..layout.n]
                        .iter()
                        .map(|&pos| u64::from(work[usize::from(pos)].unsigned_abs()).pow(2))
                        .sum();
                    if energy > best.0 {
                        best = (energy, ist);
                    }
                }
            }
        }
        self.scratch = scratch;
        found?;
        Ok(best.1)
    }

    /// `D + lambda * R` of luma block `tx` coded as `levels`, from its exact
    /// reconstruction and the frozen CDF rows; `None` when the decoder would
    /// infer another type for the levels.
    pub(crate) fn luma_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        levels: &[i32],
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let eob = eob(tx, levels)?;
        if eob > 0
            && syntax
                .inferred_luma_tx_type(tx, eob)?
                .is_some_and(|t| t != tx.tx_type)
            || tx.ist != Ist::OFF && !syntax.ist_coded(tx, eob)?
        {
            return Ok(None);
        }
        let distortion = if eob == 0 {
            self.source.sse(tx, prediction)?
        } else {
            tx_choice::reconstruct(
                syntax,
                prediction,
                tx,
                levels,
                (self.qindex, self.bit_depth),
                &mut self.recon,
            )?;
            self.source.sse(tx, &self.recon.recon)?
        };
        let cost = RdCost {
            distortion,
            rate: block_rate(syntax, &mut RateSink::frozen(), tx, levels, false)?,
        };
        Ok(Some(cost.cost(self.lambda)))
    }
}
