// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::headers::frame::{FrameSize, InterControl, IntrabcParams, MvPrecision, TxMode};
use splot_core::headers::sequence::DrlReorder;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig};

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, MvCdfSelector};
use crate::error::DecodeError;
use crate::filters::wienerns_lr::intrabc_ref_mv_stack::{
    IntrabcStackGeometry, WeightedBv, build_intrabc_ref_mv_stack_from_candidates,
    select_intrabc_ref_mv_from_candidates,
};
use crate::prediction::inter::find_mv_stack::{
    INTRABC_REF_FRAME, MvBlockContext, NON_INTER_FLAG_SYNTAX, NeighbourFlagSyntax, NeighbourMvGrid,
    ZERO_NEIGHBOUR_MOTION_VALUES, block_neighbour_ctx,
};

fn geom(row: usize, col: usize, b_size: usize, n4w: usize, n4h: usize) -> IntrabcBlockGeometry {
    IntrabcBlockGeometry::for_test(row, col, b_size, false, true, n4w, n4h)
}

fn selectable_fixture() -> (SequenceHeader, FrameHeaderCore) {
    let (mut seq, mut core) = crate::test_support::minimal_intra_sequence_and_core();
    let inter = seq.inter.as_mut().unwrap();
    inter.seq_max_bvp_drl_bits_minus_1 = 0;
    inter.enable_bawp = false;
    core.intra_tail.as_mut().unwrap().tx_mode = TxMode::Select;
    core.allow_intrabc = Some(true);
    core.intrabc = Some(IntrabcParams {
        allow_intrabc: true,
        allow_global_intrabc: Some(false),
        allow_local_intrabc: None,
        change_bvp_drl: Some(false),
        max_bvp_drl_bits_minus_1: None,
    });
    core.force_integer_mv = Some(false);
    (seq, core)
}

fn large_fixture() -> (SequenceHeader, FrameHeaderCore) {
    let (seq, mut core) = selectable_fixture();
    core.frame_size = Some(FrameSize::new(128, 128));
    let tile = core.tile_info.as_mut().unwrap();
    tile.mi_col_starts = splot_core::tile::TileStarts::from_iter_checked([0, 32]).unwrap();
    tile.mi_row_starts = splot_core::tile::TileStarts::from_iter_checked([0, 32]).unwrap();
    (seq, core)
}

fn encode_steps(steps: &[(Option<TileCdfSelector>, u32)]) -> Vec<u8> {
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let mut enc = SymbolEncoder::new();
    for &(sel, val) in steps {
        match sel {
            Some(s) => cdfs
                .with_row_mut(s, |row| enc.write_symbol_u16(row, Symbol::new(val as u8)))
                .unwrap()
                .unwrap(),
            None => enc.write_literal(val, 1).unwrap(),
        }
    }
    enc.finish().unwrap().into_bytes()
}

fn decoder(payload: &[u8]) -> SymbolDecoder<'_> {
    SymbolDecoder::with_base_and_config(
        payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    )
    .unwrap()
}

fn mv_block(g: IntrabcBlockGeometry, sb_h4: usize) -> MvBlockContext {
    MvBlockContext {
        mi_row: g.row,
        mi_col: g.col,
        bw4: g.n4w,
        bh4: g.n4h,
        sb_h4,
        ref_frame0: INTRABC_REF_FRAME,
        ref_frame1: None,
        mi_rows: 64,
        mi_cols: 64,
    }
}

