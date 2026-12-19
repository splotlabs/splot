// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Backward Reference Update (BRU) frame planning, § 7.2 region cover, and
//! inactive-frame coding (§ 5.18.2, § 5.19, § 5.20.2.1, § 5.20.5.2, § 7.2).

use std::sync::Arc;

use crate::encoder_syntax::{BruMode, EncoderReferences};
use crate::headers::{BruFrameParams, FrameFilterParams, KeyFrameTxParams};
use splot_core::headers::frame::RESTRICTED_ORDER_HINT;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::types::ExtendedLayerId;
use splot_recon::{BitDepth, PixelFormat, PlaneId, PlaneRef};

use crate::encoder::CodedFrame;
use crate::error::Result;
use crate::frame::SourceFrame;
use crate::gop::{FrameTools, GopFrame};
use crate::intra_frame::{coding, visible_planes};
use crate::rate_control::FrameType;
use crate::tile_writer::{KeyFrameTileWriter, LeafChoice, PartitionTree, SuperblockDecision};

/// Result of preparing BRU for one frame: either an already-coded inactive
/// frame or optional active BRU parameters and superblock mode grid.
pub(crate) enum BruPrepared {
    /// Whole-frame inactive copy already coded (`use_bru = 1, bru_inactive = 1`).
    Inactive(Box<CodedFrame>),
    /// Normal or partial-frame active BRU coding.
    Code {
        params: Option<BruFrameParams>,
        modes: Option<(Vec<BruMode>, usize)>,
    },
}

/// Plans BRU for `plan`, either coding an inactive copy immediately or
/// resolving `bru_ref` and updating `tools` for active BRU coding.
#[cold]
#[inline(never)]
pub(crate) fn prepare_bru_frame(
    (coder, state): (
        &crate::intra_frame::IntraFrameCoder,
        &crate::intra_frame::CodedState,
    ),
    source: &SourceFrame,
    plan: &GopFrame,
    qindex: u32,
    tools: &mut FrameTools,
    key_obus: &[u8],
) -> Result<BruPrepared> {
    match plan_bru_frame(
        source,
        plan,
        &state.references,
        coder.slot0_source.as_ref(),
        coder.superblock_grid(plan, source),
        (qindex, coder.bit_depth, coder.chroma),
    ) {
        BruFramePlan::Off => Ok(BruPrepared::Code {
            params: None,
            modes: None,
        }),
        BruFramePlan::Inactive => Ok(BruPrepared::Inactive(Box::new(code_bru_inactive_frame(
            &coder.sequence,
            &state.references,
            plan,
            (qindex, tools.0),
            (key_obus, coder.xlayer),
        )?))),
        BruFramePlan::Active { sb_modes, sb_cols } => {
            let params = resolve_bru_active(
                &coder.sequence,
                &state.references,
                plan,
                (qindex, source.plane_sizes()[0], coder.chroma),
                (&sb_modes, sb_cols),
                tools,
            )?;
            let modes = params.is_some().then_some((sb_modes, sb_cols));
            Ok(BruPrepared::Code { params, modes })
        }
    }
}

/// Computes `bru_tile_active` flags for `writers` and configures each writer.
#[cold]
#[inline(never)]
pub(crate) fn apply_bru_tile_actives(
    writers: &mut [KeyFrameTileWriter],
    sb_modes: &[BruMode],
    sb_cols: usize,
) -> Vec<bool> {
    let actives = tile_actives(writers, sb_modes, sb_cols);
    for (writer, &active) in writers.iter_mut().zip(&actives) {
        writer.set_bru_tile_active(Some(active));
    }
    actives
}

/// Commits a whole-frame inactive BRU frame into `coder`'s references and
/// updates `slot_intra` and `slot_hash` for refreshed slots.
#[cold]
#[inline(never)]
pub(crate) fn commit_bru_inactive(
    coder: &mut crate::intra_frame::IntraFrameCoder,
    (core, recon, layers): (
        splot_core::headers::frame::FrameHeaderCore,
        splot_recon::SharedFrame<u16>,
        (
            splot_core::types::EmbeddedLayerId,
            splot_core::types::TemporalLayerId,
        ),
    ),
    hash: &[u8],
) -> Result<()> {
    let refreshed = core.refresh_frame_flags.unwrap_or(0);
    for (slot, (intra, entry)) in coder
        .state
        .slot_intra
        .iter_mut()
        .zip(coder.slot_hash.iter_mut())
        .enumerate()
    {
        if refreshed >> slot & 1 == 1 {
            *intra = None;
            entry.clear();
            entry.extend_from_slice(hash);
        }
    }
    coder
        .state
        .references
        .update_bru_inactive(&core, recon, layers)
        .map_err(coding("BRU inactive update"))
}

