// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header `segmentation_params()` writer — the inverse of the § 5.18.7.1
//! `segmentation_params()` parser
//! ([`crate::headers::frame::parse_segmentation_params`];
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-1`) on the intra path
//! (`ENC-BITSTREAM-WRITER`).

use crate::headers::frame::{CoreSeqSegView, MfhSegView, SegmentationParams};
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::segment::{check_seg_info_encodable, write_seg_info};

const SEG_LVL_SKIP: usize = 1;

const ALL_DISABLED: [[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS] =
    [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];

fn derive_seg_params(
    seg: &CoreSeqSegView,
    mfh: Option<&MfhSegView>,
) -> (bool, bool, Option<SegmentInfo>) {
    if let Some(mfh) = mfh {
        let have = mfh.mfh_ext_seg_flag == seg.enable_ext_seg;
        (
            have,
            have && mfh.mfh_allow_seg_info_change,
            Some(mfh.mfh_segment_info),
        )
    } else if seg.seq_seg_info_present_flag {
        (true, seg.seq_allow_seg_info_change, seg.seq_segment_info)
    } else {
        (false, false, None)
    }
}

fn derive_seg_id_state(
    features: &[[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS],
    max_segments: u8,
) -> (bool, u8) {
    let count = (max_segments as usize).min(MAX_SEGMENTS);
    let mut seg_id_pre_skip = false;
    let mut last_active_seg_id = 0u8;
    for (i, segment) in features.iter().enumerate().take(count) {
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

/// Writes `segmentation_params()` (AV2 v1.0.0 § 5.18.7.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-1`) on the intra path, the exact
/// inverse of [`crate::headers::frame::parse_segmentation_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_segmentation_params(
    writer: &mut BitWriter,
    params: &SegmentationParams,
    seg: &CoreSeqSegView,
    mfh: Option<&MfhSegView>,
) -> WriteResult<()> {
    write_inter_segmentation_params(writer, params, (seg, mfh), None)
}

/// [`write_segmentation_params`] of a frame whose `DerivedPrimaryRefFrame`
/// is not `PRIMARY_REF_NONE` when `coded_map` is `Some(frame_is_switch)`:
/// `segmentation_update_map` `f(1)` and, when it is 1 outside a switch
/// frame, `segmentation_temporal_update` `f(1)` follow the feature data
/// (§ 5.18.7.1). `None` is the inferred path of [`write_segmentation_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_inter_segmentation_params(
    writer: &mut BitWriter,
    params: &SegmentationParams,
    (seg, mfh): (&CoreSeqSegView, Option<&MfhSegView>),
    coded_map: Option<bool>,
) -> WriteResult<()> {
    check_segmentation_encodable(params, seg, mfh, coded_map)?;

    writer.write_flag(params.segmentation_enabled)?;

    if params.segmentation_enabled {
        let (_, allow_change, _) = derive_seg_params(seg, mfh);

        if allow_change {
            writer.write_flag(params.reuse_seg_info)?;
        }

        if !params.reuse_seg_info {
            let info = SegmentInfo {
                num_segments: (seg.max_segments as usize).min(MAX_SEGMENTS) as u8,
                features: params.features,
            };
            write_seg_info(writer, &info, seg.max_segments)?;
        }
        if let Some(frame_is_switch) = coded_map {
            writer.write_flag(params.segmentation_update_map)?;
            if params.segmentation_update_map && !frame_is_switch {
                writer.write_flag(params.segmentation_temporal_update)?;
            }
        }
    }

    Ok(())
}

fn check_segmentation_encodable(
    params: &SegmentationParams,
    seg: &CoreSeqSegView,
    mfh: Option<&MfhSegView>,
    coded_map: Option<bool>,
) -> WriteResult<()> {
    if params.segmentation_enabled {
        let (have_seg_params, allow_change, reuse_source) = derive_seg_params(seg, mfh);

        if !allow_change && params.reuse_seg_info != have_seg_params {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_reuse_seg_info",
            });
        }

        if params.reuse_seg_info {
            let source = reuse_source.map_or(ALL_DISABLED, |info| info.features);
            if params.features != source {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "segmentation_reuse_features",
                });
            }
        } else {
            let info = SegmentInfo {
                num_segments: (seg.max_segments as usize).min(MAX_SEGMENTS) as u8,
                features: params.features,
            };
            check_seg_info_encodable(&info, seg.max_segments)?;
        }

        let (map_inferred, temporal_inferred) = match coded_map {
            None => (true, true),
            Some(frame_is_switch) => (false, !params.segmentation_update_map || frame_is_switch),
        };
        if map_inferred && !params.segmentation_update_map {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_update_map",
            });
        }
        if temporal_inferred && params.segmentation_temporal_update {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_temporal_update",
            });
        }
    } else {
        if params.reuse_seg_info {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_disabled_reuse_seg_info",
            });
        }
        if params.features != ALL_DISABLED {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_disabled_features",
            });
        }
        if params.segmentation_update_map {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_disabled_update_map",
            });
        }
        if params.segmentation_temporal_update {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "segmentation_disabled_temporal_update",
            });
        }
    }

    let (seg_id_pre_skip, last_active_seg_id) =
        derive_seg_id_state(&params.features, seg.max_segments);
    if params.seg_id_pre_skip != seg_id_pre_skip {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "segmentation_seg_id_pre_skip",
        });
    }
    if params.last_active_seg_id != last_active_seg_id {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "segmentation_last_active_seg_id",
        });
    }

    Ok(())
}

#[cfg(test)]
include!("frame_segmentation_tests.rs");

#[cfg(test)]
include!("frame_segmentation_proptests.rs");
