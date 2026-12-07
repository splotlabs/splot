// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared, test-only fixture builders reused by both the §5.18 parser tests
//! (`headers::frame::*`) and the sibling writer round-trip tests (`write::frame_*`).
//!
//! Each helper hand-builds a minimal, spec-grounded view so the parser tests and
//! the writer round-trip tests exercise the same canonical inputs without
//! duplicating the literal field-by-field fixtures.

use proptest::prelude::*;

use crate::headers::frame::{GdfGeometry, SegmentationParams};
use crate::headers::sequence::{
    BitDepthIdc, ChromaFormatIdc, LevelIdx, SequenceHeader, SuperblockSize,
};
use crate::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature};

/// Proptest strategy over sequence headers spanning bit depth, plane count, and
/// every optional delta-Q / TCQ flag.
pub(crate) fn arbitrary_quant_seq() -> impl Strategy<Value = SequenceHeader> {
    (
        prop_oneof![Just(BitDepthIdc::Eight), Just(BitDepthIdc::Ten)],
        prop_oneof![
            Just(ChromaFormatIdc::Monochrome),
            Just(ChromaFormatIdc::Yuv420)
        ],
        any::<[bool; 5]>(),
        prop::array::uniform3(0u8..=46u8),
        any::<[bool; 3]>(),
    )
        .prop_map(|(bit_depth_idc, chroma, flags, bases, tcq)| {
            let mut seq = base_seq();
            seq.general.bit_depth_idc = bit_depth_idc;
            seq.general.chroma_format_idc = chroma;
            let tq = seq.transform_quant_entropy.as_mut().unwrap();
            tq.separate_uv_delta_q = flags[0];
            tq.equal_ac_dc_q = flags[1];
            tq.y_dc_delta_q_enabled = flags[2];
            tq.uv_dc_delta_q_enabled = flags[3];
            tq.uv_ac_delta_q_enabled = flags[4];
            tq.base_y_dc_delta_q = bases[0];
            tq.base_uv_dc_delta_q = bases[1];
            tq.base_uv_ac_delta_q = bases[2];
            tq.enable_tcq = tcq[0];
            tq.choose_tcq_per_frame = tcq[1];
            tq.enable_parity_hiding = tcq[2];
            seq
        })
}

/// Minimal 8-bit, 3-plane, 64x64-SB sequence with all optional tools disabled.
pub(crate) fn base_seq() -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(128, 128).unwrap();
    seq.general.seq_level_idx = LevelIdx::from_bits(0);
    seq.partition.as_mut().unwrap().use_128x128_superblock = false;
    seq
}

/// All-disabled segmentation (or enabled with no features).
pub(crate) fn seg_params(enabled: bool) -> SegmentationParams {
    SegmentationParams {
        segmentation_enabled: enabled,
        reuse_seg_info: false,
        features: [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS],
        segmentation_update_map: enabled,
        segmentation_temporal_update: false,
        seg_id_pre_skip: false,
        last_active_seg_id: 0,
    }
}

/// A small single-tile frame (MiCols = MiRows = 256, so MiCols*4 = 1024 > 128),
/// so `gdf_per_block` is coded.
pub(crate) fn base_geometry() -> GdfGeometry<'static> {
    GdfGeometry {
        sb_size: SuperblockSize::Block128x128,
        mi_cols: 256,
        mi_rows: 256,
        tile_cols: 1,
        tile_rows: 1,
        mi_col_starts: &[0],
        mi_row_starts: &[0],
    }
}

/// A single-frame IVF stream (`AV02`, 16×16) wrapping `payload` as the frame
/// body. Shared by the `stream` container tests and the `stream_reader` tests.
pub(crate) fn ivf_with_frame(payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_ivf_header(&mut bytes, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
    write_ivf_frame(&mut bytes, 0, payload).unwrap();
    bytes
}
