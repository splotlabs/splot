// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast mode decision (`fast_md = 1..=2`): SATD-and-rate leaf selection
//! without candidate trial coding, and single-pass direct coding when combined
//! with `fast_partition >= 3`.

mod intra;
mod partition;
mod residual_model;
mod staged;
mod zero;

use intra::{
    INTER_INTRA_MODES, best_chroma_mode, choose_intra_leaf, maybe_pick_screen_intra,
    score_intra_modes, try_intrabc_leaf,
};
use partition::{FastLevels, select_fast_levels};

use crate::mode_decision::estimate_search::EstimateResidualCoder;
use crate::mode_decision::two_pass_partition;
pub(crate) use staged::choose_leaf_shortlist;
pub(crate) use zero::FastZeroCache;

use std::collections::HashMap;
use std::sync::Arc;

use splot_recon::{BitDepth, InterpolationFilter, secondary_transform_layout};

use crate::coded_state::{IntraCells, intra_leaves};
use crate::encoder_syntax::{
    CompoundMode, CompoundModes, CompoundType, IntraMode, IntraTileSyntax, Ist, LeafBlock,
    MotionVector, PartitionNode, RowReferences, SyntaxSnapshot, TransformBlock, TxPartition,
    TxType,
};
use crate::error::{Error, Result, coding};
use crate::headers::EncoderSegmentation;
use crate::hme::FrameMotion;
use crate::intra_frame::{
    DEADZONE_ROUNDING_Q8, SourceResidualCoder, codable_children, hide, kernel,
};
use crate::kernels::kernels;
use crate::loop_filter::{CodedTile, FrameDecisions};
use crate::motion_search::MotionSearch;
use crate::preset::{FrameKind, PresetContext, PresetParams};
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, block_rate};
use crate::rd::partition::{
    PartitionMemo, PartitionSearch, search_guided_with_memo, select_first_pass_levels,
};
use crate::rd::{Bits, Lambda, RdCost};
#[cfg(feature = "search-observer")]
use crate::study::{Metric, Stage};
use crate::tile_writer::coeffs::eob;
use crate::tile_writer::{
    InterMode, InterModes, InterPrediction, KeyFrameTileWriter, LeafChoice, PARTITIONS, Partition,
    PartitionTree, SuperblockDecision, TileWriterError, Walk, snap_mv,
};
use crate::trace::PartitionOutcome;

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
#[allow(clippy::too_many_arguments, reason = "borrows the state in parts")]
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

