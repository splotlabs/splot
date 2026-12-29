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

/// Lambda moves in Q8 octaves of the 9 activity `SEG_LVL_ALT_Q` segments under
/// `segmentation == 2`.
const EXT_LAMBDA_LOG2: [i32; 9] = [-224, -168, -112, -56, 0, 56, 112, 168, 224];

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
    let probe =
        (preset.segmentation == 2 && !plan.is_intra() && plan.switch.is_none() && !bru_enabled)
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

    let inter_eligible = !plan.is_intra() && plan.switch.is_none() && !bru_enabled;
    let skip_ref = if inter_eligible {
        probe
            .and_then(|core| refs.skip_segment_ref_slot(core))
            .filter(|&(list_idx, _)| global_models.get(list_idx).is_none_or(Option::is_none))
            .and_then(|(_, slot)| refs.reference_slot_frame(slot))
    } else {
        None
    };
    let temporal_update =
        inter_eligible && probe.is_some_and(|core| refs.has_compatible_primary_segment_map(core));

    let mut alt_q = [None; MAX_SEGMENTS];
    let activity_bins = if skip_ref.is_some() { 8 } else { 9 };
    for (slot, &log2) in alt_q.iter_mut().zip(&EXT_LAMBDA_LOG2).take(activity_bins) {
        *slot = Some(tpl::quant_of(log2).0.max(floor));
    }

    let mut map: Vec<u8> = activity
        .into_iter()
        .map(|log2| ext_activity_segment(log2, activity_bins as u8))
        .collect();

    let (skip_mask, globalmv_mask) = if let Some(ref_frame) = skip_ref {
        let quant = (qindex, bit_depth, chroma);
        let pair = source.depth_views().zip(ref_frame.as_ref());
        by_depth!(pair.map_err(coding("segmentation reference"))?, (source, ref_frame) => {
            assign_static_segments(refs.backend, &mut map, source, ref_frame, grid, quant);
        });
        (1u16 << SKIP_SEGMENT, 1u16 << GLOBALMV_SEGMENT)
    } else {
        (0, 0)
    };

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

/// Maps the lambda move `log2` of a superblock into `0..bins` (`bins` is 8 or 9) across `-256..=256`.
#[cold]
#[inline(never)]
const fn ext_activity_segment(log2: i32, bins: u8) -> u8 {
    let clamped = if log2 < -256 {
        -256
    } else if log2 > 256 {
        256
    } else {
        log2
    };
    let scaled = ((clamped + 256) * (bins as i32) / 513) as u8;
    if scaled >= bins { bins - 1 } else { scaled }
}

/// Computes block SAD with the reference backend.
/// Returns `None` if the region is not a valid power-of-two `BlockDims` or
/// falls outside `src`/`ref_plane`.
#[cold]
#[inline(never)]
fn plane_sad<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    src: PlaneSlice<'_, T>,
    ref_plane: splot_recon::PlaneRef<'_, T>,
    (x0, y0, w, h): (usize, usize, usize, usize),
) -> Option<u64> {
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
        .checked_add(y0)?
        .checked_mul(ref_stride)?
        .checked_add(rect.x().checked_add(x0)?)?;
    let ref_need = (h - 1).checked_mul(ref_stride)?.checked_add(w)?;
    let ref_slice = ref_plane
        .samples()
        .get(ref_start..ref_start.checked_add(ref_need)?)?;
    Some(u64::from(crate::kernels::sad_with(
        Some(backend),
        (src_slice, src_stride),
        (ref_slice, ref_stride),
        dims,
    )))
}

/// Assigns static / low-SAD superblocks on an inter frame to
/// [`SKIP_SEGMENT`] (`SEG_LVL_SKIP`) or [`GLOBALMV_SEGMENT`]
/// (`SEG_LVL_GLOBALMV`) based on luma and chroma SAD against
/// `skip_segment_ref`.
#[cold]
#[inline(never)]
fn assign_static_segments<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    map: &mut [u8],
    source: [Option<PlaneSlice<'_, T>>; 3],
    ref_frame: &DecodedFrame<T>,
    (sb_cols, sb_rows, sb_size): (usize, usize, usize),
    (qindex, bit_depth, chroma): (u32, BitDepth, ChromaFormatIdc),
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
    if q8 < 115 {
        return;
    }
    let skip_thresh = u64::from((q8 / 64).clamp(1, 2));
    let globalmv_thresh = u64::from((q8 / 12).clamp(4, 12));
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
            let Some(sad) = plane_sad(backend, luma, ref_y, (x0, y0, bw, bh)) else {
                continue;
            };
            let sad_8 = sad >> shift;
            let mut allow_skip =
                sad == 0 || sad_8.saturating_mul(2) <= pixels.saturating_mul(skip_thresh);
            let mut allow_globalmv = allow_skip || sad_8 <= pixels.saturating_mul(globalmv_thresh);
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
                    let Some(c_sad) = plane_sad(backend, samples, ref_c, (cx0, cy0, cbw, cbh))
                    else {
                        allow_skip = false;
                        allow_globalmv = false;
                        break;
                    };
                    let c_sad_8 = c_sad >> shift;
                    allow_skip &= c_sad == 0
                        || c_sad_8.saturating_mul(2) <= c_pixels.saturating_mul(skip_thresh);
                    allow_globalmv &= c_sad_8 <= c_pixels.saturating_mul(globalmv_thresh);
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
    SegmentQmLevels {
        count: 4,
        levels,
        seg_indices,
    }
}

/// Lambda move in Q8 octaves for `segment` under `preset.segmentation`.
/// Segments without `SEG_LVL_ALT_Q` (including reserved `SEG_LVL_GLOBALMV` /
/// `SEG_LVL_SKIP` segments on inter frames) keep a neutral lambda (`0`).
#[cold]
#[inline(never)]
pub(crate) fn segment_lambda_log2(
    preset: &PresetParams,
    header: Option<&EncoderSegmentation>,
    segment: u8,
) -> i32 {
    let idx = usize::from(segment);
    if header.is_some_and(|seg| seg.alt_q.get(idx).copied().flatten().is_none()) {
        return 0;
    }
    if preset.segmentation == 1 {
        tpl::SEGMENT_LAMBDA_LOG2.get(idx).copied().unwrap_or(0)
    } else if preset.segmentation >= 2 {
        EXT_LAMBDA_LOG2.get(idx).copied().unwrap_or(0)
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
