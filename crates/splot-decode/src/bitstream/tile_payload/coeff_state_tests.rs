// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::headers::sequence::ChromaFormatIdc;

fn update(plane: usize, x4: usize, y4: usize, w4: usize, h4: usize) -> CoeffContextUpdate {
    CoeffContextUpdate {
        plane,
        x4,
        y4,
        w4,
        h4,
        cul_level: 4,
        dc_category: 2,
    }
}

fn reset(
    plane: usize,
    c: usize,
    r: usize,
    w4: usize,
    h4: usize,
    sub_x: u32,
    sub_y: u32,
) -> CoeffContextReset {
    CoeffContextReset {
        plane,
        c,
        r,
        w4,
        h4,
        sub_x,
        sub_y,
    }
}

#[test]
fn update_after_coeffs_writes_above_and_left_ranges_only() {
    let mut state =
        TileCoeffContextState::new_for_tile_chroma(0..5, 0..6, ChromaFormatIdc::Yuv444).unwrap();
    state.update_after_coeffs(update(0, 2, 1, 3, 2)).unwrap();
    assert_eq!(state.above_level(0).unwrap(), &[0, 0, 4, 4, 4, 0]);
    assert_eq!(state.above_dc(0).unwrap(), &[0, 0, 2, 2, 2, 0]);
    assert_eq!(state.left_level(0).unwrap(), &[0, 4, 4, 0, 0]);
    assert_eq!(state.left_dc(0).unwrap(), &[0, 2, 2, 0, 0]);
    assert_eq!(state.above_level(1).unwrap(), &[0, 0, 0, 0, 0, 0]);
    assert_eq!(state.left_dc(2).unwrap(), &[0, 0, 0, 0, 0]);
}

#[test]
fn update_after_coeffs_rejects_bad_facts_without_mutation() {
    use TileCoeffStateError as E;
    let mut state =
        TileCoeffContextState::new_for_tile_chroma(0..2, 0..2, ChromaFormatIdc::Yuv444).unwrap();
    let before = state.clone();
    let mut check = |upd, pred: fn(&E) -> bool| {
        assert!(pred(&state.update_after_coeffs(upd).unwrap_err()));
        assert_eq!(state, before);
    };
    check(update(3, 0, 0, 1, 1), |e| {
        matches!(e, E::InvalidPlane { plane: 3 })
    });
    check(
        CoeffContextUpdate {
            dc_category: 3,
            ..update(0, 0, 0, 1, 1)
        },
        |e| matches!(e, E::InvalidDcCategory { dc_category: 3 }),
    );
    check(update(0, 2, 0, 1, 1), |e| {
        matches!(
            e,
            E::ContextRangeOutOfBounds {
                context: "above",
                start: 2,
                end: 3,
                len: 2
            }
        )
    });
    check(update(0, 0, 2, 1, 1), |e| {
        matches!(
            e,
            E::ContextRangeOutOfBounds {
                context: "left",
                start: 2,
                end: 3,
                len: 2
            }
        )
    });
    check(update(0, 0, 0, 0, 1), |e| {
        matches!(e, E::EmptyContextRange { axis: "columns" })
    });
    check(update(0, 0, 0, 1, 0), |e| {
        matches!(e, E::EmptyContextRange { axis: "rows" })
    });
    check(update(0, 1, 0, usize::MAX, 1), |e| {
        matches!(
            e,
            E::CoordinateOverflow {
                coordinate: "above",
                base: 1,
                offset: usize::MAX
            }
        )
    });
    check(update(0, 0, 1, 1, usize::MAX), |e| {
        matches!(
            e,
            E::CoordinateOverflow {
                coordinate: "left",
                base: 1,
                offset: usize::MAX
            }
        )
    });
}