#[expect(clippy::too_many_arguments)]
fn read_info(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    grid: &NeighbourMvGrid,
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    g: IntrabcBlockGeometry,
    bank: &[MotionVector],
    resolve_spatial: impl Fn(usize, usize) -> Option<MotionVector>,
) -> Result<IntrabcInfo> {
    let sb_h4 = crate::filters::wienerns_lr::frame_sb_size4(seq, true)?;
    let blk = mv_block(g, sb_h4);
    let morph_ctx = block_neighbour_ctx(grid, &blk).morph_pred_ctx();
    let pending =
        read_pending_intrabc_info(cdfs, symbols, morph_ctx, seq, core, ByteOffset::new(20))?;
    let sg = IntrabcStackGeometry {
        mi_row: g.row,
        mi_col: g.col,
        n4w: g.n4w,
        n4h: g.n4h,
        sb_samples: (sb_h4 * MI_SIZE) as i32,
        frame_w: (64 * MI_SIZE) as i32,
        frame_h: (64 * MI_SIZE) as i32,
    };
    let spatial = grid
        .capture_spatial_intrabc_probes(&blk)
        .resolve(resolve_spatial);
    let drl_reorder = seq
        .inter
        .as_ref()
        .map_or(DrlReorder::Disabled, |i| i.drl_reorder);
    let enable_bank = seq.inter.as_ref().is_some_and(|i| i.enable_refmvbank);
    let pred = select_intrabc_ref_mv_from_candidates(
        bank,
        sg,
        &spatial,
        enable_bank,
        drl_reorder,
        pending.ref_selection(),
    );
    Ok(resolve_pending_intrabc_info(pending, pred))
}

#[test]
fn drl_bits_force_int_mv_and_non_mixed_region_gating() {
    let (mut seq, mut core) = selectable_fixture();
    for (seq_max, expected) in [(0u32, [1u32, 2]), (1, [0, 2]), (2, [0, 1])] {
        seq.inter.as_mut().unwrap().seq_max_bvp_drl_bits_minus_1 = seq_max;
        core.intrabc.as_mut().unwrap().max_bvp_drl_bits_minus_1 = None;
        assert_eq!(max_bvp_drl_bits_minus_1(&seq, &core).unwrap(), seq_max);
        for (coded, exp) in expected.into_iter().enumerate() {
            core.intrabc.as_mut().unwrap().max_bvp_drl_bits_minus_1 = Some(coded as u32);
            assert_eq!(max_bvp_drl_bits_minus_1(&seq, &core).unwrap(), exp);
        }
    }
    seq.inter.as_mut().unwrap().seq_max_bvp_drl_bits_minus_1 = 0;
    core.intrabc = None;
    let mut inter = InterControl::default();
    inter.max_bvp_drl_bits_minus_1 = Some(1);
    inter.mv_precision = Some(MvPrecision::QuarterPel);
    inter.allow_intrabc = Some(true);
    core.inter = Some(inter);
    core.force_integer_mv = None;
    core.frame_is_intra = Some(false);
    core.allow_intrabc = None;
    assert_eq!(max_bvp_drl_bits_minus_1(&seq, &core).unwrap(), 2);
    assert!(!resolve_intrabc_force_integer_mv(&core).unwrap());
    assert!(!intrabc_use_is_coded(
        &core,
        IntrabcBlockGeometry::for_test(0, 0, 2, false, false, 4, 4)
    ));
}

