// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-level TIP choices: `tip_global_wtd_index` (§ 5.18.2) and per-frame
//! `allow_tip_hole_fill` (§ 5.18.2, § 7.10.3).

use std::sync::Arc;

use crate::encoder_syntax::{IntraTileSyntax, Partition, PartitionNode, tile_count};
use crate::headers::FrameFilterParams;
use splot_core::headers::frame::FrameHeaderCore;

use crate::error::Result;
use crate::frame::SourceFrame;
use crate::gop::{FrameTools, GopFrame};
use crate::intra_frame::{CodedState, IntraFrameCoder, coding};
use crate::padded_source::PaddedSource;
use crate::tile_writer::{KeyFrameTileWriter, TileWriterError};

/// Probe block side in 4x4 units (64 samples).
const PROBE4: usize = 16;

/// Chooses `allow_tip_hole_fill` for `plan` at `weight` when
/// `tip_hole_fill_choose` is enabled.
///
/// Compares TIP luma prediction SSE across all legal in-frame blocks with
/// `allow_tip_hole_fill` disabled versus enabled and returns `true` only when
/// hole fill strictly lowers SSE (ties keep `false`).
#[cold]
#[inline(never)]
pub(crate) fn choose_tip_hole_fill(
    (coder, state): (&IntraFrameCoder, &CodedState),
    source: &SourceFrame,
    plan: &GopFrame,
    qindex: u32,
    tools: &FrameTools,
    probe_no_fill: &FrameHeaderCore,
    weight: u8,
) -> Result<bool> {
    let (sse_off, sse_on) = tip_hole_fill_sse(
        (coder, state),
        source,
        plan,
        qindex,
        tools,
        probe_no_fill,
        weight,
    )?;
    Ok(sse_on < sse_off)
}

/// Computes `(sse_off, sse_on)` of TIP luma prediction at `weight` for `plan`
/// with `allow_tip_hole_fill` disabled versus enabled.
#[cold]
#[inline(never)]
pub(crate) fn tip_hole_fill_sse(
    (coder, state): (&IntraFrameCoder, &CodedState),
    source: &SourceFrame,
    plan: &GopFrame,
    qindex: u32,
    tools: &FrameTools,
    probe_no_fill: &FrameHeaderCore,
    weight: u8,
) -> Result<(u64, u64)> {
    let weight = weight.min(7);
    let weights = weight..weight + 1;
    let mut padded = None;
    let off = probe_tip_sse(
        (coder, state),
        source,
        probe_no_fill,
        weights.clone(),
        false,
        &mut padded,
    )?;
    let mut fill_tools = *tools;
    if let Some(tip) = fill_tools.2.3.as_mut() {
        tip.weight = weight;
        tip.hole_fill = true;
    }
    let probe_fill = plan.header(
        &coder.sequence,
        &state.references,
        qindex,
        &FrameFilterParams::default(),
        fill_tools,
    )?;
    let on = probe_tip_sse(
        (coder, state),
        source,
        &probe_fill,
        weights,
        false,
        &mut padded,
    )?;
    Ok((off[usize::from(weight)], on[usize::from(weight)]))
}

/// The `tip_global_wtd_index` whose TIP prediction of `source` has the least
/// luma SSE over every other in-frame 64x64 block (a checkerboard) of the
/// frame `core`, a `TIP_FRAME_AS_REF` frame; ties keep the lower index.
#[cold]
#[inline(never)]
pub(crate) fn tip_weight(
    (coder, state): (&IntraFrameCoder, &CodedState),
    source: &SourceFrame,
    core: &FrameHeaderCore,
) -> Result<u8> {
    let mut padded = None;
    let totals = probe_tip_sse((coder, state), source, core, 0..8, true, &mut padded)?;
    Ok(min_weight_index(&totals))
}

/// Sums TIP luma prediction SSE against `source` over each weight in `weights`.
#[cold]
#[inline(never)]
fn probe_tip_sse(
    (coder, state): (&IntraFrameCoder, &CodedState),
    source: &SourceFrame,
    core: &FrameHeaderCore,
    weights: core::ops::Range<u8>,
    checkerboard: bool,
    padded: &mut Option<Arc<PaddedSource>>,
) -> Result<[u64; 8]> {
    let initial = state
        .references
        .frame_start(core)
        .map_err(coding("initial CDFs"))?;
    let mut totals = [0u64; 8];
    let mut nodes = Vec::new();
    for tile in 0..tile_count(core) {
        let mut writer = KeyFrameTileWriter::with_start(
            &coder.sequence,
            core,
            &state.references,
            &initial,
            tile,
        )
        .map_err(coding("tile setup"))?;
        let (mi_rows, mi_cols) = writer.syntax().mi_dimensions();
        let sb4 = writer.syntax().superblock_size4();
        let padded = padded.get_or_insert_with(|| {
            Arc::new(PaddedSource::new(
                source,
                coder.chroma,
                mi_cols * 4 + sb4 * 4,
                mi_rows * 4 + sb4 * 4,
            ))
        });
        writer.syntax_mut().samples.set_source(Arc::clone(padded));
        writer
            .probe_superblocks(|syntax, root| {
                nodes.clear();
                if checkerboard {
                    if sb4 > PROBE4 {
                        nodes.extend(syntax.children(root, Partition::Split)?);
                    } else {
                        nodes.push(root);
                    }
                } else {
                    collect_tip_blocks(syntax, root, &mut nodes)?;
                }
                for &node in &nodes {
                    if checkerboard {
                        let (row4, col4) = (node.row4(), node.col4());
                        let full = row4 + PROBE4 <= mi_rows && col4 + PROBE4 <= mi_cols;
                        if !full || (row4 / PROBE4 + col4 / PROBE4) % 2 == 1 {
                            continue;
                        }
                    }
                    let leaf = syntax.leaf(node)?;
                    if !syntax.tip_allowed(&leaf)? {
                        continue;
                    }
                    for weight in weights.clone() {
                        if let Some(total) = totals.get_mut(usize::from(weight)) {
                            for tx in syntax.tip_prediction(&leaf, weight)? {
                                *total += syntax.samples.block_sse(&tx)?;
                            }
                        }
                    }
                }
                Ok(())
            })
            .map_err(coding("TIP probe"))?;
    }
    Ok(totals)
}

/// Splits `node` along legal AV2 partitions down to in-frame leaf blocks of
/// side at most 64 samples.
fn collect_tip_blocks(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    out: &mut Vec<PartitionNode>,
) -> core::result::Result<(), TileWriterError> {
    if !syntax.in_frame(node) {
        return Ok(());
    }
    let options = syntax.partition_options(node)?;
    let (w, h) = node.dimensions()?;
    let split = if let Some(partition) = options.unread() {
        (partition != Partition::None).then_some(partition)
    } else if !options.allows(Partition::None) {
        [Partition::Split, Partition::Horz, Partition::Vert]
            .into_iter()
            .find(|&p| options.allows(p))
    } else if w.max(h) > 64 && options.allows(Partition::Split) {
        Some(Partition::Split)
    } else {
        None
    };
    if let Some(kind) = split {
        for child in syntax.children(node, kind)? {
            collect_tip_blocks(syntax, child, out)?;
        }
        return Ok(());
    }
    out.push(node);
    Ok(())
}

/// Index of the smallest entry in `totals` (ties keep the lower index).
fn min_weight_index(totals: &[u64; 8]) -> u8 {
    let mut best = (0u8, totals[0]);
    for (weight, &total) in (1u8..).zip(&totals[1..]) {
        if total < best.1 {
            best = (weight, total);
        }
    }
    best.0
}
