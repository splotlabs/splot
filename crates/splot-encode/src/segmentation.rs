// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Extended segmentation maps (§ 5.18.7.1, § 5.20.5.8, § 5.20.7.2) and
//! per-segment quantizer matrix levels (§ 5.18.6.2, § 5.18.2, § 7.14.4).
//!
//! - `PresetParams::segmentation == 1`: 4-segment `SEG_LVL_ALT_Q` activity map.
//! - `PresetParams::segmentation == 2`: `enable_ext_seg = 1` (16 segments),
//!   9 `SEG_LVL_ALT_Q` segments (`0..=8`) on intra/key frames or 8 `ALT_Q`
//!   segments (`0..=7`) plus segment `8` (`SEG_LVL_GLOBALMV`) and segment `9`
//!   (`SEG_LVL_SKIP`) on eligible inter frames, `segmentation_temporal_update = 1`
//!   when the primary reference has a compatible segment map, and per-segment
//!   quantizer matrices (`pic_qm_num_minus_1 = 3`, 4 distinct sets) when
//!   `PresetParams::quant_matrices > 0`.

use crate::encoder_syntax::{
    EncoderReferences, InterMode, InterModes, InterPrediction, IntraTileSyntax, MotionVector,
    Partition, PartitionNode,
};
use crate::headers::{EncoderSegmentation, SegmentQmLevels};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::segment::MAX_SEGMENTS;
use splot_decode::codec_shared::tile_payload::FrameSegmentIdMap;
use splot_recon::{BitDepth, DecodedFrame, InterpolationFilter, PlaneId, PlaneSlice, ReconSample};

use crate::error::{Result, coding};
use crate::frame::{SourceFrame, by_depth};
use crate::gop::GopFrame;
use crate::preset::PresetParams;
use crate::tile_writer::{LeafChoice, PartitionTree, TileWriterError};
use crate::tpl;

/// Segment id carrying `SEG_LVL_GLOBALMV` on inter frames under
/// `segmentation == 2`.
pub(crate) const GLOBALMV_SEGMENT: u8 = 8;
/// Segment id carrying `SEG_LVL_SKIP` on inter frames under
/// `segmentation == 2`.
pub(crate) const SKIP_SEGMENT: u8 = 9;

/// Frame-level segmentation plan produced before header construction.
pub(crate) struct FrameSegmentationPlan {
    /// Superblock segment ids in raster order.
    pub(crate) map: Vec<u8>,
    /// Frame-header `segmentation_params()` inputs.
    pub(crate) header: EncoderSegmentation,
    /// Per-segment quantizer matrix levels (`pic_qm_num_minus_1 > 0`) when
    /// `segmentation == 2` and `quant_matrices > 0`.
    pub(crate) qm: Option<SegmentQmLevels>,
}

/// Configures `tools` for segmentation and optional per-segment QM, returning
/// the superblock segment map in raster order (empty when segmentation is off).
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold frame-setup helper keeping intra_frame.rs concise"
)]
pub(crate) fn configure_frame(
    preset: &PresetParams,
    view: &splot_core::headers::sequence::SequenceHeader,
    refs: &EncoderReferences,
    plan: &GopFrame,
    source: &SourceFrame,
    importance: Option<tpl::FrameImportance<'_>>,
    grid: (usize, usize, usize),
    (qindex, bit_depth, chroma, frame_qm, bru_enabled): (
        u32,
        BitDepth,
        ChromaFormatIdc,
        Option<u8>,
        bool,
    ),
    tools: &mut crate::gop::FrameTools,
) -> crate::error::Result<Vec<u8>> {
    if qindex == 0 {
        return Ok(Vec::new());
    }
    let probe = (preset.segmentation == 2 && !plan.is_intra() && plan.switch.is_none())
        .then(|| {
            plan.header(
                view,
                refs,
                qindex,
                &crate::headers::FrameFilterParams::default(),
                *tools,
            )
        })
        .transpose()?;
    let Some(seg) = plan_frame(
        preset,
        plan,
        source,
        importance,
        grid,
        (qindex, bit_depth, chroma),
        frame_qm,
        probe.as_ref(),
        refs,
        &tools.2.7,
        bru_enabled,
    )?
    else {
        return Ok(Vec::new());
    };
    tools.0.segmentation = Some(seg.header);
    if let Some(seg_qm) = seg.qm {
        tools.0.qm_level = None;
        tools.0.segment_qm = Some(seg_qm);
    }
    Ok(seg.map)
}