#[test]
fn parser_bounds_drl_selection_and_reads_syntax_variants() {
    for max_minus_1 in 0..=2u32 {
        for expected_idx in 0..=max_minus_1 as usize + 1 {
            let (mut seq, core) = selectable_fixture();
            seq.inter.as_mut().unwrap().seq_max_bvp_drl_bits_minus_1 = max_minus_1;
            let mut steps = vec![(Some(TileCdfSelector::IntrabcMode), 1)];
            for bit in 0..=max_minus_1 {
                steps.push((None, u32::from((bit as usize) < expected_idx)));
                if bit as usize == expected_idx {
                    break;
                }
            }
            let payload = encode_steps(&steps);
            let (mut syms, mut cdfs) = (
                decoder(&payload),
                FrameCdfSubset::from_defaults().tile_copy(),
            );
            let syntax =
                read_intrabc_info_syntax(&mut cdfs, &mut syms, &seq, &core, ByteOffset::new(0))
                    .unwrap();
            assert_eq!(
                (
                    syntax.ref_selection.index(),
                    syntax.ref_selection.max_count()
                ),
                (expected_idx, max_minus_1 as usize + 2)
            );
        }
    }
    assert!(IntrabcRefSelection::new(3, 0).is_none() && IntrabcRefSelection::new(2, 4).is_none());

    let (seq, core) = large_fixture();
    let (g, grid) = (
        geom(20, 0, 2, 4, 4),
        NeighbourMvGrid::new_for_tile(0..64, 0..64).unwrap(),
    );
    let mv_sel = |s| Some(TileCdfSelector::ReadMv(s));
    for (steps, exp_skip, exp_mv, exp_syms) in [
        (
            &[
                (Some(TileCdfSelector::Intrabc { ctx: 0 }), 1),
                (Some(TileCdfSelector::Skip { ctx: 0 }), 1),
                (Some(TileCdfSelector::IntrabcMode), 1),
                (None, 0),
            ][..],
            true,
            MotionVector { row: -512, col: 0 },
            4u64,
        ),
        (
            &[
                (Some(TileCdfSelector::Intrabc { ctx: 0 }), 1),
                (Some(TileCdfSelector::Skip { ctx: 0 }), 0),
                (Some(TileCdfSelector::IntrabcMode), 0),
                (None, 0),
                (Some(TileCdfSelector::IntrabcPrecision), 1),
                (mv_sel(MvCdfSelector::JointShellSet { mv_ctx: 1 }), 0),
                (
                    mv_sel(MvCdfSelector::JointShellClass {
                        precision: usize::from(MV_PRECISION_QUARTER_PEL),
                        shell_set: 0,
                        mv_ctx: 1,
                    }),
                    0,
                ),
                (
                    mv_sel(MvCdfSelector::ShellOffsetLowClass {
                        mv_ctx: 1,
                        shell_class: 0,
                    }),
                    0,
                ),
            ][..],
            false,
            MotionVector { row: -512, col: 0 },
            8u64,
        ),
    ] {
        let payload = encode_steps(steps);
        let (mut syms, mut cdfs) = (
            decoder(&payload),
            FrameCdfSubset::from_defaults().tile_copy(),
        );
        let us =
            read_intrabc_use_and_skip(&mut cdfs, &mut syms, (0, 0), &core, g, ByteOffset::new(20))
                .unwrap();
        let info = read_info(&mut cdfs, &mut syms, &grid, &seq, &core, g, &[], |_, _| {
            None
        })
        .unwrap();
        assert_eq!(
            us,
            IntrabcUseSkip {
                use_intrabc: true,
                skip_flag: exp_skip
            }
        );
        assert_eq!((info.block_mv, syms.symbol_count()), (exp_mv, exp_syms));
    }

    let payload = encode_steps(&[(Some(TileCdfSelector::Intrabc { ctx: 0 }), 0)]);
    let (mut syms, mut cdfs) = (
        decoder(&payload),
        FrameCdfSubset::from_defaults().tile_copy(),
    );
    let us = read_intrabc_use_and_skip(
        &mut cdfs,
        &mut syms,
        (0, 0),
        &core,
        geom(0, 0, 2, 4, 4),
        ByteOffset::new(20),
    )
    .unwrap();
    assert_eq!((us, syms.symbol_count()), (IntrabcUseSkip::default(), 1));

    let (mut mseq, mut mcore) = selectable_fixture();
    mseq.inter.as_mut().unwrap().enable_bawp = true;
    mcore.allow_screen_content_tools = Some(true);
    for morph_bit in [0u32, 1] {
        let payload = encode_steps(&[
            (Some(TileCdfSelector::IntrabcMode), 1),
            (None, 0),
            (Some(TileCdfSelector::MorphPred { ctx: 0 }), morph_bit),
        ]);
        let (mut syms, mut cdfs) = (
            decoder(&payload),
            FrameCdfSubset::from_defaults().tile_copy(),
        );
        let info = read_info(
            &mut cdfs,
            &mut syms,
            &grid,
            &mseq,
            &mcore,
            g,
            &[],
            |_, _| None,
        )
        .unwrap();
        assert_eq!(
            (info.morph_pred, info.block_mv, syms.symbol_count()),
            (morph_bit == 1, MotionVector { row: -512, col: 0 }, 3)
        );
    }
}

