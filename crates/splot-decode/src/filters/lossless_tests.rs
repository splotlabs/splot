// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::LosslessBlockGrid as Grid;
use crate::filters::wienerns_lr::chroma_transform_deblock_block as blk;
use crate::filters::wienerns_lr::{FilterRecordNeeds as Needs, FrameFilterRecords};
use splot_core::headers::sequence::ChromaFormatIdc::Yuv420;
use splot_recon::PlaneId;

#[test]
fn grid_marks_luma_and_subsampled_chroma_cells() {
    let b = |r: usize, c: usize| blk(c * 4, r * 4, 1, None, (0, 0), 0, true).unwrap();
    let (luma, chroma) = ([b(1, 2)], [b(4, 6)]);
    let grid = Grid::from_deblock_blocks(8, 8, &luma, &chroma).unwrap();
    assert!(grid.cdef_planes(0, 2) == (true, false) && grid.cdef_planes(0, 0) == (false, false));
    assert!(grid.plane_sample_lossless(PlaneId::U, 12, 8, 1, 1));
    assert!(grid.plane_sample_lossless(PlaneId::V, 12, 8, 1, 1));
    assert!(!grid.plane_sample_lossless(PlaneId::V, 4, 4, 1, 1));
    assert!(grid.cdef_planes(4, 6) == (false, true) && grid.cdef_planes(4, 4) == (false, false));

    let cells = grid.into_cells();
    let ptr = cells.as_ptr();
    let reused = Grid::from_deblock_blocks_reusing((8, 8), &chroma, &luma, cells).unwrap();
    assert_eq!(
        (reused.cdef_planes(4, 6), reused.cdef_planes(0, 2)),
        ((true, false), (false, true))
    );
    let cells = reused.into_cells();
    assert_eq!(cells.as_ptr(), ptr);

    let fx =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-lossless-intra-64x64.ivf");
    let mut core = crate::prediction::inter::test_support::fixture_sequence_and_key_core(fx).1;
    core.deblocking_filter_params = None;
    let mut frame = FrameFilterRecords::default();
    core.lossless_info.as_mut().unwrap().has_lossless_segment = false;
    frame.arm_frame(8, 8, &core, Yuv420, true).unwrap();
    assert!(!Needs::from_frame(&core).deblock);
    assert!(frame.lossless_grid.is_none() && frame.lossless_cells.capacity() == 0);
    core.lossless_info.as_mut().unwrap().has_lossless_segment = true;
    frame.arm_frame(8, 8, &core, Yuv420, true).unwrap();
    assert!(Needs::from_frame(&core).deblock && frame.skip_deblock_blocks);
    assert!(frame.direct_deblock_facts.is_none());
    let g = frame.lossless_grid.as_mut().unwrap();
    g.paint(&[b(0, 0)], &[b(4, 4)]);
    assert!(g.cdef_planes(0, 0) == (true, false) && g.cdef_planes(4, 4) == (false, true));
    assert!(g.plane_sample_lossless(PlaneId::U, 8, 8, 1, 1));
    assert!(!g.plane_sample_lossless(PlaneId::Y, 16, 16, 0, 0));
}