/// Superblocks whose unsplit `SKIP_SEGMENT` leaf omits `delta_q_abs` and
/// preserves `CurrentQIndex` per § 5.20.5.11.
pub(crate) fn skip_delta_q_mask(
    segments: &[u8],
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (frame_w, frame_h): (usize, usize),
    preset: &PresetParams,
) -> Vec<bool> {
    if segments.is_empty() || (!preset.large_inter && sb_size > 64) {
        return vec![false; sb_cols * sb_rows];
    }
    (0..sb_rows * sb_cols)
        .map(|idx| {
            let col = idx % sb_cols;
            let row = idx / sb_cols;
            let full_sb = (col + 1) * sb_size <= frame_w && (row + 1) * sb_size <= frame_h;
            full_sb && segments.get(idx).copied() == Some(SKIP_SEGMENT)
        })
        .collect()
}

/// Plans segmentation and optional per-segment QM for one frame; returns `None`
/// when `preset.segmentation == 0`.
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold frame-setup helper keeping intra_frame.rs concise"
)]
pub(crate) fn plan_frame(
    preset: &PresetParams,
    plan: &GopFrame,
    source: &SourceFrame,
    importance: Option<tpl::FrameImportance<'_>>,
    grid: (usize, usize, usize),
    (qindex, bit_depth, chroma): (u32, BitDepth, ChromaFormatIdc),
    frame_qm_level: Option<u8>,
    probe: Option<&FrameHeaderCore>,
    refs: &EncoderReferences,
    global_models: &[Option<[i32; 6]>],
    bru_enabled: bool,
) -> Result<Option<FrameSegmentationPlan>> {
    if preset.segmentation == 0 {
        return Ok(None);
    }
    let activity: Vec<i32> = importance.map_or_else(
        || vec![0; grid.0 * grid.1],
        |importance| {
            let visibility = tpl::FrameImportance {
                strength: 0,
                ..importance
            };
            let moves = visibility.superblock_quant(grid).into_iter();
            moves
                .map(|(_, lambda_log2)| i32::from(lambda_log2))
                .collect()
        },
    );
    let floor = 1 - qindex as i16;
    if preset.segmentation == 1 {
        let alt_q = tpl::SEGMENT_LAMBDA_LOG2.map(|log2| tpl::quant_of(log2).0.max(floor));
        return Ok(Some(FrameSegmentationPlan {
            map: activity.into_iter().map(tpl::activity_segment).collect(),
            header: EncoderSegmentation::alt_q_4(alt_q),
            qm: None,
        }));
    }

    let inter_eligible = !plan.is_intra() && plan.switch.is_none();
    let skip_ref = if inter_eligible && !bru_enabled {
        probe.and_then(|core| {
            let (list_idx, slot) = refs.skip_segment_ref_slot(core)?;
            Some((
                global_models.get(list_idx).copied().flatten(),
                refs.reference_slot_frame(slot)?,
            ))
        })
    } else {
        None
    };

    let mut map = vec![0u8; activity.len()];
    if let Some((model, ref_frame)) = skip_ref {
        let quant = (qindex, bit_depth, chroma);
        let pair = source.depth_views().zip(ref_frame.as_ref());
        by_depth!(pair.map_err(coding("segmentation reference"))?, (source, ref_frame) => {
            assign_static_segments(refs.backend, &mut map, source, ref_frame, grid, quant, model);
        });
    }
    let (mut skip_count, mut gmv_count) = (0usize, 0usize);
    for &seg in &map {
        skip_count += usize::from(seg == SKIP_SEGMENT);
        gmv_count += usize::from(seg == GLOBALMV_SEGMENT);
    }
    let use_static = skip_count + gmv_count > 0 && (skip_count * 4 + gmv_count * 3) >= map.len();
    let (skip_mask, globalmv_mask) = if use_static {
        (
            if skip_count > 0 {
                1u16 << SKIP_SEGMENT
            } else {
                0
            },
            if gmv_count > 0 {
                1u16 << GLOBALMV_SEGMENT
            } else {
                0
            },
        )
    } else {
        map.fill(0);
        (0, 0)
    };

    let activity_bins = if skip_mask != 0 || globalmv_mask != 0 {
        8usize
    } else {
        9usize
    };
    let (alt_q, has_spread) = assign_quantile_segments(&activity, &mut map, activity_bins, floor);
    if !has_spread && skip_mask == 0 && globalmv_mask == 0 && frame_qm_level.is_none() {
        return Ok(None);
    }

    let temporal_update = inter_eligible
        && probe
            .and_then(|core| refs.primary_segment_map(core))
            .is_some_and(|prev| temporal_match_count(&map, &prev, grid) * 100 >= map.len() * 55);

    let qm = frame_qm_level.map(segment_qm_levels);
    Ok(Some(FrameSegmentationPlan {
        map,
        header: EncoderSegmentation {
            alt_q,
            skip_mask,
            globalmv_mask,
            temporal_update,
        },
        qm,
    }))
}