#[test]
fn one_pel_delta_shift_predictor_lowering_and_spatial_stack_admission() {
    let (mut seq, mut core) = selectable_fixture();
    seq.inter.as_mut().unwrap().enable_refmvbank = true;
    core.force_integer_mv = Some(true);
    let grid = NeighbourMvGrid::new_for_tile(0..64, 0..64).unwrap();
    let mv_sel = |s| Some(TileCdfSelector::ReadMv(s));
    let one_pel_hdr = [
        (Some(TileCdfSelector::IntrabcMode), 0),
        (None, 0),
        (mv_sel(MvCdfSelector::JointShellSet { mv_ctx: 1 }), 0),
        (
            mv_sel(MvCdfSelector::JointShellClass {
                precision: usize::from(MV_PRECISION_ONE_PEL),
                shell_set: 0,
                mv_ctx: 1,
            }),
            0,
        ),
    ];
    for (extra, g, bank, exp_mv, exp_syms) in [
        (
            &[
                (
                    mv_sel(MvCdfSelector::ShellOffsetLowClass {
                        mv_ctx: 1,
                        shell_class: 0,
                    }),
                    1,
                ),
                (mv_sel(MvCdfSelector::ColMvIndex { mv_ctx: 1, ctx: 0 }), 0),
                (None, 0),
            ][..],
            geom(0, 0, 2, 4, 4),
            &[][..],
            MotionVector { row: -504, col: 0 },
            7u64,
        ),
        (
            &[(
                mv_sel(MvCdfSelector::ShellOffsetLowClass {
                    mv_ctx: 1,
                    shell_class: 0,
                }),
                0,
            )][..],
            geom(20, 20, 2, 4, 4),
            &[MotionVector { row: 4, col: -316 }][..],
            MotionVector { row: 0, col: -312 },
            5u64,
        ),
    ] {
        let mut steps = one_pel_hdr.to_vec();
        steps.extend_from_slice(extra);
        let payload = encode_steps(&steps);
        let (mut syms, mut cdfs) = (
            decoder(&payload),
            FrameCdfSubset::from_defaults().tile_copy(),
        );
        let info = read_info(&mut cdfs, &mut syms, &grid, &seq, &core, g, bank, |_, _| {
            None
        })
        .unwrap();
        assert_eq!(
            (info.morph_pred, info.block_mv, syms.symbol_count()),
            (false, exp_mv, exp_syms)
        );
    }

    let (mut lseq, lcore) = large_fixture();
    lseq.inter.as_mut().unwrap().drl_reorder = DrlReorder::Always;
    let mut lgrid = NeighbourMvGrid::new_for_tile(0..64, 0..64).unwrap();
    let intrabc_flags = NeighbourFlagSyntax {
        is_inter: true,
        ref_frame0: INTRABC_REF_FRAME,
        ..NON_INTER_FLAG_SYNTAX
    };
    for (r, c) in [(23, 7), (19, 8)] {
        lgrid.record_flags(r, c, 1, 1, intrabc_flags);
        lgrid.record_motion(r, c, 1, 1, ZERO_NEIGHBOUR_MOTION_VALUES);
    }
    let g_adm = geom(20, 8, 2, 4, 4);
    let ctx = block_neighbour_ctx(&lgrid, &mv_block(g_adm, 16));
    let payload = encode_steps(&[
        (Some(TileCdfSelector::Intrabc { ctx: 2 }), 1),
        (Some(TileCdfSelector::Skip { ctx: 0 }), 0),
        (Some(TileCdfSelector::IntrabcMode), 1),
        (None, 0),
    ]);
    let (mut syms, mut cdfs) = (
        decoder(&payload),
        FrameCdfSubset::from_defaults().tile_copy(),
    );
    let us = read_intrabc_use_and_skip(
        &mut cdfs,
        &mut syms,
        (ctx.intrabc_ctx(), ctx.skip_ctx()),
        &lcore,
        g_adm,
        ByteOffset::new(20),
    )
    .unwrap();
    let info = read_info(
        &mut cdfs,
        &mut syms,
        &lgrid,
        &lseq,
        &lcore,
        g_adm,
        &[],
        |r, c| match (r, c) {
            (23, 7) => Some(MotionVector { row: -512, col: 0 }),
            (19, 8) => Some(MotionVector { row: 0, col: -3072 }),
            _ => None,
        },
    )
    .unwrap();
    assert_eq!(
        us,
        IntrabcUseSkip {
            use_intrabc: true,
            skip_flag: false
        }
    );
    assert_eq!(info.block_mv, MotionVector { row: -512, col: 0 });
}

