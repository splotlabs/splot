// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameSize, InterControl, IntrabcParams, MvPrecision, TxMode};
use splot_core::headers::sequence::DrlReorder;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig};
use splot_core::symbol_encoder::SymbolEncoder;

use super::*;
use crate::bitstream::tile_payload::{FrameCdfSubset, MvCdfSelector};
use crate::error::DecodeError;
use crate::filters::wienerns_lr::intrabc_ref_mv_stack::{
    IntrabcStackGeometry, WeightedBv, build_intrabc_ref_mv_stack_from_candidates,
    select_intrabc_ref_mv_from_candidates,
};

const BLOCK_16X16: usize = 6;
const SKIP_NBR: IntrabcBlockPrelude = IntrabcBlockPrelude::from_use_skip(IntrabcUseSkip {
    use_intrabc: true,
    skip_flag: true,
});
const ORD_NBR: IntrabcBlockPrelude = IntrabcBlockPrelude::from_use_skip(IntrabcUseSkip {
    use_intrabc: false,
    skip_flag: false,
});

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

fn full_state(r: usize, c: usize, seq: &SequenceHeader, intra: bool) -> TileIntrabcPreludeState {
    TileIntrabcPreludeState::new_for_tile((r, c), 0..r, 0..c, seq, intra, true).unwrap()
}