#[test]
fn transform_coeff_block_state_layout_reuse_and_bounds() {
    let mut state = TransformCoeffBlockState::new(4, 3).unwrap();
    let stride = state.level_stride();
    let padded_len = stride * (3 + LEVEL_GRID_PAD);
    assert_eq!(
        (state.width(), state.height(), stride),
        (4, 3, LEVEL_STRIDE)
    );
    assert!(state.level().iter().all(|&l| l == 0) && state.quant_sign.is_empty());
    assert_eq!(state.quant_sign(), vec![0; padded_len].as_slice());

    state.set_level(2, 1, 7).unwrap();
    state.set_quant_sign(2, 1, -1).unwrap();
    assert!(!state.quant_sign.is_empty());
    assert_eq!(
        (
            state.level_at(2, 1).unwrap(),
            state.quant_sign_at(2, 1).unwrap()
        ),
        (7, -1)
    );
    assert_eq!(
        (
            state.level()[2 * stride + 1],
            state.quant_sign()[2 * stride + 1]
        ),
        (7, -1)
    );

    let mut large = TransformCoeffBlockState::new(32, 32).unwrap();
    large.set_level(31, 31, 5).unwrap();
    drop(large);
    assert!(
        TransformCoeffBlockState::new(4, 4)
            .unwrap()
            .level()
            .iter()
            .all(|&l| l == 0)
    );

    let mut fsc = TransformCoeffBlockState::new(4, 3).unwrap();
    fsc.quant_sign.reserve(padded_len);
    let ptr = fsc.quant_sign.as_ptr();
    fsc.ensure_quant_sign();
    assert_eq!(fsc.quant_sign.as_ptr(), ptr);
    assert_eq!(fsc.quant_sign, vec![0; padded_len]);

    assert!(matches!(
        TransformCoeffBlockState::new(0, 4).unwrap_err(),
        TileCoeffStateError::InvalidAdjustedTransformExtent {
            axis: "width",
            value: 0
        }
    ));
    assert!(matches!(
        TransformCoeffBlockState::new(33, 4).unwrap_err(),
        TileCoeffStateError::InvalidAdjustedTransformExtent {
            axis: "width",
            value: 33
        }
    ));
    let mut b = TransformCoeffBlockState::new(4, 4).unwrap();
    assert!(matches!(
        b.level_at(4, 0).unwrap_err(),
        TileCoeffStateError::TransformCoordinateOutOfBounds {
            row: 4,
            col: 0,
            height: 4,
            width: 4
        }
    ));
    assert!(matches!(
        b.set_quant_sign(4, 0, 1).unwrap_err(),
        TileCoeffStateError::TransformCoordinateOutOfBounds {
            row: 4,
            col: 0,
            height: 4,
            width: 4
        }
    ));
    assert!(b.quant_sign.is_empty());

    assert_eq!(TransformCoeffBlockState::allocation(32, 32).unwrap(), 1024);
    assert!(TileCoeffContextState::allocation(6, 8).is_ok());
}

