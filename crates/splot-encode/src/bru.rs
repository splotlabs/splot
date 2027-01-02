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
use splot_recon::{
    BitDepth, DecodedFrame, PixelFormat, PlaneId, PlaneRef, PlaneSlice, ReconSample,
};

use crate::encoder::CodedFrame;
use crate::error::Result;
use crate::frame::{SourceFrame, by_depth};
use crate::gop::{FrameTools, GopFrame};
use crate::intra_frame::coding;
use crate::kernels::abs_diff_row;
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
    coder: &crate::intra_frame::IntraFrameCoder,
    source: &SourceFrame,
    plan: &GopFrame,
    qindex: u32,
    tools: &mut FrameTools,
    key_obus: &[u8],
) -> Result<BruPrepared> {
    match plan_bru_frame(
        source,
        plan,
        &coder.state.references,
        coder.slot0_source.as_ref(),
        coder.superblock_grid(plan, source),
        (qindex, coder.bit_depth, coder.chroma),
    )? {
        BruFramePlan::Off => Ok(BruPrepared::Code {
            params: None,
            modes: None,
        }),
        BruFramePlan::Inactive => Ok(BruPrepared::Inactive(Box::new(code_bru_inactive_frame(
            &coder.sequence,
            &coder.state.references,
            plan,
            (qindex, tools.0),
            (key_obus, coder.xlayer),
        )?))),
        BruFramePlan::Active { sb_modes, sb_cols } => {
            let params = resolve_bru_active(
                &coder.sequence,
                &coder.state.references,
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
/// updates `slot_intra` for refreshed slots.
#[cold]
#[inline(never)]
pub(crate) fn commit_bru_inactive(
    coder: &mut crate::intra_frame::IntraFrameCoder,
    (core, layers): crate::coded_state::StoredFrame,
    recon: crate::encoder_syntax::SharedRecon,
) -> Result<()> {
    let refreshed = core.refresh_frame_flags.unwrap_or(0);
    coder.state.refresh_slots(refreshed, None);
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
///
/// # Errors
/// Returns an error when the reference has another sample type than `source`.
#[cold]
#[inline(never)]
pub(crate) fn plan_bru_frame(
    source: &SourceFrame,
    plan: &GopFrame,
    refs: &EncoderReferences,
    slot0_source: Option<&(Arc<SourceFrame>, u32)>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (qindex, bit_depth, chroma): (u32, BitDepth, PixelFormat),
) -> Result<BruFramePlan> {
    if plan.is_intra()
        || plan.switch.is_some()
        || !plan.show_frame
        || plan.refresh_frame_flags & 1 == 0
    {
        return Ok(BruFramePlan::Off);
    }
    let Some(ref_frame) = refs.reference_slot_frame(0) else {
        return Ok(BruFramePlan::Off);
    };
    let lossless = qindex == 0;
    let prev_src = slot0_source
        .filter(|(prev, prev_qp)| {
            !lossless && prev.plane_sizes() == source.plane_sizes() && qindex >= *prev_qp
        })
        .map(|(prev, _)| prev.as_ref());

    let shift = bit_depth.bits().saturating_sub(8);
    let qindex_8bit = crate::rd::qindex_8bit(qindex, bit_depth);
    let max_thresh = if lossless {
        0u16
    } else {
        ((qindex_8bit / 64).min(3) as u16) << shift
    };
    let avg_thresh = if lossless {
        0u64
    } else {
        u64::from(qindex_8bit >= 64) << shift
    };
    let sub_x = usize::from(chroma.subsampling_x());
    let sub_y = usize::from(chroma.subsampling_y());

    let grid = (sb_cols, sb_rows, sb_size);
    let (sub, limits) = ((sub_x, sub_y), (avg_thresh, max_thresh));
    let pair = source.depth_views().zip(ref_frame.as_ref());
    let active_stats = by_depth!(pair.map_err(coding("BRU reference"))?, (source, ref_frame) => {
        active_superblocks(refs.backend, source, prev_src, ref_frame, grid, sub, limits, shift, lossless)
    });
    let Some((mut active, metrics)) = active_stats else {
        return Ok(BruFramePlan::Off);
    };
    if !active.contains(&true) {
        return Ok(BruFramePlan::Inactive);
    }
    if !active.contains(&false) {
        return Ok(BruFramePlan::Off);
    }
    let mut sb_modes = build_bru_mode_grid(sb_rows, sb_cols, &active);
    let d_q = u64::from(crate::tpl::quantization_noise(
        qindex.min(u32::from(u16::MAX)) as u16,
        bit_depth,
    ));
    let step_q6 = crate::encoder_syntax::dct_recon_params(qindex, PlaneId::Y, 3, 3, bit_depth)
        .ok()
        .map_or(0, |(params, _)| u64::from(params.ac_quant) >> shift);
    if !lossless && qindex_8bit >= 64 && d_q > 0 && step_q6 > 0 {
        let roi_weights = activity_roi_weights(source.activity.as_deref(), grid);
        let base_sse_limit = (d_q / 4).min(64);
        let floor_sse_limit = (d_q / 4).min(32);
        let sub_limit = (step_q6 / 2).min(4 << 6);
        let mut pruned = false;
        for (i, (mode, m)) in sb_modes.iter().zip(&metrics).enumerate() {
            if *mode != BruMode::Active || m.area == 0 {
                continue;
            }
            let n_new_support =
                isolated_support_count(&active, (sb_rows, sb_cols), i / sb_cols, i % sb_cols);
            let sse_limit =
                (base_sse_limit * (1 + n_new_support) / 4).clamp(floor_sse_limit, base_sse_limit);
            let weighted_sse_q4 = ((m.sse_8 << 4).saturating_mul(u64::from(roi_weights[i]))) >> 8;
            if weighted_sse_q4 < sse_limit * m.area && m.peak_sub_q6 < sub_limit {
                active[i] = false;
                pruned = true;
            }
        }
        if pruned {
            if !active.contains(&true) {
                return Ok(BruFramePlan::Inactive);
            }
            sb_modes = build_bru_mode_grid(sb_rows, sb_cols, &active);
        }
    }
    Ok(BruFramePlan::Active { sb_modes, sb_cols })
}

/// Counts how many 8-neighbors of `(r, c)` would become `BruMode::Inactive`
/// (currently `Support` solely due to `(r, c)`) if `(r, c)` is pruned.
fn isolated_support_count(
    active: &[bool],
    (sb_rows, sb_cols): (usize, usize),
    r: usize,
    c: usize,
) -> u64 {
    let mut extra = 0u64;
    let r0 = r.saturating_sub(1);
    let r1 = (r + 1).min(sb_rows.saturating_sub(1));
    let c0 = c.saturating_sub(1);
    let c1 = (c + 1).min(sb_cols.saturating_sub(1));
    for nr in r0..=r1 {
        for nc in c0..=c1 {
            if (nr, nc) == (r, c) || active[nr * sb_cols + nc] {
                continue;
            }
            let nr0 = nr.saturating_sub(1);
            let nr1 = (nr + 1).min(sb_rows.saturating_sub(1));
            let nc0 = nc.saturating_sub(1);
            let nc1 = (nc + 1).min(sb_cols.saturating_sub(1));
            let has_other = (nr0..=nr1)
                .any(|ar| (nc0..=nc1).any(|ac| (ar, ac) != (r, c) && active[ar * sb_cols + ac]));
            if !has_other {
                extra += 1;
            }
        }
    }
    extra
}

/// Per-superblock perceptual ROI weights in Q8 (`[256, 384]`, neutral `256`
/// when `activity` is absent or all blocks have zero activity sums); higher
/// weights protect structured edges, text, and high-visibility smooth areas.
fn activity_roi_weights(
    activity: Option<&crate::xpsnr::Activity>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
) -> Vec<u16> {
    let len = sb_cols * sb_rows;
    let Some(activity) = activity else {
        return vec![256; len];
    };
    let acts = activity.spatial_activity((sb_cols, sb_rows, sb_size));
    let (mut sum, mut count) = (0u64, 0u64);
    for &act in &acts {
        if act > 0 {
            sum += u64::from(act);
            count += 1;
        }
    }
    let Some(mean) = sum.checked_div(count) else {
        return vec![256; len];
    };
    acts.into_iter()
        .map(|act| {
            if act == 0 {
                256
            } else {
                ((u64::from(act) * 256 / mean).clamp(256, 384)) as u16
            }
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
struct SbMetrics {
    sse_8: u64,
    area: u64,
    peak_sub_q6: u64,
}

/// [`sb_is_active`] and per-SB 8-bit SSE/peak-subblock metrics; `None` when
/// `reference` lacks a plane of `source` or has another size.
#[allow(
    clippy::too_many_arguments,
    reason = "BRU grid and quantizer thresholds"
)]
fn active_superblocks<T: ReconSample + PartialEq>(
    backend: splot_core::simd::SimdBackend,
    source: [Option<PlaneSlice<'_, T>>; 3],
    prev_src: Option<&SourceFrame>,
    reference: &DecodedFrame<T>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    sub: (usize, usize),
    limits: (u64, u16),
    shift: u8,
    lossless: bool,
) -> Option<(Vec<bool>, Vec<SbMetrics>)> {
    let prev = prev_src.and_then(|prev| Some(prev.views(prev.planes_of()?)));
    let reference = reference.as_frame_ref();
    let planes = [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().zip(source);
    let planes: Vec<_> = planes
        .filter_map(|(id, source)| Some((source?, reference.plane(id))))
        .map(|(source, reference)| {
            let same_size = |plane: &PlaneRef<'_, T>| plane.visible_size() == source.visible_size();
            Some((source, reference.filter(same_size)?))
        })
        .collect::<Option<_>>()?;
    let len = sb_rows * sb_cols;
    let mut active = Vec::with_capacity(len);
    let mut metrics = Vec::with_capacity(len);
    crate::kernels::encode_simd!(Some(backend), simd => {
        for index in 0..len {
            let (x0, y0) = (index % sb_cols * sb_size, index / sb_cols * sb_size);
            let rect = (x0, y0, x0 + sb_size, y0 + sb_size);
            let unchanged = prev.is_some_and(|prev| sb_matches_source(source, prev, rect, sub));
            let is_active = !unchanged && sb_is_active(simd, &planes, rect, sub, limits);
            active.push(is_active);
            metrics.push(if is_active && !lossless {
                sb_lossy_metrics(simd, &planes, rect, sub, shift)
            } else {
                SbMetrics::default()
            });
        }
    });
    Some((active, metrics))
}

/// Collect the plane squared error and largest mean absolute error among
/// clipped 8×8 tiles. Keep the two SADs in separate halves of each vector.
/// Eight rows of a 10-bit difference fit signed 16-bit lanes. Widen the
/// squares before reduction and shift only after summing the whole plane.
#[inline(always)]
fn sb_lossy_metrics<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    planes: &[(PlaneSlice<'_, T>, PlaneRef<'_, T>)],
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (sub_x, sub_y): (usize, usize),
    shift: u8,
) -> SbMetrics {
    use crate::kernels::load_last16;
    use fearless_simd::{
        SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _, SimdSplit as _,
        SimdWiden as _, i16x16, u16x8, u32x8,
    };
    let (mut sse_8, mut area, mut peak_sub_q6) = (0u64, 0u64, 0u64);
    for (plane, (src, ref_plane)) in planes.iter().enumerate() {
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        let (px0, py0) = (x0 >> sx, y0 >> sy);
        let (px1, py1) = ((x1 >> sx).min(src.width()), (y1 >> sy).min(src.height()));
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        let rect = ref_plane.visible_rect();
        let ref_samples = ref_plane.samples();
        let ref_stride = ref_plane.stride_samples();
        let w = px1 - px0;
        let rows_at = |row| {
            let base = (rect.y() + row) * ref_stride + rect.x();
            (
                &src.row(row)[px0..px1],
                &ref_samples[base + px0..base + px1],
            )
        };
        let mut sub_sse = 0u64;
        for y in (py0..py1).step_by(8) {
            let rows = (py1 - y).min(8);
            if w <= 8 {
                let mut sad = i16x16::splat(simd, 0);
                let mut sse = u32x8::splat(simd, 0);
                for row in y..y + rows {
                    let (a, b) = rows_at(row);
                    let pack = {
                        #[inline(always)]
                        |x: &[T]| {
                            let mut tmp = [T::default(); 16];
                            match x.len() {
                                1 => tmp[..1].copy_from_slice(x),
                                2 => tmp[..2].copy_from_slice(x),
                                _ => return load_last16(simd, x),
                            }
                            T::lanes(simd, &tmp)
                        }
                    };
                    let d = (pack(a) - pack(b)).cast_signed();
                    sad += d.abs();
                    sse += d.pairwise_dot_product(d).cast_unsigned();
                }
                sub_sse += u64::from(sse.reduce_sum());
                let sum = sad.pairwise_widening_add().reduce_sum() as u64;
                peak_sub_q6 = peak_sub_q6.max(((sum << 6) >> shift) / (w * rows) as u64);
                continue;
            }
            let mut sse = u32x8::splat(simd, 0);
            let mut peak = |sum: u64, width: usize| {
                peak_sub_q6 = peak_sub_q6.max(((sum << 6) >> shift) / (width * rows) as u64);
            };

            let mut sums = [i16x16::splat(simd, 0); 16];
            for row in y..y + rows {
                let mut add = {
                    #[inline(always)]
                    |sum: &mut i16x16<S>, d: i16x16<S>| {
                        *sum += d.abs();
                        sse += d.pairwise_dot_product(d).cast_unsigned();
                    }
                };
                let (a, b) = rows_at(row);
                let (a, ta) = a.as_chunks::<16>();
                let (b, tb) = b.as_chunks::<16>();
                for ((x, y), sum) in a.iter().zip(b).zip(&mut sums) {
                    add(sum, (T::lanes(simd, x) - T::lanes(simd, y)).cast_signed());
                }
                if !ta.is_empty()
                    && let Some(sum) = sums.get_mut(a.len())
                {
                    let pack = {
                        #[inline(always)]
                        |x: &[T]| {
                            let (lo, hi) = x.split_at(x.len().min(8));
                            let take = |h| load_last16(simd, h).split().1;
                            take(lo).combine(if hi.is_empty() {
                                u16x8::splat(simd, 0)
                            } else {
                                take(hi)
                            })
                        }
                    };
                    add(sum, (pack(ta) - pack(tb)).cast_signed());
                }
            }
            for (sum, left) in sums.iter().zip((0..w).step_by(16)) {
                let (lo, hi) = sum.pairwise_widening_add().split();
                let n = w - left;
                if rows == 8 && n >= 16 {
                    peak(lo.reduce_sum().max(hi.reduce_sum()) as u64, 8);
                    continue;
                }
                peak(lo.reduce_sum() as u64, n.min(8));
                if n > 8 {
                    peak(hi.reduce_sum() as u64, (n - 8).min(8));
                }
            }
            let (lo, hi) = sse.widen();
            sub_sse += (lo + hi).reduce_sum();
        }
        sse_8 += sub_sse >> (2 * shift);
        area += (w * (py1 - py0)) as u64;
    }
    SbMetrics {
        sse_8,
        area,
        peak_sub_q6,
    }
}

/// Returns whether the superblock covering luma `[y0..y1) x [x0..x1)` needs
/// active coding rather than copying `bru_ref`.
#[expect(
    clippy::inline_always,
    reason = "retain SIMD target features for the row loop"
)]
#[inline(always)]
fn sb_is_active<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    planes: &[(PlaneSlice<'_, T>, PlaneRef<'_, T>)],
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (sub_x, sub_y): (usize, usize),
    (avg_thresh, max_thresh): (u64, u16),
) -> bool {
    for (plane, (src, ref_plane)) in planes.iter().enumerate() {
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        let (px0, py0) = (x0 >> sx, y0 >> sy);
        let (px1, py1) = ((x1 >> sx).min(src.width()), (y1 >> sy).min(src.height()));
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        let rect = ref_plane.visible_rect();
        let ref_samples = ref_plane.samples();
        let ref_stride = ref_plane.stride_samples();

        let mut sad = 0u64;
        for y in py0..py1 {
            let s_row = &src.row(y)[px0..px1];
            let r_base = (rect.y() + y) * ref_stride + rect.x();
            let r_row = &ref_samples[r_base + px0..r_base + px1];
            let (sum, max) = abs_diff_row(simd, s_row, r_row);
            if max > max_thresh {
                return true;
            }
            sad += u64::from(sum);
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
fn sb_matches_source<T: ReconSample + PartialEq>(
    source: [Option<PlaneSlice<'_, T>>; 3],
    prev: [Option<PlaneSlice<'_, T>>; 3],
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (sub_x, sub_y): (usize, usize),
) -> bool {
    for (plane, pair) in source.into_iter().zip(prev).enumerate() {
        let (Some(src), Some(prev)) = pair else {
            continue;
        };
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        let (px0, py0) = (x0 >> sx, y0 >> sy);
        let (px1, py1) = ((x1 >> sx).min(src.width()), (y1 >> sy).min(src.height()));
        if px0 >= px1 || py0 >= py1 {
            continue;
        }
        for y in py0..py1 {
            if src.row(y)[px0..px1] != prev.row(y)[px0..px1] {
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
/// reference list and widens `tools.2.9` (`explicit_refs`) if needed so
/// slot `0` remains in the reference list.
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
        let active_count = sb_modes.iter().filter(|&&m| m == BruMode::Active).count();
        if active_count * 4 > sb_modes.len() {
            return Ok(None);
        }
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
    Ok(CodedFrame {
        temporal_unit,
        recon,
        frame_type: plan.frame_type,
        display_index: plan.display_index,
        reference: None,
        settled: None,
        tip_output: None,
        bru_inactive: Some(Box::new((core, (plan.mlayer, plan.tlayer)))),
        bru_source: None,
        warp: None,
        intra_cells: None,
        trace: None,
        #[cfg(test)]
        global_leaves: 0,
    })
}

#[cfg(test)]
#[path = "bru_tests.rs"]
mod tests;