#[expect(clippy::too_many_arguments)]
fn read_info(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    state: &TileIntrabcPreludeState,
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    g: IntrabcBlockGeometry,
    bank: &[MotionVector],
    resolve_spatial: impl Fn(usize, usize) -> Option<MotionVector>,
) -> Result<IntrabcInfo> {
    let pending =
        read_pending_intrabc_info(cdfs, symbols, state, seq, core, g, ByteOffset::new(20))?;
    let sg = IntrabcStackGeometry {
        mi_row: g.row,
        mi_col: g.col,
        n4w: g.n4w,
        n4h: g.n4h,
        sb_samples: (state.sb_size4 * MI_SIZE) as i32,
        frame_w: (state.mi_cols * MI_SIZE) as i32,
        frame_h: (state.mi_rows * MI_SIZE) as i32,
    };
    let spatial = state
        .capture_spatial_intrabc_probes(g)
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
    let (g, st) = (geom(20, 0, 2, 4, 4), full_state(64, 64, &seq, true));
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
        let us = read_intrabc_use_and_skip(
            &mut cdfs,
            &mut syms,
            &st,
            None,
            &core,
            g,
            ByteOffset::new(20),
        )
        .unwrap();
        let info = read_info(&mut cdfs, &mut syms, &st, &seq, &core, g, &[], |_, _| None).unwrap();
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
        &st,
        None,
        &core,
        geom(0, 0, 2, 4, 4),
        ByteOffset::new(20),
    )
    .unwrap();
    assert_eq!((us, syms.symbol_count()), (IntrabcUseSkip::default(), 1));

    let (mut mseq, mut mcore) = selectable_fixture();
    mseq.inter.as_mut().unwrap().enable_bawp = true;
    mcore.allow_screen_content_tools = Some(true);
    let mst = full_state(64, 64, &mseq, true);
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
        let info = read_info(&mut cdfs, &mut syms, &mst, &mseq, &mcore, g, &[], |_, _| {
            None
        })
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
    let st = full_state(64, 64, &seq, true);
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
        let info = read_info(&mut cdfs, &mut syms, &st, &seq, &core, g, bank, |_, _| None).unwrap();
        assert_eq!(
            (info.morph_pred, info.block_mv, syms.symbol_count()),
            (false, exp_mv, exp_syms)
        );
    }

    let (mut lseq, lcore) = large_fixture();
    lseq.inter.as_mut().unwrap().drl_reorder = DrlReorder::Always;
    let mut lst = full_state(64, 64, &lseq, true);
    let nbr = IntrabcBlockPrelude::from_use_skip(IntrabcUseSkip {
        use_intrabc: true,
        skip_flag: false,
    });
    lst.record_block(23, 7, 1, 1, nbr).unwrap();
    lst.record_block(19, 8, 1, 1, nbr).unwrap();
    let g_adm = geom(20, 8, 2, 4, 4);
    let payload = encode_steps(&[
        (Some(TileCdfSelector::Intrabc { ctx: 1 }), 1),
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
        &lst,
        None,
        &lcore,
        g_adm,
        ByteOffset::new(20),
    )
    .unwrap();
    let info = read_info(
        &mut cdfs,
        &mut syms,
        &lst,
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
}

#[test]
fn contexts_sb_size_capping_tile_state_and_grid_cells() {
    let (mut seq, _) = large_fixture();
    for (rec_r, q_r, expected) in [
        (
            15,
            16,
            &[WeightedBv {
                mv: MotionVector { row: -512, col: 0 },
                weight: 0,
            }][..],
        ),
        (19, 20, &[][..]),
    ] {
        let mut st = full_state(64, 64, &seq, true);
        st.record_block(rec_r, 54, 1, 1, SKIP_NBR).unwrap();
        let resolved = st
            .capture_spatial_intrabc_probes(geom(q_r, 56, BLOCK_16X16, 8, 16))
            .resolve(|r, c| (r == rec_r && c == 54).then_some(MotionVector { row: -512, col: 0 }));
        assert_eq!(&resolved.candidates[..], expected);
    }

    let p = seq.partition.as_mut().unwrap();
    (p.use_256x256_superblock, p.use_128x128_superblock) = (true, false);
    let (mut intra, mut inter) = (
        full_state(64, 64, &seq, true),
        full_state(64, 64, &seq, false),
    );
    intra.record_block(31, 11, 1, 1, SKIP_NBR).unwrap();
    inter.record_block(31, 11, 1, 1, SKIP_NBR).unwrap();
    assert_eq!(
        (
            intra.sb_size4,
            inter.sb_size4,
            intra.intrabc_ctx(32, 8, 4, 4).unwrap(),
            inter.intrabc_ctx(32, 8, 4, 4).unwrap(),
            intra.skip_ctx(32, 8, 4, 4).unwrap(),
            inter.skip_ctx(32, 8, 4, 4).unwrap()
        ),
        (32, 64, 0, 1, 1, 1)
    );
    let g256 = geom(32, 8, BLOCK_16X16, 4, 4);
    let res = |st: &TileIntrabcPreludeState| {
        st.capture_spatial_intrabc_probes(g256)
            .resolve(|r, c| (r == 31 && c == 11).then_some(MotionVector { row: -512, col: 0 }))
            .candidates
    };
    assert!(res(&intra).is_empty());
    assert_eq!(
        &res(&inter)[..],
        &[WeightedBv {
            mv: MotionVector { row: -512, col: 0 },
            weight: 1
        }]
    );

    let (base_seq, _) = selectable_fixture();
    for (blocks, probe, expected) in [
        (
            &[
                (15, 4, 4, 1, SKIP_NBR),
                (15, 8, 4, 1, SKIP_NBR),
                (16, 3, 1, 4, ORD_NBR),
                (16, 4, 4, 4, SKIP_NBR),
            ][..],
            (16, 8, 4, 4),
            2,
        ),
        (
            &[
                (23, 7, 1, 1, ORD_NBR),
                (19, 11, 1, 1, ORD_NBR),
                (20, 7, 1, 1, SKIP_NBR),
                (19, 8, 1, 1, SKIP_NBR),
            ][..],
            (20, 8, 4, 4),
            0,
        ),
        (&[(0, 7, 1, 1, SKIP_NBR)][..], (0, 8, 4, 1), 2),
    ] {
        let mut st = full_state(64, 64, &base_seq, true);
        for &(r, c, w, h, pr) in blocks {
            st.record_block(r, c, w, h, pr).unwrap();
        }
        assert_eq!(
            (
                st.intrabc_ctx(probe.0, probe.1, probe.2, probe.3).unwrap(),
                st.skip_ctx(probe.0, probe.1, probe.2, probe.3).unwrap()
            ),
            (expected, expected)
        );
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

    let has_cell = |st: &TileIntrabcPreludeState, r, c| {
        st.index(r, c)
            .map(|i| i.is_some_and(|k| st.values[k].contains(IntrabcGridCell::CODED)))
    };
    let mut tile =
        TileIntrabcPreludeState::new_for_tile((12, 16), 4..8, 8..12, &base_seq, true, true)
            .unwrap();
    assert_eq!(tile.values.len(), 16);
    tile.record_block(5, 9, 2, 2, SKIP_NBR).unwrap();
    for r in 5..7 {
        for c in 9..11 {
            assert!(has_cell(&tile, r, c).unwrap());
        }
    }
    assert!(
        !has_cell(&tile, 4, 8).unwrap()
            && has_cell(&tile, 3, 9).is_err()
            && has_cell(&tile, 5, 12).is_err()
    );

    let mut disabled =
        TileIntrabcPreludeState::new_for_tile((270, 480), 0..270, 0..480, &base_seq, false, false)
            .unwrap();
    disabled.record_block(0, 0, 16, 16, SKIP_NBR).unwrap();
    assert!(disabled.values.is_empty());

    assert_eq!(core::mem::size_of::<IntrabcGridCell>(), 4);
    let pr = IntrabcBlockPrelude {
        use_intrabc: true,
        is_inter: false,
        skip_flag: true,
        morph_pred: true,
    };
    let cell = IntrabcGridCell::new(pr, (1 << 24) - 1).unwrap();
    assert!(cell.contains(
        IntrabcGridCell::CODED
            | IntrabcGridCell::USE_INTRABC
            | IntrabcGridCell::SKIP
            | IntrabcGridCell::MORPH_PRED
    ));
    assert!(!cell.contains(IntrabcGridCell::IS_INTER) && (cell.0 >> 8) == (1 << 24) - 1);
    assert!(IntrabcGridCell::new(pr, 1 << 24).is_err());

    let mut slot =
        TileIntrabcPreludeState::new_for_tile((16, 16), 0..16, 0..16, &base_seq, true, true)
            .unwrap();
    let ptr = slot.values.as_ptr();
    for i in 0..8 {
        slot.record_block(0, 0, 4, 4, SKIP_NBR).unwrap();
        let en = i % 2 == 0;
        slot.reset_for_tile((16, 16), 0..16, 0..16, &base_seq, true, en)
            .unwrap();
        assert_eq!(slot.values.as_ptr(), ptr);
        assert_eq!(
            slot,
            TileIntrabcPreludeState::new_for_tile((16, 16), 0..16, 0..16, &base_seq, true, en)
                .unwrap()
        );
    }
}