/// Placeholder decision for a non-active (`BRU_SUPPORT` / `BRU_INACTIVE`)
/// superblock skipped by RD search.
#[cold]
#[inline(never)]
pub(crate) const fn non_active_decision(mode: BruMode) -> SuperblockDecision {
    SuperblockDecision {
        tree: PartitionTree::Leaf(LeafChoice::DC),
        segment: None,
        bru_mode: Some(mode),
    }
}

/// Planned BRU mode for one inter frame.
pub(crate) enum BruFramePlan {
    /// Code as a normal non-BRU frame (`use_bru = 0`).
    Off,
    /// Whole-frame inactive copy (`use_bru = 1, bru_inactive = 1`).
    Inactive,
    /// Partial-frame BRU update (`use_bru = 1, bru_inactive = 0`).
    Active {
        sb_modes: Vec<BruMode>,
        sb_cols: usize,
    },
}

/// Decides whether `plan` uses BRU, whole-frame inactive copy, or per-superblock
/// active/support/inactive coding against reference slot `0` (`bru_ref = 0`).
#[cold]
#[inline(never)]
pub(crate) fn plan_bru_frame(
    source: &SourceFrame,
    plan: &GopFrame,
    refs: &EncoderReferences,
    slot0_source: Option<&(Arc<SourceFrame>, u32)>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (qindex, bit_depth, chroma): (u32, BitDepth, PixelFormat),
) -> BruFramePlan {
    if plan.frame_type != FrameType::Inter
        || plan.intra_only
        || plan.switch.is_some()
        || !plan.show_frame
        || plan.refresh_frame_flags & 1 == 0
    {
        return BruFramePlan::Off;
    }
    let Some(ref_frame) = refs.reference_slot_frame(0) else {
        return BruFramePlan::Off;
    };
    let ref_view = ref_frame.as_frame_ref();
    let plane_count = if chroma.is_monochrome() { 1 } else { 3 };
    let plane_ids = [PlaneId::Y, PlaneId::U, PlaneId::V];
    let mut ref_planes: [Option<PlaneRef<'_, u16>>; 3] = [None, None, None];
    for plane in 0..plane_count {
        let Some(ref_plane) = ref_view.plane(plane_ids[plane]) else {
            return BruFramePlan::Off;
        };
        if ref_plane.visible_size() != source.plane_sizes()[plane] {
            return BruFramePlan::Off;
        }
        ref_planes[plane] = Some(ref_plane);
    }

    let lossless = qindex == 0;
    let prev_src = slot0_source
        .filter(|(prev, prev_qp)| {
            !lossless && prev.plane_sizes() == source.plane_sizes() && qindex >= *prev_qp
        })
        .map(|(prev, _)| prev.as_ref());

    let shift = bit_depth.bits().saturating_sub(8);
    let max_thresh = if lossless {
        0u16
    } else {
        ((qindex / 64).min(3) as u16) << shift
    };
    let avg_thresh = if lossless {
        0u64
    } else {
        u64::from(qindex >= 64) << shift
    };
    let sub_x = usize::from(chroma.subsampling_x());
    let sub_y = usize::from(chroma.subsampling_y());

    let total = sb_rows * sb_cols;
    let mut active = vec![false; total];
    let mut active_count = 0usize;

    for sb_row in 0..sb_rows {
        let y0 = sb_row * sb_size;
        let y1 = y0 + sb_size;
        for sb_col in 0..sb_cols {
            let x0 = sb_col * sb_size;
            let x1 = x0 + sb_size;
            let changed = sb_is_active(
                source,
                prev_src,
                &ref_planes[..plane_count],
                (x0, y0, x1, y1),
                (sub_x, sub_y),
                (avg_thresh, max_thresh),
            );
            if changed {
                active[sb_row * sb_cols + sb_col] = true;
                active_count += 1;
            }
        }
    }

    if active_count == 0 {
        return BruFramePlan::Inactive;
    }
    if active_count == total {
        return BruFramePlan::Off;
    }
    let sb_modes = build_bru_mode_grid(sb_rows, sb_cols, &active);
    BruFramePlan::Active { sb_modes, sb_cols }
}

/// Returns whether the superblock covering luma `[y0..y1) x [x0..x1)` needs
/// active coding rather than copying `bru_ref`.
#[cold]
#[inline(never)]
fn sb_is_active(
    source: &SourceFrame,
    prev_src: Option<&SourceFrame>,
    ref_planes: &[Option<PlaneRef<'_, u16>>],
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (sub_x, sub_y): (usize, usize),
    (avg_thresh, max_thresh): (u64, u16),
) -> bool {
    if let Some(prev) = prev_src
        && sb_matches_source(
            source,
            prev,
            ref_planes.len(),
            (x0, y0, x1, y1),
            (sub_x, sub_y),
        )
    {
        return false;
    }
    for (plane, ref_plane) in ref_planes.iter().enumerate() {
        let Some(ref_plane) = ref_plane else {
            return true;
        };
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        let size = source.plane_sizes()[plane];
        let (px0, py0) = (x0 >> sx, y0 >> sy);
        let (px1, py1) = ((x1 >> sx).min(size.width()), (y1 >> sy).min(size.height()));
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        let src = &source.planes()[plane];
        let src_stride = size.width();
        let rect = ref_plane.visible_rect();
        let ref_samples = ref_plane.samples();
        let ref_stride = ref_plane.stride_samples();

        let mut sad = 0u64;
        let mut max_diff = 0u16;
        for y in py0..py1 {
            let s_row = &src[y * src_stride + px0..y * src_stride + px1];
            let r_base = (rect.y() + y) * ref_stride + rect.x();
            let r_row = &ref_samples[r_base + px0..r_base + px1];
            for (&a, &b) in s_row.iter().zip(r_row) {
                let d = a.abs_diff(b);
                if d > max_diff {
                    max_diff = d;
                    if max_diff > max_thresh {
                        return true;
                    }
                }
                sad += u64::from(d);
            }
        }
        let area = ((px1 - px0) * (py1 - py0)) as u64;
        if sad > area * avg_thresh {
            return true;
        }
    }
    false
}

/// Returns whether every visible sample in the superblock is bit-identical
/// between `source` and `prev`.
#[cold]
#[inline(never)]
fn sb_matches_source(
    source: &SourceFrame,
    prev: &SourceFrame,
    plane_count: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (sub_x, sub_y): (usize, usize),
) -> bool {
    for plane in 0..plane_count {
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        let size = source.plane_sizes()[plane];
        let (px0, py0) = (x0 >> sx, y0 >> sy);
        let (px1, py1) = ((x1 >> sx).min(size.width()), (y1 >> sy).min(size.height()));
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        let stride = size.width();
        let a = &source.planes()[plane];
        let b = &prev.planes()[plane];
        for y in py0..py1 {
            let start = y * stride + px0;
            let end = y * stride + px1;
            if a[start..end] != b[start..end] {
                return false;
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Region {
    top: usize,
    bottom: usize,
    left: usize,
    right: usize,
}

/// Computes the minimal § 7.2 valid `BruMode` grid for an `sb_rows x sb_cols`
/// superblock grid where `active[i]` marks superblocks that must be
/// `BruMode::Active`.
///
/// Every active superblock receives a 1-superblock margin clipped to the frame;
/// overlapping rectangles merge into their bounding box to a fixed point. Every
/// non-active cell inside any merged rectangle becomes `BruMode::Support`, and
/// every remaining cell becomes `BruMode::Inactive`.
#[cold]
#[inline(never)]
pub(crate) fn build_bru_mode_grid(sb_rows: usize, sb_cols: usize, active: &[bool]) -> Vec<BruMode> {
    let len = sb_rows * sb_cols;
    let mut owners = vec![usize::MAX; len];
    let mut bounds: Vec<Region> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut pending: Vec<Region> = Vec::new();

    let find = |parent: &mut [usize], mut id: usize| -> usize {
        while parent[id] != id {
            let p = parent[id];
            parent[id] = parent[p];
            id = p;
        }
        id
    };
    let grow = |cur: &mut Region, other: Region, pending: &mut Vec<Region>| {
        let old = *cur;
        let union = Region {
            top: old.top.min(other.top),
            bottom: old.bottom.max(other.bottom),
            left: old.left.min(other.left),
            right: old.right.max(other.right),
        };
        if old == union {
            return;
        }
        *cur = union;
        for strip in [
            Region {
                bottom: old.top,
                ..union
            },
            Region {
                top: old.bottom,
                ..union
            },
            Region {
                left: union.left,
                right: old.left,
                ..old
            },
            Region {
                left: old.right,
                right: union.right,
                ..old
            },
        ] {
            if strip.top < strip.bottom && strip.left < strip.right {
                pending.push(strip);
            }
        }
    };

    for (index, &is_active) in active.iter().take(len).enumerate() {
        if !is_active {
            continue;
        }
        let row = index / sb_cols;
        let col = index % sb_cols;
        let anchor = Region {
            top: row.saturating_sub(1),
            bottom: (row + 2).min(sb_rows),
            left: col.saturating_sub(1),
            right: (col + 2).min(sb_cols),
        };

        let owner = if owners[index] == usize::MAX {
            (anchor.top..anchor.bottom)
                .flat_map(|r| r * sb_cols + anchor.left..r * sb_cols + anchor.right)
                .map(|cell| owners[cell])
                .find(|&o| o != usize::MAX)
                .unwrap_or(usize::MAX)
        } else {
            owners[index]
        };

        let id = if owner == usize::MAX {
            let id = bounds.len();
            bounds.push(anchor);
            parent.push(id);
            pending.push(anchor);
            id
        } else {
            let id = find(&mut parent, owner);
            grow(&mut bounds[id], anchor, &mut pending);
            id
        };

        while let Some(strip) = pending.pop() {
            for y in strip.top..strip.bottom {
                for x in strip.left..strip.right {
                    let cell = y * sb_cols + x;
                    let existing = owners[cell];
                    if existing != usize::MAX {
                        let other = find(&mut parent, existing);
                        if other != id {
                            let incoming = bounds[other];
                            parent[other] = id;
                            grow(&mut bounds[id], incoming, &mut pending);
                        }
                    }
                    owners[cell] = id;
                }
            }
        }
    }

    (0..len)
        .map(|i| {
            if active.get(i).copied().unwrap_or(false) {
                BruMode::Active
            } else if owners[i] != usize::MAX {
                BruMode::Support
            } else {
                BruMode::Inactive
            }
        })
        .collect()
}

/// Computes the § 5.19 per-tile `bru_tile_active` flags for `writers`.
///
/// For a single-tile frame, § 5.19 infers `BruTileActive = 1`. For multi-tile
/// frames, a tile is active iff at least one superblock inside it is
/// `BruMode::Active` or `BruMode::Support`.
#[cold]
#[inline(never)]
pub(crate) fn tile_actives(
    writers: &[KeyFrameTileWriter],
    sb_modes: &[BruMode],
    sb_cols: usize,
) -> Vec<bool> {
    if writers.len() <= 1 {
        return vec![true; writers.len()];
    }
    writers
        .iter()
        .map(|writer| {
            let (rows, cols) = writer.syntax().tile_ranges();
            let sb4 = writer.syntax().superblock_size4();
            let r0 = rows.start / sb4;
            let r1 = rows.end.div_ceil(sb4);
            let c0 = cols.start / sb4;
            let c1 = cols.end.div_ceil(sb4);
            (r0..r1).any(|r| {
                (c0..c1).any(|c| {
                    sb_modes
                        .get(r * sb_cols + c)
                        .is_some_and(|&mode| mode != BruMode::Inactive)
                })
            })
        })
        .collect()
}

/// Resolves the § 5.18.2 `bru_ref` index pointing to slot `0` in `plan`'s
/// reference list, widening `tools.2.9` (`explicit_refs`) if needed so slot `0`
/// remains in the reference list, and disables IntraBC for `use_bru == 1`
/// frames (local IBC buffers clear across `BRU_INACTIVE` SB64s).
#[cold]
#[inline(never)]
pub(crate) fn resolve_bru_active(
    view: &SequenceHeader,
    refs: &EncoderReferences,
    plan: &GopFrame,
    (qindex, luma_size, chroma): (u32, splot_recon::PlaneSize, PixelFormat),
    (sb_modes, sb_cols): (&[BruMode], usize),
    tools: &mut FrameTools,
) -> Result<Option<BruFrameParams>> {
    let mut probe_tools = *tools;
    probe_tools.2.9 = None;
    let probe = plan.header(
        view,
        refs,
        qindex,
        &FrameFilterParams::default(),
        probe_tools,
    )?;
    let Some((pos, num_total_refs)) = probe.inter.as_ref().and_then(|inter| {
        let count = inter.num_total_refs.unwrap_or(0) as usize;
        let pos = inter
            .ref_frame_idx
            .iter()
            .take(count)
            .zip(inter.order_hints.iter())
            .position(|(&slot, &hint)| slot == 0 && hint != RESTRICTED_ORDER_HINT)?;
        Some((pos, count))
    }) else {
        return Ok(None);
    };
    let Ok(bru_ref) = u32::try_from(pos) else {
        return Ok(None);
    };
    if let Some(limit) = tools.2.9.as_mut() {
        let min_refs = (bru_ref as u8 + 1).max((num_total_refs.min(2)) as u8);
        *limit = (*limit).max(min_refs);
    }
    let effective_refs = tools.2.9.map_or(num_total_refs, |limit| {
        num_total_refs.min(usize::from(limit))
    });
    if effective_refs <= 1 && sb_cols > 0 {
        let bad_col = matches!(chroma, PixelFormat::Yuv420 | PixelFormat::Yuv422)
            && !luma_size.width().is_multiple_of(8);
        let bad_row = chroma == PixelFormat::Yuv420 && !luma_size.height().is_multiple_of(8);
        let sb_rows = sb_modes.len() / sb_cols;
        let active_on_sub8_edge = (bad_col
            && (0..sb_rows).any(|r| sb_modes[r * sb_cols + sb_cols - 1] == BruMode::Active))
            || (bad_row
                && (0..sb_cols).any(|c| sb_modes[(sb_rows - 1) * sb_cols + c] == BruMode::Active));
        if active_on_sub8_edge {
            return Ok(None);
        }
    }
    if effective_refs <= 2 {
        tools.1 = false;
    }
    tools.2.3 = None;
    tools.0.allow_intrabc = false;
    Ok(Some(BruFrameParams {
        bru_ref,
        inactive: false,
    }))
}

/// Codes a whole-frame inactive BRU frame (`use_bru = 1, bru_inactive = 1`).
#[cold]
#[inline(never)]
pub(crate) fn code_bru_inactive_frame(
    view: &SequenceHeader,
    refs: &EncoderReferences,
    plan: &GopFrame,
    (qindex, tx): (u32, KeyFrameTxParams),
    (key_obus, xlayer): (&[u8], ExtendedLayerId),
) -> Result<CodedFrame> {
    let tx = KeyFrameTxParams {
        film_grain: tx.film_grain,
        multi_frame_header: tx.multi_frame_header,
        tx_mode: tx.tx_mode,
        reduced_tx_set: tx.reduced_tx_set,
        ..KeyFrameTxParams::default()
    };
    let (core, temporal_unit) =
        plan.bru_inactive_unit(view, refs, 0, (qindex, tx), (key_obus, xlayer))?;
    let recon = refs
        .reconstruct_bru_inactive(&core)
        .map_err(coding("BRU inactive reconstruction"))?;
    let planes = visible_planes(recon.get())?;
    Ok(CodedFrame {
        temporal_unit,
        recon: planes,
        frame_type: plan.frame_type,
        display_index: plan.display_index,
        reference: None,
        next: None,
        tip_output: None,
        bru_inactive: Some((core, recon, (plan.mlayer, plan.tlayer))),
        bru_source: None,
        warp: None,
        intra_cells: None,
        film_grain_model: false,
        trace: None,
        #[cfg(test)]
        global_leaves: 0,
    })
}

#[cfg(test)]
#[path = "bru_tests.rs"]
mod tests;