/// Maps active superblocks (`map[i] < GLOBALMV_SEGMENT`) across `0..bins` by
/// range-adaptive quantile spread and returns `[Option<i16>; MAX_SEGMENTS]`
/// plus whether active activity had non-zero spread.
#[cold]
#[inline(never)]
fn assign_quantile_segments(
    activity: &[i32],
    map: &mut [u8],
    bins: usize,
    floor: i16,
) -> ([Option<i16>; MAX_SEGMENTS], bool) {
    let mut active_vals: Vec<i32> = activity
        .iter()
        .zip(map.iter())
        .filter(|&(_, &seg)| seg < GLOBALMV_SEGMENT)
        .map(|(&act, _)| act)
        .collect();
    let mut alt_q = [None; MAX_SEGMENTS];
    if active_vals.is_empty() {
        return (alt_q, false);
    }
    active_vals.sort_unstable();
    let n = active_vals.len();
    let (min_act, max_act) = (active_vals[0], active_vals[n - 1]);
    if min_act == max_act {
        for seg in map.iter_mut() {
            if *seg < GLOBALMV_SEGMENT {
                *seg = 0;
            }
        }
        for slot in alt_q.iter_mut().take(bins) {
            *slot = Some(0);
        }
        return (alt_q, false);
    }
    let distinct = active_vals.windows(2).filter(|w| w[0] != w[1]).count() + 1;
    let span = i64::from(max_act) - i64::from(min_act);
    let mut sums = [0i64; 9];
    let mut counts = [0usize; 9];
    for (&act, seg) in activity.iter().zip(map.iter_mut()) {
        if *seg >= GLOBALMV_SEGMENT {
            continue;
        }
        let bin = if distinct >= bins {
            if act == min_act {
                0
            } else if act == max_act {
                bins - 1
            } else {
                let lo = active_vals.partition_point(|&v| v < act);
                let hi = active_vals.partition_point(|&v| v <= act);
                let mid = lo + (hi - lo) / 2;
                (mid * bins / n).min(bins - 1)
            }
        } else {
            (((i64::from(act) - i64::from(min_act)) * (bins as i64 - 1) + span / 2) / span)
                .clamp(0, bins as i64 - 1) as usize
        };
        *seg = bin as u8;
        sums[bin] += i64::from(act);
        counts[bin] += 1;
    }
    for (bin, slot) in alt_q.iter_mut().enumerate().take(bins) {
        let log2 = if counts[bin] > 0 {
            (sums[bin] / counts[bin] as i64) as i32
        } else {
            (i64::from(min_act) + span * bin as i64 / (bins as i64 - 1).max(1)) as i32
        };
        *slot = Some(tpl::quant_of(log2).0.max(floor));
    }
    (alt_q, true)
}

#[cold]
#[inline(never)]
fn temporal_match_count(
    map: &[u8],
    prev: &FrameSegmentIdMap,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
) -> usize {
    let sb_mi = (sb_size >> 2).max(1);
    let mut matches = 0usize;
    for sb_row in 0..sb_rows {
        for sb_col in 0..sb_cols {
            let idx = sb_row * sb_cols + sb_col;
            if prev.block_min(sb_row * sb_mi, sb_col * sb_mi, sb_mi, sb_mi) == map[idx] {
                matches += 1;
            }
        }
    }
    matches
}

