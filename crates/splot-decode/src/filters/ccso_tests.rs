// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::headers::frame::CcsoOffsets;

fn plane_params(bo_only: bool, edge_clf: bool, ext_filter: u8, band_log2: u8) -> CcsoPlaneParams {
    let edges = if bo_only {
        1
    } else if edge_clf {
        2
    } else {
        3
    };
    let len = edges * edges * (1usize << band_log2);
    let raw: Vec<u8> = (0..len).map(|i| (i % CCSO_OFFSET.len()) as u8).collect();
    CcsoPlaneParams {
        ccso_planes: true,
        reuse_ccso: false,
        sb_reuse_ccso: false,
        ccso_ref_idx: None,
        ccso_bo_only: Some(bo_only),
        ccso_scale_idx: Some(1),
        ccso_quant_idx: Some(0),
        ccso_ext_filter: Some(ext_filter),
        ccso_edge_clf: Some(edge_clf),
        ccso_max_band_log2: Some(band_log2),
        ccso_offset_idx: CcsoOffsets::from_iter_checked(raw).unwrap(),
    }
}

#[test]
fn prepare_ccso_validates_params_and_grid_geometry() {
    assert!(
        CcsoUnitGrid::new(
            true,
            4,
            [true; 3],
            [vec![1; 4], vec![1; 3], vec![1; 4]],
            2,
            2,
        )
        .is_err()
    );
    let grid = CcsoUnitGrid::new(
        true,
        4,
        [true, true, false],
        [vec![1; 4], vec![1; 4], vec![0; 4]],
        2,
        2,
    )
    .unwrap();
    let y_params = plane_params(false, false, 2, 3);
    let u_params = plane_params(true, false, 0, 4);
    let y_cfg = prepare_ccso_plane(0, &y_params, &grid, BitDepth::Ten, (1, 1)).unwrap();
    let u_cfg = prepare_ccso_plane(1, &u_params, &grid, BitDepth::Ten, (1, 1)).unwrap();
    assert_eq!(y_cfg.blk_w, 64);
    assert_eq!(u_cfg.blk_w, 32);
    assert!(ccso_sample_offsets(7).is_err());
    for ext in 0..7 {
        assert!(ccso_sample_offsets(ext).is_ok());
    }
    let mut bad = y_params;
    bad.ccso_offset_idx = CcsoOffsets::from_iter_checked([0; 4]).unwrap();
    assert!(matches!(
        prepare_ccso_plane(0, &bad, &grid, BitDepth::Eight, (1, 1)),
        Err(CcsoError::Params)
    ));
}

#[test]
fn ccso_tile_clamp_and_lossless_preservation() {
    let starts = [0u32, 4, 8];
    assert_eq!(luma_tile_clamp(None, 5, 31), (0, 31));
    assert_eq!(luma_tile_clamp(Some(&starts), 2, 31), (0, 15));
    assert_eq!(luma_tile_clamp(Some(&starts), 5, 31), (16, 31));
    let grid = CcsoUnitGrid::new(
        true,
        2,
        [true, false, false],
        [vec![1; 4], vec![0; 4], vec![0; 4]],
        2,
        2,
    )
    .unwrap();
    let cfg = prepare_ccso_plane(
        0,
        &plane_params(false, true, 1, 3),
        &grid,
        BitDepth::Eight,
        (1, 1),
    )
    .unwrap();
    let luma: Vec<u8> = (0..16 * 16).map(|i| ((i * 19 + 7) % 256) as u8).collect();
    let mut dst_buf = luma.clone();
    let mut dst = PlaneStripMut {
        samples: &mut dst_buf,
        width: 16,
        stride: 16,
        frame_height: 16,
        origin_y: 0,
        rows: 16,
    };
    let fp = PlaneStrip {
        samples: &luma,
        width: 16,
        stride: 16,
        frame_height: 16,
        origin_y: 0,
        rows: 16,
    };
    let lossless = crate::filters::lossless::LosslessBlockGrid::from_deblock_blocks(
        4,
        4,
        &[crate::filters::deblock::DeblockBlock {
            r: 0,
            c: 0,
            n4w: 1,
            n4h: 1,
            tx: 0,
            skip: false,
            lossless: true,
            qindex: 0,
            prediction: crate::filters::deblock::DeblockPredictionUnit::new(0, 0, 0),
            sub_pu_size: None,
        }],
        &[],
    )
    .unwrap();
    let mut saved = Vec::new();
    crate::test_support::with_auto_backend!(backend => {
        ccso_apply_plane(
            backend,
            &mut dst,
            fp,
            0,
            &cfg,
            &grid,
            Some(&lossless),
            Some((&starts, &starts)),
            None,
            &mut saved,
            #[cfg(feature = "block-evidence")]
            None,
        )
        .unwrap();
    });
    for y in 0..4 {
        assert_eq!(&dst_buf[y * 16..y * 16 + 4], &luma[y * 16..y * 16 + 4]);
    }
}
