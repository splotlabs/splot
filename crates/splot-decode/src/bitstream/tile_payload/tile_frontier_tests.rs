// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::partition_traversal::{
    TilePartitionLoopRestorationFrameState, TilePartitionLoopRestorationPlaneTool,
    TilePartitionLoopRestorationState,
};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{LrGeometry, parse_lr_params_for_inter};
use splot_core::headers::sequence::{ChromaFormatIdc, SequenceFilterConfig, SuperblockSize};
use splot_core::span::ByteOffset;

#[test]
fn temporal_frame_wiener_ns_without_local_bank_keeps_lr_unit_syntax_enabled() {
    let restoration = SequenceFilterConfig {
        enable_restoration: true,
        lr_pc_wiener_disabled: true,
        lr_uv_pc_wiener_disabled: true,
        ..Default::default()
    };
    let geometry = LrGeometry::new(SuperblockSize::Block128x128, ChromaFormatIdc::Yuv420);
    let payload = [0xe4];
    let mut reader = BitReader::new(&payload, ByteOffset::new(0));
    let lr = parse_lr_params_for_inter(
        &mut reader,
        false,
        3,
        &restoration,
        geometry,
        1,
        [0; 3],
        &[&[], &[], &[]],
        &[0],
        None,
    )
    .unwrap();

    assert_eq!(
        loop_restoration_state(&lr, 3),
        TilePartitionLoopRestorationState::Frame(TilePartitionLoopRestorationFrameState::new(
            [
                TilePartitionLoopRestorationPlaneTool::WienerNs,
                TilePartitionLoopRestorationPlaneTool::None,
                TilePartitionLoopRestorationPlaneTool::None,
            ],
            [true, false, false],
            [256, 0, 0],
        ))
    );
}

#[test]
fn switchable_luma_without_frame_filter_keeps_lr_unit_syntax_enabled() {
    let restoration = SequenceFilterConfig {
        enable_restoration: true,
        lr_uv_pc_wiener_disabled: true,
        lr_uv_wiener_nonsep_disabled: true,
        ..Default::default()
    };
    let geometry = LrGeometry::new(SuperblockSize::Block128x128, ChromaFormatIdc::Monochrome);
    let mut reader = BitReader::new(&[0xd0], ByteOffset::new(0));
    let lr = parse_lr_params_for_inter(
        &mut reader,
        false,
        1,
        &restoration,
        geometry,
        1,
        [0; 3],
        &[&[], &[], &[]],
        &[0],
        None,
    )
    .unwrap();

    assert_eq!(
        loop_restoration_state(&lr, 1),
        TilePartitionLoopRestorationState::Frame(TilePartitionLoopRestorationFrameState::new(
            [
                TilePartitionLoopRestorationPlaneTool::Switchable,
                TilePartitionLoopRestorationPlaneTool::None,
                TilePartitionLoopRestorationPlaneTool::None,
            ],
            [false; 3],
            [256, 0, 0],
        ))
    );
}
