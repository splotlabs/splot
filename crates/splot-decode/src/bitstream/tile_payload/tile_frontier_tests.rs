// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::partition_traversal::{
    TilePartitionLoopRestorationFrameState as FrameLr,
    TilePartitionLoopRestorationPlaneTool as Tool, TilePartitionLoopRestorationState as LrState,
};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{LrGeometry, parse_lr_params_for_inter};
use splot_core::headers::sequence::{ChromaFormatIdc, SequenceFilterConfig, SuperblockSize};
use splot_core::span::ByteOffset;

fn check_lr(
    cfg: &SequenceFilterConfig,
    chroma: ChromaFormatIdc,
    planes: u8,
    byte: u8,
    tool: Tool,
    on: bool,
) {
    let geom = LrGeometry::new(SuperblockSize::Block128x128, chroma);
    let buf = [byte];
    let mut r = BitReader::new(&buf, ByteOffset::new(0));
    let lr = parse_lr_params_for_inter(
        &mut r,
        false,
        planes,
        cfg,
        geom,
        1,
        [0; 3],
        &[&[], &[], &[]],
        &[0],
        None,
    )
    .unwrap();
    let (ts, f, us) = (
        [tool, Tool::None, Tool::None],
        [on, false, false],
        [256, 0, 0],
    );
    assert_eq!(
        loop_restoration_state(&lr, usize::from(planes)),
        LrState::Frame(FrameLr::new(ts, f, us))
    );
}

#[test]
fn temporal_frame_wiener_ns_without_local_bank_keeps_lr_unit_syntax_enabled() {
    let cfg = SequenceFilterConfig {
        enable_restoration: true,
        lr_pc_wiener_disabled: true,
        lr_uv_pc_wiener_disabled: true,
        ..Default::default()
    };
    check_lr(&cfg, ChromaFormatIdc::Yuv420, 3, 0xe4, Tool::WienerNs, true);
}
#[test]
fn switchable_luma_without_frame_filter_keeps_lr_unit_syntax_enabled() {
    let cfg = SequenceFilterConfig {
        enable_restoration: true,
        lr_uv_pc_wiener_disabled: true,
        lr_uv_wiener_nonsep_disabled: true,
        ..Default::default()
    };
    check_lr(
        &cfg,
        ChromaFormatIdc::Monochrome,
        1,
        0xd0,
        Tool::Switchable,
        false,
    );
}