/// Computes block `(SAD, SATD)` with the reference backend.
/// Returns `None` if the region is not a valid power-of-two `BlockDims` or
/// falls outside `src`/`ref_plane`.
#[cold]
#[inline(never)]
fn plane_dist<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    src: PlaneSlice<'_, T>,
    ref_plane: splot_recon::PlaneRef<'_, T>,
    (x0, y0): (usize, usize),
    (rx0, ry0): (usize, usize),
    (w, h): (usize, usize),
) -> Option<(u64, u64)> {
    let dims = crate::kernels::BlockDims::new(w, h).ok()?;
    let rect = ref_plane.visible_rect();
    let (src_stride, ref_stride) = (src.stride_samples(), ref_plane.stride_samples());
    let src_start = y0.checked_mul(src_stride)?.checked_add(x0)?;
    let src_need = (h - 1).checked_mul(src_stride)?.checked_add(w)?;
    let src_slice = src
        .samples()
        .get(src_start..src_start.checked_add(src_need)?)?;
    let ref_start = rect
        .y()
        .checked_add(ry0)?
        .checked_mul(ref_stride)?
        .checked_add(rect.x().checked_add(rx0)?)?;
    let ref_need = (h - 1).checked_mul(ref_stride)?.checked_add(w)?;
    let ref_slice = ref_plane
        .samples()
        .get(ref_start..ref_start.checked_add(ref_need)?)?;
    let sad = u64::from(crate::kernels::sad_with(
        Some(backend),
        (src_slice, src_stride),
        (ref_slice, ref_stride),
        dims,
    ));
    let satd = if sad == 0 {
        0
    } else {
        crate::kernels::satd_with(
            Some(backend),
            (src_slice, src_stride),
            (ref_slice, ref_stride),
            dims,
        )
    };
    Some((sad, satd))
}

/// Computes the warped integer displacement `(dx, dy)` at `(cx, cy)` for
/// an active global motion model `[tx, ty, m2, m3, m4, m5]`.
fn global_displacement(model: [i32; 6], cx: usize, cy: usize) -> (isize, isize) {
    let [tx, ty, m2, m3, m4, m5] = model;
    let (cx, cy) = (cx as i64, cy as i64);
    let u = (i64::from(m2) * cx + i64::from(m3) * cy + i64::from(tx) + (1 << 15)) >> 16;
    let v = (i64::from(m4) * cx + i64::from(m5) * cy + i64::from(ty) + (1 << 15)) >> 16;
    ((u - cx) as isize, (v - cy) as isize)
}

/// Computes mean-removed (AC) SAD in 8-bit sample scale across `(w, h)`.
fn centered_sad_8<T: ReconSample>(
    src: PlaneSlice<'_, T>,
    ref_plane: splot_recon::PlaneRef<'_, T>,
    (x0, y0): (usize, usize),
    (rx0, ry0): (usize, usize),
    (w, h): (usize, usize),
    shift: u32,
) -> Option<u64> {
    let rect = ref_plane.visible_rect();
    let (src_stride, ref_stride) = (src.stride_samples(), ref_plane.stride_samples());
    let src_samples = src.samples();
    let ref_samples = ref_plane.samples();
    let mut sum_diff = 0i64;
    let count = (w * h) as i64;
    if count == 0 {
        return Some(0);
    }
    for dy in 0..h {
        let s_row =
            src_samples.get((y0 + dy) * src_stride + x0..(y0 + dy) * src_stride + x0 + w)?;
        let r_base = (rect.y() + ry0 + dy) * ref_stride + rect.x() + rx0;
        let r_row = ref_samples.get(r_base..r_base + w)?;
        for (&s, &r) in s_row.iter().zip(r_row) {
            sum_diff += i64::from(s.to_u16()) - i64::from(r.to_u16());
        }
    }
    let mean_diff = sum_diff / count;
    let mut ac_sad = 0u64;
    for dy in 0..h {
        let s_row = &src_samples[(y0 + dy) * src_stride + x0..(y0 + dy) * src_stride + x0 + w];
        let r_base = (rect.y() + ry0 + dy) * ref_stride + rect.x() + rx0;
        let r_row = &ref_samples[r_base..r_base + w];
        for (&s, &r) in s_row.iter().zip(r_row) {
            let err = i64::from(s.to_u16()) - i64::from(r.to_u16()) - mean_diff;
            ac_sad += err.unsigned_abs();
        }
    }
    Some(ac_sad >> shift)
}