#[test]
fn luma_prediction_geometry_valid_clamped_and_rejected_cases() {
    let (_, core) = large_fixture();
    let derive = |c: &FrameHeaderCore, r, col, w, h, mv| {
        derive_intrabc_luma_prediction_geometry(
            c,
            geom(r, col, 2, w, h),
            None,
            IntrabcInfo {
                morph_pred: false,
                block_mv: mv,
            },
            ByteOffset::new(20),
        )
    };
    let int_pred = derive(&core, 20, 0, 4, 4, MotionVector { row: -512, col: 0 }).unwrap();
    assert_eq!(
        (
            int_pred.target,
            int_pred.source,
            int_pred.fractional,
            int_pred.scaling.start_x >> 10,
            int_pred.scaling.start_y >> 10,
            (int_pred.scaling.start_x >> 6) & 15,
            (int_pred.scaling.start_y >> 6) & 15
        ),
        (
            PlaneRect::new(0, 80, 16, 16).unwrap(),
            PlaneRect::new(0, 16, 16, 16).unwrap(),
            false,
            0,
            16,
            0,
            0
        )
    );
    let frac = derive(&core, 8, 8, 4, 4, MotionVector { row: -132, col: 0 }).unwrap();
    assert_eq!(
        (
            frac.target,
            frac.source,
            frac.fractional,
            frac.scaling.start_x >> 10,
            frac.scaling.start_y >> 10
        ),
        (
            PlaneRect::new(32, 32, 16, 16).unwrap(),
            PlaneRect::new(32, 32, 16, 16).unwrap(),
            true,
            32,
            15
        )
    );
    assert_ne!((frac.scaling.start_y >> 6) & 15, 0);
    let overlap = derive(&core, 8, 8, 4, 4, MotionVector { row: 0, col: 0 }).unwrap();
    assert_eq!(
        (overlap.source, overlap.fractional),
        (overlap.target, false)
    );

    let mut small = selectable_fixture().1;
    small.frame_size = Some(FrameSize::new(10, 10));
    let tile = small.tile_info.as_mut().unwrap();
    tile.mi_col_starts = splot_core::tile::TileStarts::from_iter_checked([0, 4]).unwrap();
    tile.mi_row_starts = splot_core::tile::TileStarts::from_iter_checked([0, 4]).unwrap();
    for n4h in [2, 4] {
        let p = derive(&small, 2, 0, 4, n4h, MotionVector { row: -64, col: 0 }).unwrap();
        assert_eq!(
            (
                p.target,
                p.source,
                p.fractional,
                p.scaling.last_x,
                p.scaling.last_y
            ),
            (
                PlaneRect::new(0, 8, 16, 8).unwrap(),
                PlaneRect::new(0, 0, 16, 8).unwrap(),
                false,
                15,
                15
            )
        );
    }

    let mut split_tile = core.clone();
    let st = split_tile.tile_info.as_mut().unwrap();
    st.mi_col_starts = splot_core::tile::TileStarts::from_iter_checked([0, 4, 8]).unwrap();
    st.mi_row_starts = splot_core::tile::TileStarts::from_iter_checked([0, 8]).unwrap();
    for err in [
        derive(&core, 0, 8, 4, 4, MotionVector { row: -4, col: 0 }).unwrap_err(),
        derive(&split_tile, 4, 4, 4, 4, MotionVector { row: 0, col: -128 }).unwrap_err(),
        derive(&core, 0, 0, 4, 4, MotionVector { row: -512, col: 0 }).unwrap_err(),
    ] {
        assert!(
            matches!(err, DecodeError::MalformedSource { ref issue } if issue.spec_section() == Some("6.19.7.12"))
        );
    }

    let mut missing_size = core.clone();
    missing_size.frame_size = None;
    for err in [
        derive(&core, 32, 0, 4, 4, MotionVector { row: 0, col: 0 }).unwrap_err(),
        derive(&small, 4, 0, 4, 4, MotionVector { row: -64, col: 0 }).unwrap_err(),
        derive(&missing_size, 8, 8, 4, 4, MotionVector { row: 0, col: 0 }).unwrap_err(),
    ] {
        assert!(matches!(
            err,
            DecodeError::HeaderState {
                source: crate::error::DecodeHeaderStateError::InvalidSelectableTransformRecords
            }
        ));
    }

    assert_eq!(
        build_intrabc_ref_mv_stack_from_candidates(
            &[],
            IntrabcStackGeometry {
                mi_row: 0,
                mi_col: 0,
                n4w: 4,
                n4h: 4,
                sb_samples: 128,
                frame_w: i32::MAX,
                frame_h: i32::MAX
            },
            false,
            &[],
            0,
        ),
        vec![
            MotionVector { row: -1024, col: 0 },
            MotionVector { row: 0, col: -3072 },
            MotionVector { row: -128, col: 0 },
            MotionVector { row: 0, col: -128 }
        ]
    );
}