#[test]
fn tile_coeff_context_init_clipping_overhang_and_reset() {
    let max_mi = 2 * (((1_usize << 16) + 7) >> 3);
    for chroma in [
        ChromaFormatIdc::Monochrome,
        ChromaFormatIdc::Yuv420,
        ChromaFormatIdc::Yuv422,
        ChromaFormatIdc::Yuv444,
    ] {
        assert!(TileCoeffContextState::new_for_tile_chroma(0..max_mi, 0..max_mi, chroma).is_ok());
    }

    let z =
        TileCoeffContextState::new_for_tile_chroma(0..2, 0..3, ChromaFormatIdc::Yuv444).unwrap();
    for p in 0..3 {
        assert_eq!(z.above_level(p).unwrap(), &[0, 0, 0]);
        assert_eq!(z.above_dc(p).unwrap(), &[0, 0, 0]);
        assert_eq!(z.left_level(p).unwrap(), &[0, 0]);
        assert_eq!(z.left_dc(p).unwrap(), &[0, 0]);
    }

    let mut sub =
        TileCoeffContextState::new_for_tile_chroma(0..72, 0..88, ChromaFormatIdc::Yuv420).unwrap();
    sub.update_after_coeffs(update(1, 32, 0, 16, 8)).unwrap();
    assert_eq!(sub.above_level(1).unwrap().len(), 44);
    assert!(sub.above_level(1).unwrap()[32..44].iter().all(|&v| v == 4));
    assert_eq!(sub.left_level(1).unwrap().len(), 36);
    assert!(sub.left_level(1).unwrap()[0..8].iter().all(|&v| v == 4));

    let mut abs =
        TileCoeffContextState::new_for_tile_chroma(4..8, 8..12, ChromaFormatIdc::Yuv420).unwrap();
    abs.update_after_coeffs(update(0, 9, 5, 2, 2)).unwrap();
    assert_eq!(abs.above_level(0).unwrap(), &[0, 4, 4, 0]);
    assert_eq!(abs.left_level(0).unwrap(), &[0, 4, 4, 0]);
    assert_eq!(
        (
            abs.above_level(1).unwrap().len(),
            abs.left_level(1).unwrap().len()
        ),
        (2, 2)
    );

    let mut bot =
        TileCoeffContextState::new_for_tile_chroma(0..270, 0..480, ChromaFormatIdc::Yuv444)
            .unwrap();
    bot.update_after_coeffs(CoeffContextUpdate {
        plane: 0,
        x4: 0,
        y4: 256,
        w4: 16,
        h4: 16,
        cul_level: 3,
        dc_category: 2,
    })
    .unwrap();
    let bot_left_level = bot.left_level(0).unwrap();
    let bot_left_dc = bot.left_dc(0).unwrap();
    assert_eq!((bot_left_level.len(), bot_left_dc.len()), (270, 270));
    for (r, (&lv, &dc)) in bot_left_level.iter().zip(bot_left_dc.iter()).enumerate() {
        assert_eq!((lv, dc), if r >= 256 { (3, 2) } else { (0, 0) });
    }
    assert!(
        bot.above_level(0).unwrap()[..16].iter().all(|&v| v == 3)
            && bot.above_level(0).unwrap()[16] == 0
    );

    let mut rgt =
        TileCoeffContextState::new_for_tile_chroma(0..270, 0..480, ChromaFormatIdc::Yuv444)
            .unwrap();
    rgt.update_after_coeffs(CoeffContextUpdate {
        plane: 0,
        x4: 466,
        y4: 0,
        w4: 16,
        h4: 16,
        cul_level: 4,
        dc_category: 1,
    })
    .unwrap();
    let rgt_above_level = rgt.above_level(0).unwrap();
    assert_eq!(rgt_above_level.len(), 480);
    for (c, &lv) in rgt_above_level.iter().enumerate() {
        assert_eq!(lv, if c >= 466 { 4 } else { 0 });
    }
    assert!(
        rgt.left_level(0).unwrap()[..16].iter().all(|&v| v == 4)
            && rgt.left_level(0).unwrap()[16] == 0
    );

    for (sub_x, sub_y, left_lv, left_dc) in [
        (1, 1, [4, 0, 0, 4, 4, 4], [2, 0, 0, 2, 2, 2]),
        (1, 0, [4, 4, 0, 0, 0, 0], [2, 2, 0, 0, 0, 0]),
    ] {
        let mut st =
            TileCoeffContextState::new_for_tile_chroma(0..6, 0..8, ChromaFormatIdc::Yuv444)
                .unwrap();
        st.update_after_coeffs(update(1, 0, 0, 8, 6)).unwrap();
        st.reset_block_context_plane(reset(1, 2, 2, 4, 4, sub_x, sub_y))
            .unwrap();
        assert_eq!(st.above_level(1).unwrap(), &[4, 0, 0, 4, 4, 4, 4, 4]);
        assert_eq!(st.above_dc(1).unwrap(), &[2, 0, 0, 2, 2, 2, 2, 2]);
        assert_eq!(st.left_level(1).unwrap(), &left_lv);
        assert_eq!(st.left_dc(1).unwrap(), &left_dc);
    }

    let mut empty_r =
        TileCoeffContextState::new_for_tile_chroma(0..2, 0..2, ChromaFormatIdc::Yuv444).unwrap();
    empty_r
        .reset_block_context_plane(reset(2, 0, 0, 1, 1, 1, 1))
        .unwrap();
    assert_eq!(empty_r.above_level(2).unwrap(), &[0, 0]);
    assert_eq!(empty_r.left_dc(2).unwrap(), &[0, 0]);
    assert!(matches!(
        empty_r
            .reset_block_context_plane(reset(0, usize::MAX, 0, 1, 1, 0, 0))
            .unwrap_err(),
        TileCoeffStateError::CoordinateOverflow {
            coordinate: "column",
            base: usize::MAX,
            offset: 1
        }
    ));
    assert!(matches!(
        empty_r
            .reset_block_context_plane(reset(0, 0, 0, 1, 1, 2, 0))
            .unwrap_err(),
        TileCoeffStateError::InvalidSubsampling {
            axis: "x",
            value: 2
        }
    ));

    let mut ov =
        TileCoeffContextState::new_for_tile_chroma(0..270, 0..16, ChromaFormatIdc::Yuv444).unwrap();
    ov.above[0].fill(7 | 3 << DC_CATEGORY_SHIFT);
    ov.left[0].fill(7 | 3 << DC_CATEGORY_SHIFT);
    ov.reset_block_context_plane(reset(0, 0, 256, 16, 16, 0, 0))
        .unwrap();
    assert!(
        ov.above_level(0).unwrap().iter().all(|&v| v == 0)
            && ov.above_dc(0).unwrap().iter().all(|&v| v == 0)
    );
    for (r, (lv, dc)) in ov
        .left_level(0)
        .unwrap()
        .into_iter()
        .zip(ov.left_dc(0).unwrap())
        .enumerate()
    {
        assert_eq!((lv, dc), if r >= 256 { (0, 0) } else { (7, 3) });
    }

    let mut ro =
        TileCoeffContextState::new_for_tile_chroma(0..8, 0..8, ChromaFormatIdc::Yuv444).unwrap();
    ro.above[0].fill(5 | 1 << DC_CATEGORY_SHIFT);
    ro.reset_block_context_plane(reset(0, 6, 0, 4, 1, 0, 0))
        .unwrap();
    assert_eq!(ro.above_level(0).unwrap(), &[5, 5, 5, 5, 5, 5, 0, 0]);
    assert_eq!(ro.above_dc(0).unwrap(), &[1, 1, 1, 1, 1, 1, 0, 0]);

    let mut oob =
        TileCoeffContextState::new_for_tile_chroma(0..4, 0..4, ChromaFormatIdc::Yuv444).unwrap();
    assert!(matches!(
        oob.reset_block_context_plane(reset(0, 4, 0, 1, 1, 0, 0))
            .unwrap_err(),
        TileCoeffStateError::ContextRangeOutOfBounds {
            context: "above reset",
            start: 4,
            len: 4,
            ..
        }
    ));
    assert!(matches!(
        oob.reset_block_context_plane(reset(0, 0, 4, 1, 1, 0, 0))
            .unwrap_err(),
        TileCoeffStateError::ContextRangeOutOfBounds {
            context: "left reset",
            start: 4,
            len: 4,
            ..
        }
    ));

    assert!(matches!(
        TileCoeffContextState::new_for_tile_chroma(0..0, 0..1, ChromaFormatIdc::Yuv444)
            .unwrap_err(),
        TileCoeffStateError::EmptyTileDimensions {
            mi_rows: 0,
            mi_cols: 1
        }
    ));
    assert!(matches!(
        TileCoeffContextState::new_for_tile_chroma(0..1, 0..1, ChromaFormatIdc::Yuv444)
            .unwrap()
            .above_dc(3)
            .unwrap_err(),
        TileCoeffStateError::InvalidPlane { plane: 3 }
    ));
}