/// Assigns static / low-distortion superblocks on an inter frame to
/// [`SKIP_SEGMENT`] (`SEG_LVL_SKIP`) or [`GLOBALMV_SEGMENT`]
/// (`SEG_LVL_GLOBALMV`) based on luma and chroma SAD/SATD against
/// `skip_segment_ref`, using warped coordinates when `global_model` is active.
#[cold]
#[inline(never)]
fn assign_static_segments<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    map: &mut [u8],
    source: [Option<PlaneSlice<'_, T>>; 3],
    ref_frame: &DecodedFrame<T>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (qindex, bit_depth, chroma): (u32, BitDepth, ChromaFormatIdc),
    global_model: Option<[i32; 6]>,
) {
    let frame_ref = ref_frame.as_frame_ref();
    let Some(ref_y) = frame_ref.plane(PlaneId::Y) else {
        return;
    };
    let Some(luma) = source[0] else {
        return;
    };
    let (width, height) = (luma.width(), luma.height());
    let vis = ref_y.visible_size();
    if vis.width() < width || vis.height() < height {
        return;
    }
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let q8 = crate::rd::qindex_8bit(qindex, bit_depth).max(1);
    if q8 < 48 {
        return;
    }
    let zero_motion = global_model.is_none_or(|m| m == [0, 0, 1 << 16, 0, 0, 1 << 16]);
    let skip_sad_x8 = if q8 < 96 {
        2u64
    } else if q8 < 144 {
        4u64
    } else {
        8u64
    };
    let skip_satd_px = u64::from((q8 / 16).clamp(4, 16));
    let globalmv_sad_px = u64::from((q8 / 64).clamp(1, 2));
    let globalmv_satd_px = u64::from((q8 / 12).clamp(6, 20));
    let uniform_dc_sad_px = u64::from((q8 / 8).clamp(4, 16));
    let (sub_x_flag, sub_y_flag) = chroma.subsampling();
    let (sub_x, sub_y) = (usize::from(sub_x_flag), usize::from(sub_y_flag));
    let chroma_planes = [(PlaneId::U, source[1]), (PlaneId::V, source[2])];

    for sb_row in 0..sb_rows {
        let y0 = sb_row * sb_size;
        let y1 = (y0 + sb_size).min(height);
        for sb_col in 0..sb_cols {
            let x0 = sb_col * sb_size;
            let x1 = (x0 + sb_size).min(width);
            let (bw, bh) = (x1 - x0, y1 - y0);
            let pixels = (bw * bh) as u64;
            if pixels == 0 {
                continue;
            }
            let (dx, dy) = if zero_motion {
                (0, 0)
            } else if let Some(model) = global_model {
                global_displacement(model, x0 + bw / 2, y0 + bh / 2)
            } else {
                (0, 0)
            };
            let (rx0, ry0) = (x0 as isize + dx, y0 as isize + dy);
            if rx0 < 0
                || ry0 < 0
                || rx0 as usize + bw > vis.width()
                || ry0 as usize + bh > vis.height()
            {
                continue;
            }
            let Some((sad, satd)) = plane_dist(
                backend,
                luma,
                ref_y,
                (x0, y0),
                (rx0 as usize, ry0 as usize),
                (bw, bh),
            ) else {
                continue;
            };
            let (sad_8, satd_8) = (sad >> shift, satd >> (shift + 4));
            let mut allow_skip = zero_motion
                && (sad == 0
                    || (sad_8.saturating_mul(8) <= pixels.saturating_mul(skip_sad_x8)
                        && satd_8 <= pixels.saturating_mul(skip_satd_px)));
            let mut allow_globalmv = allow_skip
                || (sad_8 <= pixels.saturating_mul(globalmv_sad_px)
                    && satd_8 <= pixels.saturating_mul(globalmv_satd_px))
                || (sad_8 <= pixels.saturating_mul(uniform_dc_sad_px)
                    && centered_sad_8(
                        luma,
                        ref_y,
                        (x0, y0),
                        (rx0 as usize, ry0 as usize),
                        (bw, bh),
                        shift,
                    )
                    .is_some_and(|ac| ac <= pixels.saturating_mul(uniform_dc_sad_px / 2)));
            if allow_globalmv && sad > 0 && (bw > 16 || bh > 16) {
                let is_uniform_dc = sad_8 > pixels.saturating_mul(globalmv_sad_px);
                for qy in (0..bh).step_by(16) {
                    let qh = 16.min(bh - qy);
                    for qx in (0..bw).step_by(16) {
                        let qw = 16.min(bw - qx);
                        let q_pixels = (qw * qh) as u64;
                        let Some((qsad, qsatd)) = plane_dist(
                            backend,
                            luma,
                            ref_y,
                            (x0 + qx, y0 + qy),
                            (rx0 as usize + qx, ry0 as usize + qy),
                            (qw, qh),
                        ) else {
                            allow_skip = false;
                            allow_globalmv = false;
                            break;
                        };
                        let (qsad_8, qsatd_8) = (qsad >> shift, qsatd >> (shift + 4));
                        allow_skip &= qsad == 0
                            || (qsad_8.saturating_mul(4) <= q_pixels.saturating_mul(skip_sad_x8)
                                && qsatd_8 <= q_pixels.saturating_mul(skip_satd_px * 2));
                        if !is_uniform_dc {
                            allow_globalmv &= qsad_8 <= q_pixels.saturating_mul(uniform_dc_sad_px)
                                && qsatd_8 <= q_pixels.saturating_mul(globalmv_satd_px * 2);
                        }
                    }
                    if !allow_globalmv {
                        break;
                    }
                }
            }
            if allow_globalmv {
                for (plane_id, view) in chroma_planes {
                    let (Some(samples), Some(ref_c)) = (view, frame_ref.plane(plane_id)) else {
                        continue;
                    };
                    let (cw, ch) = (samples.width(), samples.height());
                    if cw == 0 || ch == 0 {
                        continue;
                    }
                    let c_vis = ref_c.visible_size();
                    if c_vis.width() < cw || c_vis.height() < ch {
                        return;
                    }
                    let cx0 = x0 >> sub_x;
                    let cx1 = x1.div_ceil(1 << sub_x).min(cw);
                    let cy0 = y0 >> sub_y;
                    let cy1 = y1.div_ceil(1 << sub_y).min(ch);
                    let (cbw, cbh) = (cx1.saturating_sub(cx0), cy1.saturating_sub(cy0));
                    let c_pixels = (cbw * cbh) as u64;
                    if c_pixels == 0 {
                        continue;
                    }
                    let (crx0, cry0) = (cx0 as isize + (dx >> sub_x), cy0 as isize + (dy >> sub_y));
                    if crx0 < 0
                        || cry0 < 0
                        || crx0 as usize + cbw > c_vis.width()
                        || cry0 as usize + cbh > c_vis.height()
                    {
                        allow_skip = false;
                        allow_globalmv = false;
                        break;
                    }
                    let Some((c_sad, c_satd)) = plane_dist(
                        backend,
                        samples,
                        ref_c,
                        (cx0, cy0),
                        (crx0 as usize, cry0 as usize),
                        (cbw, cbh),
                    ) else {
                        allow_skip = false;
                        allow_globalmv = false;
                        break;
                    };
                    let (c_sad_8, c_satd_8) = (c_sad >> shift, c_satd >> (shift + 4));
                    allow_skip &= c_sad == 0
                        || (c_sad_8.saturating_mul(8) <= c_pixels.saturating_mul(skip_sad_x8)
                            && c_satd_8 <= c_pixels.saturating_mul(skip_satd_px));
                    allow_globalmv &= (c_sad_8 <= c_pixels.saturating_mul(globalmv_sad_px)
                        && c_satd_8 <= c_pixels.saturating_mul(globalmv_satd_px))
                        || (c_sad_8 <= c_pixels.saturating_mul(uniform_dc_sad_px)
                            && centered_sad_8(
                                samples,
                                ref_c,
                                (cx0, cy0),
                                (crx0 as usize, cry0 as usize),
                                (cbw, cbh),
                                shift,
                            )
                            .is_some_and(|ac| {
                                ac <= c_pixels.saturating_mul(uniform_dc_sad_px / 2)
                            }));
                }
            }
            let idx = sb_row * sb_cols + sb_col;
            if allow_skip {
                map[idx] = SKIP_SEGMENT;
            } else if allow_globalmv {
                map[idx] = GLOBALMV_SEGMENT;
            }
        }
    }
}

