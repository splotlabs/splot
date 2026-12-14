// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header `segmentation_params()` writer (§ 5.18.7.1, `ENC-BITSTREAM-WRITER`).

use crate::write::guard::{WriteResult, reject_fh};
use splot_core::headers::frame::SegmentationParams;
use splot_core::headers::sequence::SequenceSegmentConfig;
use splot_core::hls::MultiFrameHeaderRecord;
use splot_core::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use splot_core::write::BitWriter;
use splot_core::write::segment::write_seg_info;

const SEG_LVL_SKIP: usize = 1;
const ALL_DISABLED: [[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS] =
    [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];

fn derive_seg_params(
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> (bool, bool, Option<SegmentInfo>) {
    if let Some((mfh_ext, mfh_allow, mfh_info)) = mfh.and_then(MultiFrameHeaderRecord::seg_info) {
        let have = mfh_ext == seg.enable_ext_seg;
        (have, have && mfh_allow, Some(mfh_info))
    } else if seg.seq_seg_info_present_flag {
        (
            true,
            seg.seq_allow_seg_info_change.unwrap_or(false),
            seg.segment_info,
        )
    } else {
        (false, false, None)
    }
}

fn derive_seg_id_state(
    features: &[[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS],
    max_segments: u8,
) -> (bool, u8) {
    let mut seg_id_pre_skip = false;
    let mut last_active_seg_id = 0u8;
    for (i, segment) in features
        .iter()
        .enumerate()
        .take((max_segments as usize).min(MAX_SEGMENTS))
    {
        for (j, feature) in segment.iter().enumerate() {
            if feature.enabled {
                last_active_seg_id = i as u8;
                if j >= SEG_LVL_SKIP {
                    seg_id_pre_skip = true;
                }
            }
        }
    }
    (seg_id_pre_skip, last_active_seg_id)
}

/// Writes `segmentation_params()` (AV2 v1.0.0 § 5.18.7.1), the exact inverse of [`splot_core::headers::frame::parse_segmentation_params`].
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_segmentation_params(
    writer: &mut BitWriter,
    params: &SegmentationParams,
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> WriteResult<()> {
    write_inter_segmentation_params(writer, params, (seg, mfh), None)
}

/// Writes inter `segmentation_params()` (AV2 v1.0.0 § 5.18.7.1); `coded_map` is `None` when no primary reference exists (omits map flags), `Some(false)` for regular inter frames (codes update and temporal flags), or `Some(true)` for switch frames (codes update flag only).
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_inter_segmentation_params(
    writer: &mut BitWriter,
    params: &SegmentationParams,
    (seg, mfh): (&SequenceSegmentConfig, Option<&MultiFrameHeaderRecord>),
    coded_map: Option<bool>,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(params.segmentation_enabled)?;
        if params.segmentation_enabled {
            let (have_seg_params, allow_change, reuse_source) = derive_seg_params(seg, mfh);
            if allow_change {
                w.write_flag(params.reuse_seg_info)?;
            } else {
                reject_fh(
                    params.reuse_seg_info != have_seg_params,
                    "segmentation_reuse_seg_info",
                )?;
            }
            if params.reuse_seg_info {
                let source = reuse_source.map_or(ALL_DISABLED, |info| info.features);
                reject_fh(params.features != source, "segmentation_reuse_features")?;
            } else {
                let info = SegmentInfo {
                    num_segments: (seg.max_segments as usize).min(MAX_SEGMENTS) as u8,
                    features: params.features,
                };
                write_seg_info(w, &info, seg.max_segments)?;
            }
            if let Some(frame_is_switch) = coded_map {
                w.write_flag(params.segmentation_update_map)?;
                if params.segmentation_update_map && !frame_is_switch {
                    w.write_flag(params.segmentation_temporal_update)?;
                } else {
                    reject_fh(
                        params.segmentation_temporal_update,
                        "segmentation_temporal_update",
                    )?;
                }
            } else {
                reject_fh(!params.segmentation_update_map, "segmentation_update_map")?;
                reject_fh(
                    params.segmentation_temporal_update,
                    "segmentation_temporal_update",
                )?;
            }
        } else {
            reject_fh(
                params.reuse_seg_info,
                "segmentation_disabled_reuse_seg_info",
            )?;
            reject_fh(
                params.features != ALL_DISABLED,
                "segmentation_disabled_features",
            )?;
            reject_fh(
                params.segmentation_update_map,
                "segmentation_disabled_update_map",
            )?;
            reject_fh(
                params.segmentation_temporal_update,
                "segmentation_disabled_temporal_update",
            )?;
        }
        let (seg_id_pre_skip, last_active_seg_id) =
            derive_seg_id_state(&params.features, seg.max_segments);
        reject_fh(
            params.seg_id_pre_skip != seg_id_pre_skip,
            "segmentation_seg_id_pre_skip",
        )?;
        reject_fh(
            params.last_active_seg_id != last_active_seg_id,
            "segmentation_last_active_seg_id",
        )
    })
}

#[cfg(test)]
#[path = "frame_segmentation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "frame_segmentation_proptests.rs"]
mod proptests;