#[test]
fn contexts_sb_size_capping_tile_state_and_grid_cells() {
    let (mut seq, _) = large_fixture();
    let p = seq.partition.as_mut().unwrap();
    (p.use_256x256_superblock, p.use_128x128_superblock) = (true, false);
    let intra_sb = crate::filters::wienerns_lr::frame_sb_size4(&seq, true).unwrap();
    let inter_sb = crate::filters::wienerns_lr::frame_sb_size4(&seq, false).unwrap();
    assert_eq!((intra_sb, inter_sb), (32, 64));

    let mut grid = NeighbourMvGrid::new_for_tile(0..64, 0..64).unwrap();
    let skip_intrabc = NeighbourFlagSyntax {
        is_inter: true,
        ref_frame0: INTRABC_REF_FRAME,
        skip: true,
        morph_pred: true,
        ..NON_INTER_FLAG_SYNTAX
    };
    grid.record_flags(31, 11, 1, 1, skip_intrabc);
    grid.record_motion(31, 11, 1, 1, ZERO_NEIGHBOUR_MOTION_VALUES);
    let intra_block = mv_block(geom(32, 8, 6, 4, 4), intra_sb);
    let inter_block = mv_block(geom(32, 8, 6, 4, 4), inter_sb);
    let intra_ctx = block_neighbour_ctx(&grid, &intra_block);
    let inter_ctx = block_neighbour_ctx(&grid, &inter_block);
    assert_eq!(
        (
            intra_ctx.intrabc_ctx(),
            inter_ctx.intrabc_ctx(),
            intra_ctx.skip_ctx(),
            inter_ctx.skip_ctx(),
            intra_ctx.morph_pred_ctx(),
            inter_ctx.morph_pred_ctx(),
        ),
        (0, 1, 1, 1, 0, 1)
    );
    let resolve_spatial = |block: &MvBlockContext| {
        grid.capture_spatial_intrabc_probes(block)
            .resolve(|r, c| (r == 31 && c == 11).then_some(MotionVector { row: -512, col: 0 }))
            .candidates
    };
    assert!(resolve_spatial(&intra_block).is_empty());
    assert_eq!(
        &resolve_spatial(&inter_block)[..],
        &[WeightedBv {
            mv: MotionVector { row: -512, col: 0 },
            weight: 1,
        }]
    );
}