/// Builds 4 distinct QM sets (`pic_qm_num_minus_1 = 3`) in `0..=14` with set 0
/// equal to `base_level` (used by `> 8x8` transforms and `USER_QM_LEVEL`).
#[cold]
#[inline(never)]
pub(crate) fn segment_qm_levels(base_level: u8) -> SegmentQmLevels {
    let l0 = base_level.min(14);
    let start = l0.clamp(2, 13) - 2;
    let mut levels = [l0, 0, 0, 0];
    let mut next = 1usize;
    for candidate in start..=start + 3 {
        if candidate != l0 && next < 4 {
            levels[next] = candidate;
            next += 1;
        }
    }
    let mut seg_indices = [0u8; MAX_SEGMENTS];
    seg_indices[0] = 3;
    seg_indices[1] = 3;
    seg_indices[2] = 0;
    seg_indices[3] = 0;
    seg_indices[4] = 2;
    seg_indices[5] = 2;
    seg_indices[6] = 1;
    seg_indices[7] = 1;
    seg_indices[8] = 1;
    SegmentQmLevels {
        count: 4,
        levels,
        seg_indices,
    }
}

/// Derives the `lambda_log2` offset in Q8 octaves from `header.alt_q[segment]`,
/// returning `0` when disabled or when `psnr_aq > 0 && xpsnr_aq == 0`.
#[cold]
#[inline(never)]
pub(crate) fn segment_lambda_log2(
    preset: &PresetParams,
    header: Option<&EncoderSegmentation>,
    segment: u8,
) -> i32 {
    if preset.psnr_aq > 0 && preset.xpsnr_aq == 0 {
        return 0;
    }
    let idx = usize::from(segment);
    let Some(dq) = header.and_then(|seg| seg.alt_q.get(idx).copied().flatten()) else {
        return 0;
    };
    if preset.segmentation == 1 {
        tpl::SEGMENT_LAMBDA_LOG2.get(idx).copied().unwrap_or(0)
    } else if preset.segmentation >= 2 {
        i32::from(tpl::quant_of(i32::from(dq) * 256 / tpl::QINDEX_PER_IMPORTANCE_OCTAVE as i32).1)
    } else {
        0
    }
}