/// The partition tree of the superblock at `root`, searched at `inputs.level`
/// (when single-pass direct coding is inactive).
pub(crate) fn search_superblock(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    root: PartitionNode,
) -> core::result::Result<PartitionTree, TileWriterError> {
    if inputs.level == 0 {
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
    if !walk.syntax.inter_frame()
        && !is_chroma_sdp
        && partition != Partition::None
        && state.inputs.preset.palette
        && state.inputs.preset.fsc
        && let Ok((nw, nh)) = node.dimensions()
        && nw == nh
        && nw <= 32
        && (u32::from(state.inputs.preset.min_block_log2.at(state.inputs.context))
            ..=u32::from(state.inputs.preset.max_block_log2))
            .contains(&nw.ilog2())
        && options.allows(Partition::None)
        && codable_children(walk.syntax, node, Partition::None)?
        && partition::is_flat_screen_luma(
            state.coder.source.luma(),
            (node.col4() * 4, node.row4() * 4, nw, nh),
            if state.coder.qindex >= 128 { 2 } else { 0 },
        )
    {
        partition = Partition::None;
    }
    if walk.syntax.inter_frame()
        && !is_chroma_sdp
        && partition != Partition::None
        && let Ok((nw, nh)) = node.dimensions()
        && nw == nh
    {
        let min_l2 = u32::from(state.inputs.preset.min_block_log2.at(state.inputs.context));
        let max_l2 = u32::from(state.inputs.preset.max_block_log2);
        let screen = state.inputs.preset.palette || state.inputs.preset.fsc;
        let max_zero_sad = if state.inputs.level < 2 {
            Some(if screen { 0 } else { (nw * nh) as u64 / 4 })
        } else if screen {
            Some(0)
        } else if state.coder.qindex >= 112 {
            Some((nw * nh) as u64 / 6)
        } else if state.coder.qindex >= 96 && nw <= 32 {
            Some((nw * nh) as u64 / 12)
        } else {
            None
        };
        if let Some(max_zero_sad) = max_zero_sad
            && (state.inputs.level < 2 || nw <= 64)
            && (min_l2..=max_l2).contains(&nw.ilog2())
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
        let is_screen =
            state.inputs.preset.palette || state.inputs.preset.fsc || state.coder.intrabc.is_some();
        let mut screen_buf = ([LeafChoice::DC; 3], 0usize);
        let (mut choice, _, luma_satd) = choose_leaf_candidates(
            walk.syntax,
            state.coder,
            state.lambda,
            state.inputs,
            &leaf,
            state.samples,
            (state.inputs.level >= 2 && is_screen && !is_chroma_sdp).then_some(&mut screen_buf),
        )?;
        let (screen_cands, screen_len) = screen_buf;
        if screen_len >= 2 {
            choice = pick_screen_leaf_rd(
                walk.syntax,
                state,
                node,
                &leaf,
                &screen_cands[..screen_len],
                choice,
            )?;
        }
        #[cfg(feature = "search-observer")]
        {
            state.coder.work.choice(Stage::Selected, choice);
            state.coder.work.choice(Stage::Written, choice);
        }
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

#[inline(never)]
fn pick_screen_leaf_rd(
    syntax: &mut IntraTileSyntax,
    state: &mut SinglePassWalk<'_, '_>,
    node: PartitionNode,
    leaf: &LeafBlock,
    cands: &[LeafChoice],
    fallback: LeafChoice,
) -> crate::tile_writer::Result<LeafChoice> {
    state.coder.fast_zero_cache.clear_pending();
    let start = syntax.snapshot(node)?;
    let prev_cand = state.coder.candidate;
    let prev_scalar = state.coder.scalar;
    state.coder.candidate = true;
    state.coder.scalar = true;
    let mut best_rd: Option<(u128, LeafChoice)> = None;
    for (idx, &cand) in cands.iter().enumerate() {
        if idx > 0 {
            syntax.restore(&start)?;
        }
        let mut sink = RateSink::adapting();
        let mut trial = Walk::trial(syntax, &mut sink);
        #[cfg(feature = "search-observer")]
        state.coder.work.choice(Stage::Tried, cand);
        if let Ok(blocks) = trial.write_leaf(leaf, cand, state.coder, 0..3) {
            #[cfg(feature = "search-observer")]
            state.coder.work.choice(Stage::Scored, cand);
            let mut distortion = 0u64;
            for tx in &blocks {
                if syntax.reconstruction_into(tx, state.samples).is_ok()
                    && let Ok(sse) = state.coder.source.sse(tx, state.samples)
                {
                    distortion += sse;
                }
            }
            let cost = RdCost {
                distortion,
                rate: sink.bits,
            }
            .cost(state.lambda);
            if best_rd.is_none_or(|(b, _)| cost < b) {
                best_rd = Some((cost, cand));
            }
        }
    }
    state.coder.candidate = prev_cand;
    state.coder.scalar = prev_scalar;
    syntax.restore(&start)?;
    Ok(best_rd.map_or(fallback, |(_, best_c)| best_c))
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

/// Picks the winning [`LeafChoice`], its estimated RD cost, and optional full-block
/// luma SATD for `leaf` without running transform/quantize/entropy trials.
#[inline(never)]
pub(crate) fn choose_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, Option<u64>)> {
    choose_leaf_candidates(syntax, coder, lambda, inputs, leaf, samples, None)
}

fn choose_leaf_candidates(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
    screen_cands: Option<&mut ([LeafChoice; 3], usize)>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, Option<u64>)> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let inter_ok = syntax.inter_frame()
        && syntax.inter_allowed(leaf)
        && (inputs.preset.large_inter || w.max(h) <= 64);

    #[cfg(feature = "search-observer")]
    coder.work.block(
        syntax,
        leaf,
        inputs.preset.palette,
        inter_ok && inputs.motion.is_some(),
    );
    if inter_ok && let Some(motion) = inputs.motion {
        return choose_inter_leaf(
            syntax,
            coder,
            lambda,
            inputs,
            leaf,
            rect,
            motion,
            samples,
            screen_cands,
        );
    }

    let (choice, cost) = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, samples)?;
    if let Some((buf, len)) = screen_cands {
        buf[0] = choice;
        *len = 1;
    }
    Ok((choice, cost, None))
}

/// Fast inter leaf selection: `SkipMode`, `GLOBALMV`, `NEARMV`, `NEWMV` (`ref 0`,
/// plus secondary references when allowed), and intra gate when inter SATD is high.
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
    samples: &mut Vec<u16>,
    mut screen_cands: Option<&mut ([LeafChoice; 3], usize)>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, Option<u64>)> {
    type FastInterCandidate = (u64, u64, u32, LeafChoice, Option<(usize, MotionVector)>);
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let (_, _, w, h) = rect;
    let eval_filter = InterpolationFilter::EightTap;
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let area = (w * h) as u64;
    let size = (w.ilog2(), h.ilog2());
    let zero_mvd_pruning_bound = rate_scale * motion.bits_cost(Bits::whole(5));

    let is_base = inputs.context.frame == FrameKind::Base;
    let sad_rank = false;
    let sad_only = false;
    let rank_scale = if sad_rank { 3 } else { rate_scale };
    let rank_pruning_bound = rank_scale * motion.bits_cost(Bits::whole(5));
    let mut best: Option<FastInterCandidate> = None;
    let mut best_is_sad = sad_rank;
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

    if !sad_rank && (inputs.level < 2 || screen_tools) && syntax.skip_mode_allowed(leaf) {
        let pred = InterPrediction::SkipMode { drl: 0 };
        if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
            && let Some(refs) = syntax.skip_mode_refs(leaf)
        {
            let lists = [(refs.0, mvs[0]), (refs.1, mvs[1])];
            let score = motion.prediction_satd(syntax, &lists, eval_filter, rect)?;
            let choice = LeafChoice::inter(pred);
            consider(&mut best, score, 2, 0, choice, None);
            let skip_thresh = if inputs.level >= 2 && !screen_tools {
                area >> 1
            } else if inputs.context.frame == FrameKind::Leaf {
                area
            } else {
                0
            };
            if score == 0
                || (score <= skip_thresh
                    && score.saturating_add(rate_scale * motion.bits_cost(Bits::whole(2)))
                        <= zero_mvd_pruning_bound / 2)
                || (inputs.level >= 2 && !screen_tools && score <= skip_thresh)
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
    let mut best_sad = u64::MAX;
    if let Some(mvs) = ref0_mvs.as_ref() {
        let near_cap = 2;
        let mut early_zero_score = None;
        for (drl, &mv) in mvs.near.iter().take(near_cap).enumerate() {
            if drl > 0
                && inputs.level >= 2
                && !is_base
                && best.is_some_and(|(_, d, ..)| d <= if best_is_sad { area } else { area * 2 })
            {
                break;
            }
            let modes = single_inter_modes(0, InterMode::Near, drl, MotionVector::default());
            let cand_sad = if inputs.level >= 2 && (drl == 0 || !sad_rank) {
                motion.mv_sad(syntax, 0, rect, mv)?
            } else {
                u64::MAX
            };
            if drl > 0
                && inputs.level >= 2
                && !sad_rank
                && best_sad != u64::MAX
                && cand_sad > best_sad
            {
                continue;
            }
            let bits = 3 + drl as u32;
            let (score, near_sad) = eval_single_mv_sad(syntax, 0, mv, false)?;
            let sad_val = if near_sad != u64::MAX {
                near_sad
            } else {
                cand_sad
            };
            if drl == 0 && score == 0 {
                let choice = LeafChoice::inter(InterPrediction::Single(modes));
                return Ok((choice, rd_from_satd(lambda, score, size, 3), Some(score)));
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
            if (drl == 0 || best.is_some_and(|(c, ..)| c < prev_best_cost)) && sad_val != u64::MAX {
                best_sad = sad_val;
            }
            if drl == 0 {
                early_zero_score = Some(score);
            }
        }
        if inputs.level >= 2
            && !screen_tools
            && syntax.skip_mode_allowed(leaf)
            && best.is_none_or(|(_, d, ..)| is_base || d > (area >> 1))
        {
            let pred = InterPrediction::SkipMode { drl: 0 };
            if let Ok(mvs) = syntax.inter_mvs(leaf, pred)
                && let Some(refs) = syntax.skip_mode_refs(leaf)
            {
                let s0 = motion.mv_sad(syntax, refs.0, rect, mvs[0])?;
                let s1 = motion.mv_sad(syntax, refs.1, rect, mvs[1])?;
                let sad_cap = if best_sad != u64::MAX {
                    best_sad.saturating_add(best_sad >> 2)
                } else {
                    best.map_or(u64::MAX, |(_, d, ..)| d.saturating_add(d >> 1))
                };
                if s0.min(s1) <= sad_cap {
                    let satd = motion.prediction_satd(
                        syntax,
                        &[(refs.0, mvs[0]), (refs.1, mvs[1])],
                        eval_filter,
                        rect,
                    )?;
                    let score = if best_is_sad { (satd * 3) >> 2 } else { satd };
                    let choice = LeafChoice::inter(pred);
                    let prev_c = best.map_or(u64::MAX, |(c, ..)| c);
                    consider(&mut best, score, 2, 0, choice, None);
                    if best.is_some_and(|(c, ..)| c < prev_c) {
                        best_is_sad = false;
                        if let Some((bc, _, bb, bch, bsing)) = best {
                            best = Some((bc, satd, bb, bch, bsing));
                        }
                    }
                    if satd <= (area >> 1) {
                        let est = rd_from_satd(lambda, satd, size, 2);
                        return Ok((choice, est, Some(satd)));
                    }
                }
            }
        }
        let skip_dup_global = inputs.level >= 2
            && (mvs.near.iter().take(near_cap).any(|&n| n == mvs.global)
                || (!is_base
                    && best
                        .is_some_and(|(_, d, ..)| d <= if best_is_sad { area } else { area * 2 })));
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

        let max_early_dist = if best_is_sad {
            if !is_base {
                area >> 2
            } else if coder.qindex < 96 {
                area >> 1
            } else {
                area
            }
        } else if !is_base {
            if screen_tools {
                area >> 2
            } else if coder.qindex >= 96 {
                area.saturating_mul(3) >> 1
            } else {
                area
            }
        } else if coder.qindex < 96 {
            area >> 1
        } else {
            area
        };
        if let Some((best_cost, best_dist, best_bits, choice, _)) = best
            && early_zero_score.is_some()
            && (best_dist <= max_early_dist
                || (inputs.level >= 2 && !screen_tools && !is_base && best_sad <= area))
            && ((inputs.context.frame == FrameKind::Leaf && best_cost <= rank_pruning_bound / 2)
                || inputs.level >= 2)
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
            inputs.level >= 2 && screen_tools && best.is_some_and(|(_, d, ..)| d <= (area >> 2));
        #[cfg(feature = "search-observer")]
        if !skip_screen_me {
            coder.work.add(Metric::MotionSearch, 1);
        }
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
            && ((best_sad != u64::MAX && found_sad > best_sad.saturating_add(best_sad >> 4))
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
            && dist == 0
        {
            return Ok((choice, rd_from_satd(lambda, dist, size, bits), Some(dist)));
        }
    }

    let max_extra_refs = if inputs.level >= 2 {
        let q_noise = u64::from(coder.qindex / 64);
        let keep_thresh = area.saturating_mul(if is_base {
            if has_future { 2 } else { 3 }
        } else if screen_tools && coder.qindex >= 144 {
            8
        } else {
            4
        });
        if !is_base
            && ((screen_tools
                && best.is_some_and(|(_, dist, ..)| dist <= area.saturating_mul(5 + q_noise)))
                || (!screen_tools
                    && best.is_some_and(|(_, dist, ..)| dist <= area.saturating_mul(4))))
        {
            1
        } else if best.is_none_or(|(_, dist, ..)| dist > keep_thresh) {
            3
        } else if !screen_tools {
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
                && ref_frame == 1
                && !screen_tools
                && !sad_rank
                && best.is_none_or(|(_, d, ..)| {
                    let mult = if best_is_sad {
                        4
                    } else if is_base {
                        5
                    } else {
                        6
                    };
                    d > area.saturating_mul(mult)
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
            if !(inputs.level >= 2 && !is_base && best.is_some_and(|(_, d, ..)| d <= area * 2)) {
                #[cfg(feature = "search-observer")]
                coder.work.add(Metric::MotionSearch, 1);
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
    let upgrade_best_to_satd = |syntax: &mut IntraTileSyntax,
                                best: &mut Option<FastInterCandidate>,
                                best_is_sad: &mut bool|
     -> crate::tile_writer::Result<()> {
        if *best_is_sad && !sad_only {
            if let Some((_, _, bits, choice, Some((rf, mv)))) = *best {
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
                *best = Some((satd_cost, satd, bits, choice, Some((rf, mv))));
                *best_is_sad = false;
            } else if let Some((
                _,
                _,
                bits,
                choice @ LeafChoice {
                    inter: Some(pred @ InterPrediction::SkipMode { .. }),
                    ..
                },
                None,
            )) = *best
                && let Ok(mvs) = syntax.inter_mvs(leaf, pred)
                && let Some(refs) = syntax.skip_mode_refs(leaf)
            {
                let satd = motion.prediction_satd(
                    syntax,
                    &[(refs.0, mvs[0]), (refs.1, mvs[1])],
                    eval_filter,
                    rect,
                )?;
                let satd_cost =
                    satd.saturating_add(rate_scale * motion.bits_cost(Bits::whole(bits)));
                *best = Some((satd_cost, satd, bits, choice, None));
                *best_is_sad = false;
            }
        }
        Ok(())
    };
    let has_compound = inputs.preset.compound_candidates > 0
        && (inputs.context.frame == FrameKind::Leaf || has_future)
        && ref_count >= 2
        && bru_ref != Some(0)
        && bru_ref != Some(1)
        && syntax.compound_allowed(leaf);

    if has_compound
        && (inputs.level < 2 || (!screen_tools && !sad_only && !motion.skips_compound(rect)))
        && !(inputs.level >= 2 && screen_tools && !is_base)
        && best.is_some_and(|(_, d, ..)| {
            if inputs.level == 1 {
                d > area
            } else if is_base {
                d > area.saturating_mul(3)
            } else {
                d > area.saturating_mul(6)
            }
        })
    {
        upgrade_best_to_satd(syntax, &mut best, &mut best_is_sad)?;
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
        let try_drl = inputs.level == 1
            || (is_base && best.is_some_and(|(_, dist, ..)| dist > area.saturating_mul(5)));
        let try_comp_new = inputs.level == 1
            || is_base
            || best.is_some_and(|(_, dist, ..)| dist > area.saturating_mul(5));
        let mut try_comp = |comp: InterPrediction, bits: u32| -> crate::tile_writer::Result<()> {
            if let Ok(mvs) = syntax.inter_mvs(leaf, comp) {
                if inputs.level >= 2 && best_sad != u64::MAX {
                    let s0 = motion.mv_sad(syntax, 0, rect, mvs[0])?;
                    let s1 = motion.mv_sad(syntax, 1, rect, mvs[1])?;
                    if s0.min(s1) > best_sad.saturating_add(best_sad >> 1) {
                        return Ok(());
                    }
                }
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
        if try_drl {
            for drl in [[0, 1], [1, 0]] {
                try_comp(
                    InterPrediction::Compound(CompoundModes { drl, ..base_comp }),
                    5,
                )?;
            }
        }
        if inputs.level == 1 || is_base {
            try_comp(
                InterPrediction::Compound(CompoundModes {
                    mode: CompoundMode::GlobalGlobal,
                    ..base_comp
                }),
                4,
            )?;
        }
        if let Some((rf, mv)) = single_new
            && try_comp_new
        {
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

    let ibc_thresh = area.saturating_mul(if screen_tools {
        0
    } else if best_is_sad {
        if inputs.context.frame == FrameKind::Leaf {
            3
        } else {
            2
        }
    } else if inputs.level >= 2 {
        if inputs.context.frame == FrameKind::Leaf {
            10
        } else {
            7
        }
    } else {
        1
    });
    if let Some((buf, len)) = screen_cands.as_deref_mut()
        && let Some((_, _, _, inter_choice, _)) = best
    {
        buf[*len] = inter_choice;
        *len += 1;
    }

    if (inputs.level < 2 || screen_tools || coder.qindex < 160)
        && best.is_none_or(|(_, d, ..)| d > ibc_thresh)
        && let Some((ibc_choice, ibc_cost, ibc_sse)) = try_intrabc_leaf(
            syntax,
            coder,
            inputs,
            leaf,
            best.map_or(u64::MAX, |(_, d, ..)| d),
        )
    {
        if let Some((buf, len)) = screen_cands
            && *len < buf.len()
            && best.is_none_or(|(_, d, ..)| ibc_sse <= d.saturating_mul(2).saturating_add(area))
        {
            buf[*len] = ibc_choice;
            *len += 1;
        }
        upgrade_best_to_satd(syntax, &mut best, &mut best_is_sad)?;
        if ibc_sse == 0
            || (screen_cands.is_none()
                && best.is_none_or(|(_, d, bits, ..)| {
                    ibc_cost.cost(lambda) < rd_from_satd(lambda, d, size, bits).cost(lambda)
                }))
        {
            return Ok((ibc_choice, ibc_cost, None));
        }
    }

    let intra_satd_floor = if screen_tools {
        if inputs.level >= 2 {
            if is_base { area >> 1 } else { area }
        } else {
            area.saturating_mul(2).max(zero_mvd_pruning_bound)
        }
    } else if inputs.level >= 2 {
        if best_is_sad {
            area.saturating_mul((if !is_base { 6 } else { 3 }) + u64::from(coder.qindex / 32))
                .max(rank_pruning_bound)
        } else {
            let base_mult = if !is_base { 12 } else { 5 };
            area.saturating_mul(base_mult + u64::from(coder.qindex / 32))
                .max(zero_mvd_pruning_bound)
        }
    } else {
        area.saturating_mul(6).max(zero_mvd_pruning_bound)
    };
    let need_intra = best.is_none_or(|(_, score, ..)| score > intra_satd_floor);
    if can_intra && need_intra {
        let intra_modes: &[IntraMode] = if inputs.level >= 2 {
            if is_base {
                &INTER_INTRA_MODES[..4]
            } else {
                &INTER_INTRA_MODES[..3]
            }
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
        if leaf.has_chroma()
            && intra_choice.modes.palette.is_none()
            && (screen_tools || inputs.level < 2 || is_base)
        {
            intra_choice.modes.uv_mode = best_chroma_mode(
                syntax,
                coder,
                leaf,
                intra_choice.modes,
                inputs.level >= 2,
                samples,
            )?;
        }
        if let Some((buf, len)) = screen_cands
            && *len < buf.len()
            && (intra_choice.modes.palette.is_some()
                || best.is_none_or(|(_, d, ..)| {
                    intra_satd <= d.saturating_mul(2).saturating_add(area)
                }))
        {
            buf[*len] = intra_choice;
            *len += 1;
        }
        upgrade_best_to_satd(syntax, &mut best, &mut best_is_sad)?;
        let intra_rate_sad = rate_scale * motion.bits_cost(Bits::whole(6));
        let intra_total = intra_satd.saturating_add(intra_rate_sad);
        let inter_beats = best.is_some_and(|(b_cost, ..)| b_cost <= intra_total);
        if !inter_beats {
            if leaf.has_chroma()
                && intra_choice.modes.palette.is_none()
                && !screen_tools
                && inputs.level >= 2
                && !is_base
            {
                intra_choice.modes.uv_mode =
                    best_chroma_mode(syntax, coder, leaf, intra_choice.modes, true, samples)?;
            }
            return Ok((intra_choice, intra_cost, Some(intra_satd)));
        }
    }

    if let Some((_, satd, bits, choice, _)) = best {
        let satd_ret = Some(if best_is_sad {
            satd.saturating_add(satd >> 1)
        } else {
            satd
        });
        return Ok((choice, rd_from_satd(lambda, satd, size, bits), satd_ret));
    }
    let (choice, cost) = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, samples)?;
    Ok((choice, cost, None))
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

    #[inline(never)]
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
            let prev_cand = self.coder.candidate;
            self.coder.candidate = true;
            let rd = self.code_leaf(node, choice);
            self.coder.candidate = prev_cand;
            match rd {
                Ok(rd_cost) => {
                    #[cfg(feature = "search-observer")]
                    self.coder.work.add(Metric::Reused, 1);
                    return Ok((rd_cost, choice));
                }
                Err(
                    TileWriterError::Unsupported(_)
                    | TileWriterError::Syntax(
                        crate::encoder_syntax::EncoderSyntaxError::Unsupported(_),
                    ),
                ) => {
                    #[cfg(feature = "search-observer")]
                    self.coder.work.add(Metric::ReuseUnsupported, 1);
                    self.restore(&start)?;
                }
                Err(error) => return Err(error),
            }
        }
        let (rd_cost, choice) = if self.inputs.level == 1 {
            let (lw, lh) = leaf.dimensions()?;
            let area = (lw * lh) as u64;
            let (shortlist, count) = staged::choose_leaf_shortlist(
                self.syntax,
                self.coder,
                self.lambda,
                self.inputs,
                &leaf,
                &mut self.samples,
            )?;
            self.coder.fast_zero_cache.clear_pending();
            #[cfg(feature = "search-observer")]
            for &choice in &shortlist[..count] {
                self.coder.work.choice(Stage::Shortlisted, choice);
            }
            let tx_split = lw.min(lh) >= 8
                && self
                    .inputs
                    .preset
                    .tx_partition_search
                    .at(self.inputs.context);
            let mut start = (count > 1 || tx_split)
                .then(|| self.save(node, None))
                .transpose()?;
            let mut best: Option<(RdCost, LeafChoice, bool, Option<SyntaxSnapshot>)> = None;
            for (idx, &cand) in shortlist[..count].iter().enumerate() {
                if idx > 0
                    && let Some(ref saved) = start
                {
                    self.restore(saved)?;
                }
                let prev_cand = self.coder.candidate;
                self.coder.candidate = true;
                #[cfg(feature = "search-observer")]
                self.coder.work.choice(Stage::Tried, cand);
                let res = self.code_leaf(node, cand);
                self.coder.candidate = prev_cand;
                let rd = match res {
                    Ok(rd) => rd,
                    Err(
                        TileWriterError::Unsupported(_)
                        | TileWriterError::Syntax(
                            crate::encoder_syntax::EncoderSyntaxError::Unsupported(_),
                        ),
                    ) => {
                        #[cfg(feature = "search-observer")]
                        self.coder.work.add(Metric::Unsupported, 1);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                #[cfg(feature = "search-observer")]
                self.coder.work.choice(Stage::Scored, cand);
                let coded = self.coded;
                let better = best
                    .as_ref()
                    .is_none_or(|(b_rd, ..)| rd.cost(self.lambda) < b_rd.cost(self.lambda));
                #[cfg(feature = "search-observer")]
                if !coded && rd.distortion <= area {
                    self.coder.work.add(Metric::ResidualExit, count - idx - 1);
                }
                if !coded && rd.distortion <= area && better && idx == 0 {
                    best = Some((rd, cand, coded, None));
                    break;
                }
                if better {
                    let snap = if count > 1 || (coded && tx_split) {
                        Some(self.save(node, start.as_ref())?)
                    } else {
                        None
                    };
                    best = Some((rd, cand, coded, snap));
                }
                if !coded && rd.distortion <= area {
                    break;
                }
            }
            let (mut best_rd, mut best_choice, mut best_coded, mut best_snap) = best.ok_or(
                TileWriterError::Unsupported("no codable shortlist candidate"),
            )?;
            if best_coded
                && tx_split
                && (best_choice.inter.is_none()
                    || (self.inputs.preset.inter_tx_split > 0
                        && best_rd.distortion > area.saturating_mul(24)))
                && let Ok(parts) = self.syntax.luma_tx_partitions(&leaf)
                && let Some(&tx_part) = parts.iter().find(|&&p| p == TxPartition::Split)
            {
                let split_cand = LeafChoice {
                    tx_partition: tx_part,
                    ..best_choice
                };
                let saved = match start.take() {
                    Some(s) => s,
                    None => self.save(node, None)?,
                };
                self.restore(&saved)?;
                let prev_cand = self.coder.candidate;
                self.coder.candidate = true;
                let res = self.code_leaf(node, split_cand);
                self.coder.candidate = prev_cand;
                #[cfg(feature = "search-observer")]
                self.coder.work.trial(Metric::SplitTrial, split_cand, &res);
                if let Ok(rd) = res
                    && rd.cost(self.lambda) < best_rd.cost(self.lambda)
                {
                    best_rd = rd;
                    best_choice = split_cand;
                    best_coded = self.coded;
                    best_snap = Some(self.save(node, Some(&saved))?);
                }
            }
            if let Some(ref snap) = best_snap {
                self.restore(snap)?;
            }
            self.coded = best_coded;
            (best_rd, best_choice)
        } else {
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
            (rd_cost?, choice)
        };
        #[cfg(feature = "search-observer")]
        self.coder.work.choice(Stage::Selected, choice);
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

    #[inline(never)]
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
        #[cfg(feature = "search-observer")]
        self.coder.work.partition(outcome);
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
        #[cfg(feature = "search-observer")]
        if self.coder.work.active() {
            return true;
        }
        self.coder.trace.is_some()
    }
}
