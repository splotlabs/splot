// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-level TIP choices: `tip_global_wtd_index` (§ 5.18.2) and per-frame
//! `allow_tip_hole_fill` (§ 5.18.2, § 7.10.3).

use splot_core::headers::frame::{FrameFilterParams, FrameHeaderCore};
use splot_decode::encoder_syntax::{IntraTileSyntax, Partition, PartitionNode, tile_count};

use crate::error::Result;
use crate::frame::SourceFrame;
use crate::gop::{FrameTools, GopFrame, TipFrameChoice};
use crate::intra_frame::{IntraFrameCoder, coding};
use crate::padded_source::PaddedSource;
use crate::tile_writer::{KeyFrameTileWriter, TileWriterError};

/// Probe block side in 4x4 units (64 samples).
const PROBE4: usize = 16;

/// Chooses the frame's TIP weight and `allow_tip_hole_fill` for `plan` when
/// `tip_hole_fill_choose` is enabled.
///
/// Compares the full-frame TIP luma prediction SSE with `allow_tip_hole_fill`
/// disabled versus enabled, over all eight weights when `search_weight` is
/// set or the current weight otherwise. Ties keep `allow_tip_hole_fill = false`
/// and the lower weight index.
#[cold]
#[inline(never)]
pub(crate) fn choose_tip_frame(
    coder: &IntraFrameCoder,
    source: &SourceFrame,
    plan: &GopFrame,
    qindex: u32,
    tools: &FrameTools,
    probe_no_fill: &FrameHeaderCore,
    search_weight: bool,
) -> Result<TipFrameChoice> {
    let base_weight = tools.2.3.map_or(0, |tip| tip.weight.min(7));
    let weights = if search_weight {
        0..8
    } else {
        base_weight..base_weight + 1
    };
    let mut padded = None;
    let off = probe_tip_sse(
        coder,
        source,
        probe_no_fill,
        weights.clone(),
        false,
        &mut padded,
    )?;
    let mut fill_tools = *tools;
    if let Some(tip) = fill_tools.2.3.as_mut() {
        tip.hole_fill = true;
    }
    let probe_fill = plan.header(
        &coder.view,
        &coder.references,
        qindex,
        &FrameFilterParams::default(),
        fill_tools,
    )?;
    let on = probe_tip_sse(coder, source, &probe_fill, weights, false, &mut padded)?;
    let (best_off_w, best_off_sse) = best_weight(base_weight, search_weight, &off);
    let (best_on_w, best_on_sse) = best_weight(base_weight, search_weight, &on);
    if best_on_sse < best_off_sse {
        Ok(TipFrameChoice {
            weight: best_on_w,
            hole_fill: true,
        })
    } else {
        Ok(TipFrameChoice {
            weight: best_off_w,
            hole_fill: false,
        })
    }
}

/// The `tip_global_wtd_index` whose TIP prediction of `source` has the least
/// luma SSE over every other in-frame 64x64 block (a checkerboard) of the
/// frame `core`, a `TIP_FRAME_AS_REF` frame; ties keep the lower index.
#[cold]
#[inline(never)]
pub(crate) fn tip_weight(
    coder: &IntraFrameCoder,
    source: &SourceFrame,
    core: &FrameHeaderCore,
) -> Result<u8> {
    let mut padded = None;
    let totals = probe_tip_sse(coder, source, core, 0..8, true, &mut padded)?;
    Ok(best_weight(0, true, &totals).0)
}

/// Sums TIP luma prediction SSE against `source` over each weight in `weights`.
#[cold]
#[inline(never)]
fn probe_tip_sse(
    coder: &IntraFrameCoder,
    source: &SourceFrame,
    core: &FrameHeaderCore,
    weights: core::ops::Range<u8>,
    checkerboard: bool,
    padded: &mut Option<PaddedSource>,
) -> Result<[u64; 8]> {
    let initial = coder
        .references
        .frame_start(core)
        .map_err(coding("initial CDFs"))?;
    let mut totals = [0u64; 8];
    let mut nodes = Vec::new();
    for tile in 0..tile_count(core) {
        let mut writer = KeyFrameTileWriter::with_start(
            &coder.sequence,
            core,
            &coder.references,
            &initial,
            tile,
        )
        .map_err(coding("tile setup"))?;
        let (mi_rows, mi_cols) = writer.syntax().mi_dimensions();
        let sb4 = writer.syntax().superblock_size4();
        let padded = padded.get_or_insert_with(|| {
            PaddedSource::new(
                source,
                coder.chroma,
                mi_cols * 4 + sb4 * 4,
                mi_rows * 4 + sb4 * 4,
            )
        });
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
                            for (tx, prediction) in syntax.tip_prediction(&leaf, weight)? {
                                *total += padded.sse(&tx, &prediction)?;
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

/// Selects the weight of least SSE (ties keep the lower index).
fn best_weight(base_weight: u8, search_weight: bool, totals: &[u64; 8]) -> (u8, u64) {
    if !search_weight {
        return (base_weight, totals[usize::from(base_weight)]);
    }
    (0u8..)
        .zip(*totals)
        .min_by_key(|&(_, total)| total)
        .unwrap_or((base_weight, 0))
}