/// Builds a valid inter `GLOBALMV` partition tree on `skip_segment_ref` for a
/// superblock whose segment enables `SEG_LVL_SKIP` or `SEG_LVL_GLOBALMV`.
#[cold]
#[inline(never)]
pub(crate) fn forced_globalmv_tree(
    syntax: &IntraTileSyntax,
    root: PartitionNode,
    preset: &PresetParams,
) -> core::result::Result<PartitionTree, TileWriterError> {
    let skip_ref = syntax
        .skip_segment_ref()
        .ok_or(TileWriterError::Unsupported(
            "skip_segment_ref on intra frame",
        ))?;
    let choice = LeafChoice::inter(InterPrediction::Single(InterModes {
        ref_frame: skip_ref,
        mode: InterMode::Global,
        drl: 0,
        mv: MotionVector::default(),
        filter: InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    }));
    build_forced_node(syntax, root, choice, preset.large_inter)
}

#[cold]
#[inline(never)]
fn build_forced_node(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    choice: LeafChoice,
    large_inter: bool,
) -> core::result::Result<PartitionTree, TileWriterError> {
    if !syntax.in_frame(node) {
        return Ok(PartitionTree::Leaf(LeafChoice::DC));
    }
    let options = syntax.partition_options(node)?;
    let split_kind = if let Some(partition) = options.unread().filter(|&p| p != Partition::None) {
        Some(partition)
    } else if !options.allows(Partition::None) {
        [Partition::Split, Partition::Horz, Partition::Vert]
            .into_iter()
            .find(|&p| options.allows(p))
    } else {
        let (w, h) = node.dimensions()?;
        (!large_inter && w.max(h) > 64 && options.allows(Partition::Split))
            .then_some(Partition::Split)
    };
    if let Some(kind) = split_kind {
        let children = syntax
            .children(node, kind)?
            .into_iter()
            .map(|child| build_forced_node(syntax, child, choice, large_inter))
            .collect::<core::result::Result<Vec<_>, _>>()?;
        return Ok(PartitionTree::Split { kind, children });
    }
    Ok(PartitionTree::Leaf(choice))
}
