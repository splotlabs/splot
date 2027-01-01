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
use splot_recon::{
    BitDepth, DecodedFrame, InterpolationFilter, PlaneId, PlaneSlice, PreparedWarpPrediction,
    ReconSample, WarpPredictBlockParams, WarpShear,
};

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
        Option<splot_core::headers::frame::QmSetLevels>,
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
        (
            qindex,
            bit_depth,
            chroma,
            view.transform_quant_entropy.separate_uv_delta_q,
        ),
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
        tools.0.qm_levels = None;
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
    (qindex, bit_depth, chroma, separate_uv): (u32, BitDepth, ChromaFormatIdc, bool),
    frame_qm_levels: Option<splot_core::headers::frame::QmSetLevels>,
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
        |imp| {
            tpl::FrameImportance { strength: 0, ..imp }
                .superblock_quant(grid)
                .into_iter()
                .map(|(_, l)| i32::from(l))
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
    let force_integer_mv = probe.is_some_and(|core| {
        core.force_integer_mv
            .or_else(|| core.inter.as_ref().and_then(|inter| inter.force_integer_mv))
            .unwrap_or(false)
    });

    let mut map = vec![0u8; activity.len()];
    if let Some((model, ref_frame)) = skip_ref {
        let quant = (qindex, bit_depth, chroma, force_integer_mv);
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
    if !has_spread && skip_mask == 0 && globalmv_mask == 0 && frame_qm_levels.is_none() {
        return Ok(None);
    }

    let temporal_update = inter_eligible
        && probe
            .and_then(|core| refs.primary_segment_map(core))
            .is_some_and(|prev| temporal_match_count(&map, &prev, grid) * 100 >= map.len() * 55);

    let band = crate::tx_choice::qm_band(preset.quant_matrices);
    let qm = frame_qm_levels
        .map(|base| segment_qm_levels(base, band, chroma.is_monochrome(), separate_uv));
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

/// Computes block `(SAD, SATD)` between `src` at `(x0, y0)` and `(ref_buf, ref_stride)`.
#[cold]
#[inline(never)]
fn slice_dist<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    src: PlaneSlice<'_, T>,
    (x0, y0): (usize, usize),
    (ref_buf, ref_stride): (&[T], usize),
    (w, h): (usize, usize),
) -> Option<(u64, u64)> {
    let dims = crate::kernels::BlockDims::new(w, h).ok()?;
    let src_stride = src.stride_samples();
    let src_start = y0.checked_mul(src_stride)?.checked_add(x0)?;
    let src_need = (h - 1).checked_mul(src_stride)?.checked_add(w)?;
    let src_slice = src
        .samples()
        .get(src_start..src_start.checked_add(src_need)?)?;
    let ref_need = (h - 1).checked_mul(ref_stride)?.checked_add(w)?;
    let ref_slice = ref_buf.get(..ref_need)?;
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

/// Prepares the `GLOBALMV` reference block `[x0, y0, bw, bh]` (`pred` via exact
/// `WarpShear` when available, else integer `GLOBALMV` shift in `ref_plane`).
/// Returns `(samples, stride, exact_prediction)`.
#[cold]
#[inline(never)]
fn prepare_globalmv_slice<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    ref_plane: splot_recon::PlaneRef<'a, T>,
    [x0, y0, bw, bh]: [usize; 4],
    (sx, sy): (u8, u8),
    (gm_model, force_integer_mv, bit_depth, is_scaled): (Option<[i32; 6]>, bool, BitDepth, bool),
    pred: &'a mut Vec<T>,
) -> Option<(&'a [T], usize, bool)> {
    let rect = ref_plane.visible_rect();
    let vis = ref_plane.visible_size();
    let ref_stride = ref_plane.stride_samples();
    let ref_origin = rect.y().checked_mul(ref_stride)?.checked_add(rect.x())?;
    let slice_at = |rx: usize, ry: usize| -> Option<(&'a [T], usize)> {
        let start = ref_origin + ry.checked_mul(ref_stride)? + rx;
        let need = (bh - 1).checked_mul(ref_stride)?.checked_add(bw)?;
        Some((
            ref_plane.samples().get(start..start.checked_add(need)?)?,
            ref_stride,
        ))
    };
    let Some(gm) = gm_model else {
        let (buf, stride) = slice_at(x0, y0)?;
        return Some((buf, stride, true));
    };
    if !force_integer_mv && !is_scaled && bw >= 8 && bh >= 8 {
        let (shear, vw, vh) = (WarpShear::new(gm)?, vis.width(), vis.height());
        let view =
            PlaneSlice::from_strided(ref_plane.samples().get(ref_origin..)?, ref_stride, vw, vh)
                .ok()?;
        let params = WarpPredictBlockParams {
            warp_params: gm,
            block_x: i32::try_from(x0).ok()?,
            block_y: i32::try_from(y0).ok()?,
            subsampling_x: sx,
            subsampling_y: sy,
            reference_scale_x: 1 << 14,
            reference_scale_y: 1 << 14,
            first_x: 0,
            first_y: 0,
            last_x: i32::try_from(vw).ok()? - 1,
            last_y: i32::try_from(vh).ok()? - 1,
            bit_depth,
        };
        let warp = PreparedWarpPrediction::with_shear(&params, shear).ok()?;
        let area = bw * bh;
        pred.resize(pred.len().max(area), T::default());
        warp.predict_clipped_into_with(backend, &view, [x0, y0, bw, bh], &mut pred[..area], bw)
            .ok()?;
        return Some((&pred[..area], bw, true));
    }
    let (lx, ly) = (
        ((x0 << sx) + (bw << sx) / 2) as i64,
        ((y0 << sy) + (bh << sy) / 2) as i64,
    );
    let [m0, m1, m2, m3] =
        [2, 3, 4, 5].map(|i| i64::from(gm[i]) - if i == 2 || i == 5 { 1 << 16 } else { 0 });
    let dx = ((m0 * lx + m1 * ly + i64::from(gm[0]) + (1 << 15)) >> 16) >> sx;
    let dy = ((m2 * lx + m3 * ly + i64::from(gm[1]) + (1 << 15)) >> 16) >> sy;
    let rx = isize::try_from(x0).ok()? + isize::try_from(dx).ok()?;
    let ry = isize::try_from(y0).ok()? + isize::try_from(dy).ok()?;
    if rx < 0 || ry < 0 || rx as usize + bw > vis.width() || ry as usize + bh > vis.height() {
        return None;
    }
    let (buf, stride) = slice_at(rx as usize, ry as usize)?;
    Some((buf, stride, gm == [0, 0, 1 << 16, 0, 0, 1 << 16]))
}

/// Computes mean-removed (AC) SAD in 8-bit sample scale across `(w, h)`.
fn centered_sad_8<T: ReconSample>(
    src: PlaneSlice<'_, T>,
    (x0, y0): (usize, usize),
    (ref_buf, ref_stride): (&[T], usize),
    (w, h): (usize, usize),
    shift: u32,
) -> Option<u64> {
    let src_stride = src.stride_samples();
    let src_samples = src.samples();
    let mut sum_diff = 0i64;
    let count = (w * h) as i64;
    if count == 0 {
        return Some(0);
    }
    for dy in 0..h {
        let s_row =
            src_samples.get((y0 + dy) * src_stride + x0..(y0 + dy) * src_stride + x0 + w)?;
        let r_base = dy * ref_stride;
        let r_row = ref_buf.get(r_base..r_base + w)?;
        for (&s, &r) in s_row.iter().zip(r_row) {
            sum_diff += i64::from(s.to_u16()) - i64::from(r.to_u16());
        }
    }
    let mean_diff = sum_diff / count;
    let mut ac_sad = 0u64;
    for dy in 0..h {
        let s_row = &src_samples[(y0 + dy) * src_stride + x0..(y0 + dy) * src_stride + x0 + w];
        let r_base = dy * ref_stride;
        let r_row = &ref_buf[r_base..r_base + w];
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
/// `skip_segment_ref` (`GLOBALMV` warp when `global_model` is active).
#[cold]
#[inline(never)]
fn assign_static_segments<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    map: &mut [u8],
    source: [Option<PlaneSlice<'_, T>>; 3],
    ref_frame: &DecodedFrame<T>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (qindex, bit_depth, chroma, force_integer_mv): (u32, BitDepth, ChromaFormatIdc, bool),
    global_model: Option<[i32; 6]>,
) {
    let frame_ref = ref_frame.as_frame_ref();
    let (Some(ref_y), Some(luma)) = (frame_ref.plane(PlaneId::Y), source[0]) else {
        return;
    };
    let ((width, height), vis) = ((luma.width(), luma.height()), ref_y.visible_size());
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let q8 = crate::rd::qindex_8bit(qindex, bit_depth).max(1);
    if vis.width() < width || vis.height() < height || q8 < 48 {
        return;
    }
    let skip_sad_x8 = if q8 < 96 {
        2u64
    } else if q8 < 144 {
        4u64
    } else if q8 < 168 {
        8u64
    } else {
        12u64
    };
    let skip_satd_px = u64::from((q8 / 16).clamp(4, 16));
    let globalmv_sad_px = u64::from((q8 / 64).clamp(1, 2));
    let globalmv_satd_px = u64::from((q8 / 12).clamp(6, 20));
    let uniform_dc_sad_px = u64::from((q8 / 8).clamp(4, 16));
    let (sub_x_flag, sub_y_flag) = chroma.subsampling();
    let (sub_x, sub_y, sub_u8) = (
        usize::from(sub_x_flag),
        usize::from(sub_y_flag),
        (u8::from(sub_x_flag), u8::from(sub_y_flag)),
    );
    let mut pred = Vec::new();
    let mut eval = |src_p, ref_p, [bx, by, bw, bh]: [usize; 4], sub, is_sc, check_sub| {
        let ctx = (global_model, force_integer_mv, bit_depth, is_sc);
        let (ref_buf, ref_stride, exact_pred) =
            prepare_globalmv_slice(backend, ref_p, [bx, by, bw, bh], sub, ctx, &mut pred)?;
        let (sad, satd) = slice_dist(backend, src_p, (bx, by), (ref_buf, ref_stride), (bw, bh))?;
        let pixels = (bw * bh) as u64;
        let (sad_8, satd_8) = (sad >> shift, satd >> (shift + 4));
        let mut allow_skip = exact_pred
            && (sad == 0
                || (sad_8.saturating_mul(8) <= pixels.saturating_mul(skip_sad_x8)
                    && satd_8 <= pixels.saturating_mul(skip_satd_px)));
        let mut allow_globalmv = allow_skip
            || (sad_8 <= pixels.saturating_mul(globalmv_sad_px)
                && satd_8 <= pixels.saturating_mul(globalmv_satd_px))
            || (sad_8 <= pixels.saturating_mul(uniform_dc_sad_px)
                && centered_sad_8(src_p, (bx, by), (ref_buf, ref_stride), (bw, bh), shift)
                    .is_some_and(|ac| ac <= pixels.saturating_mul(uniform_dc_sad_px / 2)));
        if check_sub && allow_globalmv && sad > 0 && (bw > 16 || bh > 16) {
            let is_uniform_dc = sad_8 > pixels.saturating_mul(globalmv_sad_px);
            for qy in (0..bh).step_by(16) {
                let qh = 16.min(bh - qy);
                for qx in (0..bw).step_by(16) {
                    let qw = 16.min(bw - qx);
                    let q_pixels = (qw * qh) as u64;
                    let sub_ref = &ref_buf[qy * ref_stride + qx..];
                    let (qsad, qsatd) = slice_dist(
                        backend,
                        src_p,
                        (bx + qx, by + qy),
                        (sub_ref, ref_stride),
                        (qw, qh),
                    )?;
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
        Some((allow_skip, allow_globalmv))
    };

    for sb_row in 0..sb_rows {
        let (y0, y1) = (sb_row * sb_size, ((sb_row + 1) * sb_size).min(height));
        for sb_col in 0..sb_cols {
            let (x0, x1) = (sb_col * sb_size, ((sb_col + 1) * sb_size).min(width));
            let (bw, bh) = (x1 - x0, y1 - y0);
            if bw * bh == 0 {
                continue;
            }
            let l_sc = vis.width() != width || vis.height() != height;
            let Some((mut allow_skip, mut allow_globalmv)) =
                eval(luma, ref_y, [x0, y0, bw, bh], (0, 0), l_sc, true)
            else {
                continue;
            };
            if allow_globalmv {
                for (plane_id, view) in [(PlaneId::U, source[1]), (PlaneId::V, source[2])] {
                    let (Some(samples), Some(ref_c)) = (view, frame_ref.plane(plane_id)) else {
                        continue;
                    };
                    let ((cw, ch), c_vis) =
                        ((samples.width(), samples.height()), ref_c.visible_size());
                    if cw == 0 || ch == 0 {
                        continue;
                    }
                    if c_vis.width() < cw || c_vis.height() < ch {
                        return;
                    }
                    let (cx0, cy0) = (x0 >> sub_x, y0 >> sub_y);
                    let (cbw, cbh) = (
                        x1.div_ceil(1 << sub_x).min(cw).saturating_sub(cx0),
                        y1.div_ceil(1 << sub_y).min(ch).saturating_sub(cy0),
                    );
                    if cbw * cbh == 0 {
                        continue;
                    }
                    let c_sc = c_vis.width() != cw || c_vis.height() != ch;
                    let Some((c_skip, c_gm)) =
                        eval(samples, ref_c, [cx0, cy0, cbw, cbh], sub_u8, c_sc, false)
                    else {
                        (allow_skip, allow_globalmv) = (false, false);
                        break;
                    };
                    allow_skip &= c_skip;
                    allow_globalmv &= c_gm;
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

/// Builds 4 distinct QM sets (`pic_qm_num_minus_1 = 3`) inside `band` with
/// set 0 equal to `base` (mandatory for all `> 8x8` transforms per § 7.14.4),
/// sets `1..=3` ordered from steepest to flattest, and per-plane `qm_u`/`qm_v`
/// delta preserved within `band` (or `0` when monochrome).
#[cold]
#[inline(never)]
pub(crate) fn segment_qm_levels(
    base: splot_core::headers::frame::QmSetLevels,
    (lo, hi): (u8, u8),
    is_monochrome: bool,
    separate_uv: bool,
) -> SegmentQmLevels {
    use splot_core::headers::frame::{MAX_PIC_QM_NUM, QmSetLevels};

    let hi = hi.min(14);
    let lo = lo.min(hi);
    let l0 = base.qm_y.clamp(lo, hi);
    let start = l0.saturating_sub(2).clamp(lo, hi.saturating_sub(3));
    let delta_u = i16::from(base.qm_u) - i16::from(base.qm_y);
    let delta_v = i16::from(base.qm_v) - i16::from(base.qm_y);
    let make_set = |qm_y: u8| {
        if is_monochrome {
            QmSetLevels {
                qm_y,
                qm_u: 0,
                qm_v: 0,
            }
        } else {
            let qm_u = (i16::from(qm_y) + delta_u).clamp(i16::from(lo), i16::from(hi)) as u8;
            let qm_v = if separate_uv {
                (i16::from(qm_y) + delta_v).clamp(i16::from(lo), i16::from(hi)) as u8
            } else {
                qm_u
            };
            QmSetLevels { qm_y, qm_u, qm_v }
        }
    };
    let mut levels = [make_set(l0); MAX_PIC_QM_NUM];
    let mut next = 1usize;
    for candidate in start..=(start + 3).min(hi) {
        if candidate != l0 && next < MAX_PIC_QM_NUM {
            levels[next] = make_set(candidate);
            next += 1;
        }
    }
    let mut seg_indices = [0u8; MAX_SEGMENTS];
    seg_indices[0] = 3;
    seg_indices[1] = 3;
    seg_indices[4] = 2;
    seg_indices[5] = 2;
    seg_indices[6] = 1;
    seg_indices[7] = 1;
    SegmentQmLevels {
        count: next as u8,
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
