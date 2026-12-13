// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra transform-block coefficient decode helpers.

use crate::bitstream::tile_payload::{TileCoeffFrameFacts, symbol_decoder};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::tables::conversion::{MAX_TX_SIZE_RECT, TX_WIDTH_LOG2};

use super::*;

const PAYLOAD: [u8; 2] = [0x00, 0x80];
const INTER_TX: usize = TX_8X16;
const INTER_EOB: usize = 10;

fn tile_cdfs() -> TileCdfSubset {
    crate::bitstream::tile_payload::FrameCdfSubset::from_defaults().tile_copy()
}

fn encode_syms(seq: &[(TileCdfSelector, u8)]) -> Vec<u8> {
    let mut cdfs = tile_cdfs();
    let mut enc = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    );
    for &(sel, val) in seq {
        cdfs.with_row_mut(sel, |row| enc.write_symbol_u16(row, Symbol::new(val)))
            .unwrap()
            .unwrap();
    }
    enc.finish().unwrap().into_bytes()
}

fn coeff_block(eob: u16, quant_len: usize, tx: usize) -> LumaCoeffBlock {
    LumaCoeffBlock {
        eob,
        quant_len: quant_len as u16,
        ..LumaCoeffBlock::empty(tx, false)
    }
}

fn dc_ctx() -> LumaTransformTypeContext {
    LumaTransformTypeContext::new(IntraYMode::Dc, 0)
}

fn facts_base() -> TileCoeffFrameFacts {
    TileCoeffFrameFacts {
        enable_fsc: false,
        enable_intra_ist: false,
        enable_inter_ist: false,
        enable_chroma_dctonly: false,
        enable_cctx: false,
        reduced_tx_part_set: false,
        reduced_tx_set: 0,
        lossless_array: [false; MAX_SEGMENTS],
        allow_tcq: false,
        allow_parity_hiding: false,
        base_q_idx: 128,
    }
}

fn facts_tools(intra_ist: bool, chroma_dctonly: bool, cctx: bool) -> TileCoeffFrameFacts {
    TileCoeffFrameFacts {
        enable_intra_ist: intra_ist,
        enable_chroma_dctonly: chroma_dctonly,
        enable_cctx: cctx,
        ..facts_base()
    }
}

fn lossless_facts() -> TileCoeffFrameFacts {
    let mut f = facts_tools(true, false, false);
    f.lossless_array[0] = true;
    f
}

fn tx_set_for(f: &TileCoeffFrameFacts, plane: usize, tx: usize, inter: bool) -> usize {
    transform_set_from_flags(f.reduced_tx_set, f.enable_chroma_dctonly, plane, tx, inter)
        .unwrap_or(0)
}

fn invalid_ctx<T>(r: &Result<T, GeneralIntraResidualError>) -> Option<&'static str> {
    match r {
        Err(GeneralIntraResidualError::InvalidReconstructionState { context }) => Some(*context),
        _ => None,
    }
}

fn rec_into<T: splot_recon::ReconSample>(
    blk: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    (q, plane, lw, lh, fsc, luma, bd): (
        u32,
        PlaneId,
        u32,
        u32,
        bool,
        Option<LumaTransformTypeContext>,
        BitDepth,
    ),
) -> Result<(), GeneralIntraResidualError> {
    reconstruct_general_intra_coeff_block_rect_with_prediction_into(
        blk, pred, out, q, plane, lw, lh, fsc, luma, None, bd,
    )
}

fn run_handoff(
    facts: &TileCoeffFrameFacts,
    (plane, tx, inter, lossless, fsc, eob, cctx_ok): (usize, usize, bool, bool, bool, usize, bool),
    luma: Option<LumaTransformTypeContext>,
    payload: &[u8],
) -> (
    Result<TransformToolResidualMetadata, GeneralIntraResidualError>,
    u64,
) {
    let mut cdfs = tile_cdfs();
    let mut syms = symbol_decoder(payload, ByteOffset::new(0), CdfUpdateMode::Disabled);
    let tx_set = if lossless {
        0
    } else {
        tx_set_for(facts, plane, tx, inter)
    };
    let res = ensure_transform_tool_residual_handoff(
        &mut cdfs,
        &mut syms,
        TransformToolResidualInput {
            frame_facts: facts,
            plane,
            tx_size: tx,
            tx_set,
            is_inter: inter,
            lossless,
            fsc_mode: fsc,
            eob,
            cctx_allowed: cctx_ok,
            luma_transform_type_context: luma,
        },
    );
    (res, syms.symbol_count())
}

#[test]
fn reconstruct_with_prediction_shapes_errors_reuse_and_scratch_isolation() {
    let mut q16 = vec![0i32; 16];
    q16[0] = 1;
    let b16 = coeff_block(1, 16, DCT_DCT);
    assert!(matches!(
        rec_into(
            b16.view(&q16),
            &[128u8; 8],
            &mut Vec::new(),
            (64, PlaneId::Y, 2, 2, false, None, BitDepth::Eight)
        ),
        Err(GeneralIntraResidualError::PredictionLength {
            expected: 16,
            actual: 8
        })
    ));

    let mut out16 = vec![u16::MAX; 64];
    let alloc = out16.as_ptr();
    for (lw, lh) in [(2, 3), (2, 3), (2, 2), (3, 3), (2, 3)] {
        let n = 1 << (lw + lh);
        let mut q = vec![0; n];
        q[0] = 1;
        let (blk, pred, mut exp) = (coeff_block(1, n, DCT_DCT), vec![301u16; n], Vec::new());
        out16.fill(u16::MAX);
        for dst in [&mut exp, &mut out16] {
            rec_into(
                blk.view(&q),
                &pred,
                dst,
                (80, PlaneId::Y, lw, lh, false, None, BitDepth::Ten),
            )
            .unwrap();
        }
        assert_eq!((out16.as_slice(), out16.as_ptr()), (exp.as_slice(), alloc));
        if (lw, lh) == (2, 3) {
            assert_eq!(out16, vec![302; 32]);
        }
    }

    let mut q64 = vec![0; 1024];
    q64[0] = 1;
    let (b64, pred64, mut out64) = (
        coeff_block(1, 1024, DCT_DCT),
        vec![128u8; 4096],
        Vec::with_capacity(4096),
    );
    let alloc64 = out64.as_ptr();
    rec_into(
        b64.view(&q64),
        &pred64,
        &mut out64,
        (64, PlaneId::Y, 6, 6, false, None, BitDepth::Eight),
    )
    .unwrap();
    assert_eq!(out64.as_ptr(), alloc64);
    assert_eq!(out64, pred64);

    let mut q15 = vec![0; 15];
    q15[0] = 1;
    let (b15, mut kept, pred16) = (coeff_block(1, 15, DCT_DCT), vec![91u8; 7], vec![128u8; 16]);
    assert!(matches!(
        rec_into(
            b15.view(&q15),
            &pred16,
            &mut kept,
            (64, PlaneId::Y, 2, 2, false, None, BitDepth::Eight)
        ),
        Err(GeneralIntraResidualError::QuantLength {
            expected: 16,
            actual: 15
        })
    ));
    assert_eq!(kept, vec![91; 7]);
    assert!(matches!(
        rec_into(
            b15.view(&q15),
            &pred16[..15],
            &mut kept,
            (64, PlaneId::Y, 2, 2, false, None, BitDepth::Eight)
        ),
        Err(GeneralIntraResidualError::PredictionLength {
            expected: 16,
            actual: 15
        })
    ));
    assert_eq!(kept, vec![91; 7]);

    let run_block = |len: usize,
                     entries: &[(usize, i32)],
                     eob: u16,
                     pred_v: u16,
                     qindex: u32,
                     plane: PlaneId,
                     log2: u32|
     -> Vec<u16> {
        let mut quant = vec![0i32; len];
        for &(i, val) in entries {
            quant[i] = val;
        }
        let (blk, mut out) = (coeff_block(eob, len, DCT_DCT), Vec::new());
        rec_into(
            blk.view(&quant),
            &vec![pred_v; len],
            &mut out,
            (qindex, plane, log2, log2, false, None, BitDepth::Ten),
        )
        .unwrap();
        out
    };
    let ra = move || run_block(16, &[(0, 37), (1, -21), (5, 9)], 6, 301, 80, PlaneId::Y, 2);
    let rb = move || run_block(64, &[(0, -5), (9, 61)], 10, 144, 96, PlaneId::U, 3);
    let (a1, b1, a2) = (ra(), rb(), ra());
    let (fa, fb) = std::thread::spawn(move || (ra(), rb())).join().unwrap();
    assert_eq!((a1, b1, a2), (fa.clone(), fb, fa));
}

#[test]
fn luma_transform_partitions_geometry_cdfs_and_bounds() {
    type Geom = (usize, usize, usize, usize, bool);
    for (tx, exp) in [
        (0, 0),
        (1, 1),
        (2, 2),
        (3, 3),
        (TX_64X64, 4),
        (usize::MAX, 0),
        (TX_SIZE_SQR.len(), 0),
    ] {
        assert_eq!(txb_skip_tx_size_ctx(tx), exp);
    }
    assert_eq!(
        (0..=6)
            .map(LumaTxPartition::from_partition_type_symbol)
            .collect::<Vec<_>>(),
        [
            LumaTxPartition::Split,
            LumaTxPartition::Horz,
            LumaTxPartition::Vert,
            LumaTxPartition::Horz4,
            LumaTxPartition::Vert4,
            LumaTxPartition::Horz5,
            LumaTxPartition::Vert5
        ]
    );
    for (i, &max_tx) in MAX_TX_SIZE_RECT.iter().enumerate() {
        let bs = BlockSize::new(i).unwrap();
        let c = LumaTransformPartitionContext::new(bs);
        assert_eq!((c.block_size(), c.max_tx_size()), (bs, max_tx as usize));
    }

    let cases: &[(LumaTxPartition, &[Geom])] = &[
        (LumaTxPartition::None, &[(64, 32, 16, 16, false)]),
        (
            LumaTxPartition::Split,
            &[
                (64, 32, 8, 8, false),
                (72, 32, 8, 8, false),
                (64, 40, 8, 8, false),
                (72, 40, 8, 8, false),
            ],
        ),
        (
            LumaTxPartition::Horz,
            &[(64, 32, 16, 8, false), (64, 40, 16, 8, false)],
        ),
        (
            LumaTxPartition::Vert,
            &[(64, 32, 8, 16, false), (72, 32, 8, 16, false)],
        ),
        (
            LumaTxPartition::Horz4,
            &[
                (64, 32, 16, 4, false),
                (64, 36, 16, 4, false),
                (64, 40, 16, 4, false),
                (64, 44, 16, 4, false),
            ],
        ),
        (
            LumaTxPartition::Vert4,
            &[
                (64, 32, 4, 16, false),
                (68, 32, 4, 16, false),
                (72, 32, 4, 16, false),
                (76, 32, 4, 16, false),
            ],
        ),
        (
            LumaTxPartition::Horz5,
            &[
                (64, 32, 8, 4, false),
                (72, 32, 8, 4, true),
                (64, 36, 16, 8, true),
                (64, 44, 8, 4, true),
                (72, 44, 8, 4, true),
            ],
        ),
        (
            LumaTxPartition::Vert5,
            &[
                (64, 32, 4, 8, false),
                (64, 40, 4, 8, true),
                (68, 32, 8, 16, true),
                (76, 32, 4, 8, true),
                (76, 40, 4, 8, true),
            ],
        ),
    ];
    for &(part, exp) in cases {
        let recs = luma_transform_records_for_partition(64, 32, TX_16X16, part).unwrap();
        let actual: Vec<_> = recs
            .map(|r| {
                let (w, h) = tx_size_dimensions(r.tx_size).unwrap();
                (r.x, r.y, w, h, r.middle)
            })
            .collect();
        assert_eq!(actual, exp, "{part:?}");
    }

    let read_p = |seq: &[(TileCdfSelector, u8)], bs, can_h, can_v, red| {
        let p = encode_syms(seq);
        let mut syms = symbol_decoder(&p, ByteOffset::new(0), CdfUpdateMode::Disabled);
        let part = read_luma_tx_partition_type(
            &mut tile_cdfs(),
            &mut syms,
            bs,
            false,
            false,
            can_h,
            can_v,
            red,
        )
        .unwrap();
        syms.exit_symbol().unwrap();
        part
    };
    let do_p = |g| {
        (
            TileCdfSelector::TxDoPartition {
                fsc_mode: 0,
                is_inter: 0,
                txfm_split_group: g,
            },
            1,
        )
    };
    for red in [false, true] {
        assert_eq!(
            read_p(
                &[
                    do_p(1),
                    (
                        TileCdfSelector::TxPartitionType {
                            fsc_mode: 0,
                            is_inter: 0,
                            ctx: 0,
                            reduced: red
                        },
                        3
                    )
                ],
                3,
                true,
                true,
                red
            ),
            LumaTxPartition::Horz4
        );
    }
    assert_eq!(
        read_p(
            &[
                do_p(8),
                (
                    TileCdfSelector::Tx2Or3PartitionType {
                        fsc_mode: 0,
                        is_inter: 0,
                        ctx: 0
                    },
                    1
                )
            ],
            19,
            true,
            false,
            false
        ),
        LumaTxPartition::Horz4
    );
    assert_eq!(
        read_p(&[do_p(8)], 19, true, false, true),
        LumaTxPartition::Horz
    );

    let mut f = facts_base();
    f.reduced_tx_set = 3;
    assert_eq!((f.reduced_tx_set, f.reduced_tx_part_set()), (3, false));
    (f.reduced_tx_set, f.reduced_tx_part_set) = (0, true);
    assert_eq!((f.reduced_tx_set, f.reduced_tx_part_set()), (0, true));

    let max_tx = LumaTransformPartitionContext::new(BlockSize::new(3).unwrap()).max_tx_size();
    let (tw, th) = tx_size_dimensions(max_tx).unwrap();
    for (sym, exp_part, (w, h)) in [
        (3, LumaTxPartition::Horz4, (8, 0)),
        (4, LumaTxPartition::Vert4, (0, 8)),
        (5, LumaTxPartition::Horz5, (4, 0)),
        (6, LumaTxPartition::Vert5, (0, 4)),
    ] {
        let part = read_p(
            &[
                do_p(1),
                (
                    TileCdfSelector::TxPartitionType {
                        fsc_mode: 0,
                        is_inter: 0,
                        ctx: 0,
                        reduced: false,
                    },
                    sym,
                ),
            ],
            3,
            tx_size_from_dimensions(tw, th >> 1).is_some(),
            tx_size_from_dimensions(tw >> 1, th).is_some(),
            false,
        );
        assert_eq!(part, exp_part);
        assert!(
            matches!(luma_transform_records_for_partition(0, 0, max_tx, part), Err(GeneralIntraResidualError::InvalidTransformPartitionDimensions { width, height }) if (width, height) == (w, h))
        );
    }

    let split =
        luma_transform_records_for_partition(64, 32, TX_16X16, LumaTxPartition::Split).unwrap();
    assert!(!luma_partition_record_fills_block(
        true,
        split.len(),
        split.clone().next().unwrap(),
        64,
        32
    ));
    assert_eq!(
        (
            txb_skip_ctx_luma(0, 0, false, false),
            txb_skip_ctx_luma(0, 0, true, false)
        ),
        (1, 0)
    );
    assert!(luma_partition_record_fills_block(
        true,
        1,
        LumaTransformPartitionRecord {
            middle: false,
            x: 64,
            y: 32,
            tx_size: TX_16X16
        },
        64,
        32
    ));
    let vis: Vec<_> =
        luma_transform_records_for_partition(320, 64, TX_64X64, LumaTxPartition::Split)
            .unwrap()
            .filter(|r| luma_transform_record_starts_in_frame(r, 352, 288))
            .map(|r| (r.x, r.y))
            .collect();
    assert_eq!(vis, [(320, 64), (320, 96)]);
}

#[test]
fn transform_tool_handoff_lossless_fsc_ist_and_cctx_rules() {
    let set1_sec = |tx, it, st, sel, mps| {
        let sqr = TX_SIZE_SQR[tx] as usize;
        encode_syms(&[
            (TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr: sqr }, it),
            (
                TileCdfSelector::SecTxType {
                    is_inter: 0,
                    tx_size_sqr: sqr,
                },
                st,
            ),
            (sel, mps),
        ])
    };
    let set1 = |tx, it| {
        encode_syms(&[(
            TileCdfSelector::IntraTxTypeSet1 {
                tx_size_sqr: TX_SIZE_SQR[tx] as usize,
            },
            it,
        )])
    };
    let sec_only = |tx, st, mps| {
        let mut s = vec![(
            TileCdfSelector::SecTxType {
                is_inter: 0,
                tx_size_sqr: TX_SIZE_SQR[tx] as usize,
            },
            st,
        )];
        if let Some(m) = mps {
            s.push((TileCdfSelector::MostProbableStxSet, m));
        }
        encode_syms(&s)
    };

    let (lf, fsc_f, ist_f, plain, dc) = (
        lossless_facts(),
        TileCoeffFrameFacts {
            enable_fsc: true,
            ..facts_base()
        },
        facts_tools(true, false, false),
        facts_tools(false, false, false),
        dc_ctx(),
    );
    let (m, n) = run_handoff(
        &lf,
        (0, TX_8X8, false, true, false, 2, true),
        Some(dc),
        &set1_sec(TX_8X8, 1, 1, TileCdfSelector::MostProbableStxSet, 2),
    );
    let m = m.unwrap();
    assert_eq!((m.luma_tx_type, m.intra_ist, n), (DCT_DCT, None, 0));
    assert_eq!(
        run_handoff(
            &lf,
            (0, TX_8X8, false, true, true, 2, true),
            None,
            &set1(TX_8X8, 1)
        )
        .0
        .unwrap()
        .luma_tx_type,
        IDTX
    );
    assert_eq!(
        run_handoff(&lf, (1, TX_4X4, false, true, true, 2, true), None, &PAYLOAD)
            .0
            .unwrap()
            .luma_tx_type,
        IDTX
    );
    let m = run_handoff(
        &fsc_f,
        (0, TX_8X8, false, false, true, 2, true),
        None,
        &PAYLOAD,
    )
    .0
    .unwrap();
    assert_eq!((m.luma_tx_type, m.intra_ist), (IDTX, None));

    for (facts, tx, exp_ctx) in [
        (fsc_f, TX_8X8, "active luma transform context"),
        (ist_f, TX_32X32, "intra IST luma context"),
    ] {
        let (mut cdfs, mut syms) = (
            tile_cdfs(),
            symbol_decoder(&PAYLOAD, ByteOffset::new(0), CdfUpdateMode::Disabled),
        );
        let (before, sc, cb) = (cdfs.clone(), syms.symbol_count(), syms.consumed_bits());
        let r = ensure_transform_tool_residual_handoff(
            &mut cdfs,
            &mut syms,
            TransformToolResidualInput {
                frame_facts: &facts,
                plane: 0,
                tx_size: tx,
                tx_set: tx_set_for(&facts, 0, tx, false),
                is_inter: false,
                lossless: false,
                fsc_mode: false,
                eob: 2,
                cctx_allowed: true,
                luma_transform_type_context: None,
            },
        );
        assert_eq!(
            (
                invalid_ctx(&r),
                syms.symbol_count(),
                syms.consumed_bits(),
                cdfs
            ),
            (Some(exp_ctx), sc, cb, before)
        );
    }

    assert!(
        run_handoff(
            &ist_f,
            (0, TX_32X32, false, false, false, IST_8X8_HEIGHT + 1, true),
            Some(dc),
            &PAYLOAD
        )
        .0
        .is_ok()
    );
    assert!(
        run_handoff(
            &ist_f,
            (0, TX_32X32, false, false, false, 2, true),
            Some(dc),
            &PAYLOAD
        )
        .0
        .is_ok()
    );
    assert_eq!(
        run_handoff(
            &ist_f,
            (0, TX_32X32, false, false, false, 2, true),
            Some(dc),
            &sec_only(TX_32X32, 1, Some(2))
        )
        .0
        .unwrap()
        .intra_ist,
        Some(IntraIstSyntax {
            sec_tx_type: 1,
            most_probable_stx_set: Some(2)
        })
    );

    assert_eq!(md_idx_luma_tx_type(TX_8X8, dc, 0).unwrap(), DCT_DCT);
    let (t1, t2) = (
        md_idx_luma_tx_type(TX_8X8, dc, 1).unwrap(),
        md_idx_luma_tx_type(TX_8X8, dc, 2).unwrap(),
    );
    assert!(t1 != DCT_DCT && t2 != DCT_DCT && t2 != ADST_ADST);
    assert_eq!(
        run_handoff(
            &plain,
            (0, TX_8X8, false, false, false, 2, true),
            Some(dc),
            &set1(TX_8X8, 1)
        )
        .0
        .unwrap()
        .luma_tx_type,
        t1
    );
    let m2 = run_handoff(
        &ist_f,
        (0, TX_8X8, false, false, false, 2, true),
        Some(dc),
        &set1(TX_8X8, 2),
    )
    .0
    .unwrap();
    assert_eq!((m2.luma_tx_type, m2.intra_ist), (t2, None));
    let m_red = run_handoff(
        &ist_f,
        (
            0,
            TX_16X16,
            false,
            false,
            false,
            IST_8X8_HEIGHT_RED + 1,
            true,
        ),
        Some(dc),
        &set1(TX_16X16, 1),
    )
    .0
    .unwrap();
    assert_eq!((m_red.luma_tx_type, m_red.intra_ist), (ADST_ADST, None));
    let m_adst = run_handoff(
        &ist_f,
        (0, TX_8X8, false, false, false, 5, true),
        Some(dc),
        &set1_sec(TX_8X8, 1, 1, TileCdfSelector::MostProbableStxSetAdst, 2),
    )
    .0
    .unwrap();
    assert_eq!(
        (m_adst.luma_tx_type, m_adst.intra_ist),
        (
            ADST_ADST,
            Some(IntraIstSyntax {
                sec_tx_type: 1,
                most_probable_stx_set: Some(2)
            })
        )
    );

    let cctx_p = encode_syms(&[(TileCdfSelector::CctxType, 1)]);
    let mut lf_cctx = facts_tools(false, false, true);
    lf_cctx.lossless_array[0] = true;
    let (m, n) = run_handoff(
        &lf_cctx,
        (1, TX_8X8, false, true, false, 2, true),
        None,
        &cctx_p,
    );
    assert_eq!((m.unwrap().cctx_type, n), (None, 0));

    let cf = facts_tools(false, false, true);
    for (inter, eob) in [(false, 2), (true, 1)] {
        for (ok, exp_c, exp_n) in [(false, None, 0), (true, Some(1), 1)] {
            let (m, n) = run_handoff(
                &cf,
                (1, TX_32X32, inter, false, false, eob, ok),
                None,
                &cctx_p,
            );
            assert_eq!((m.unwrap().cctx_type, n), (exp_c, exp_n));
        }
        for ct in [0u8, 1] {
            let p = encode_syms(&[(TileCdfSelector::CctxType, ct)]);
            assert_eq!(
                run_handoff(&cf, (1, TX_8X8, inter, false, false, eob, true), None, &p)
                    .0
                    .unwrap()
                    .cctx_type,
                Some(usize::from(ct))
            );
        }
    }
    for (inter, w, h, ok) in [
        (true, 64, 64, true),
        (false, 16, 64, true),
        (false, 64, 16, true),
        (false, 16, 16, true),
        (false, 32, 32, false),
        (false, 32, 64, false),
        (false, 64, 64, false),
    ] {
        assert_eq!(is_cctx_geometry_allowed(inter, w, h), ok);
    }
    for (sym, exp) in [(0u8, DCT_DCT), (1, IDTX)] {
        let (m, n) = run_handoff(
            &lf,
            (0, TX_4X4, true, true, false, 16, true),
            None,
            &encode_syms(&[(TileCdfSelector::LosslessInterTxType, sym)]),
        );
        assert_eq!((m.unwrap().luma_tx_type, n), (exp, 1));
    }
    assert_eq!(
        run_handoff(&lf, (0, TX_8X8, true, true, false, 16, true), None, &[])
            .0
            .unwrap()
            .luma_tx_type,
        IDTX
    );
    let (m, n) = run_handoff(
        &lf,
        (1, TX_4X4, true, true, false, 16, true),
        None,
        &encode_syms(&[(TileCdfSelector::LosslessInterTxType, 1)]),
    );
    assert_eq!((m.unwrap().luma_tx_type, n), (DCT_DCT, 0));
    assert!(
        run_handoff(
            &plain,
            (1, TX_8X8, false, false, false, 1, true),
            None,
            &PAYLOAD
        )
        .0
        .is_ok()
    );
    assert!(
        run_handoff(
            &plain,
            (2, TX_8X8, true, false, false, 1, true),
            None,
            &PAYLOAD
        )
        .0
        .is_ok()
    );
}

#[test]
fn tx_type_tables_ist_domains_and_staged_configs() {
    let modes = [
        IntraYMode::Dc,
        IntraYMode::Vertical,
        IntraYMode::Horizontal,
        IntraYMode::D45,
        IntraYMode::D135,
        IntraYMode::D113,
        IntraYMode::D157,
        IntraYMode::D203,
        IntraYMode::D67,
        IntraYMode::Smooth,
        IntraYMode::SmoothVertical,
        IntraYMode::SmoothHorizontal,
        IntraYMode::Paeth,
    ];
    for tx in 0..TX_WIDTH.len() {
        let (w, h) = tx_size_dimensions(tx).unwrap();
        for mode in modes {
            for delta in -3..=3 {
                for mrl in 0..=3 {
                    assert!(
                        directional_intra_dir(
                            LumaTransformTypeContext::with_mrl_indices(mode, delta, mrl, None),
                            (w, h),
                            "test"
                        )
                        .is_ok()
                    );
                }
            }
        }
        let exp_stx = if w >= 8 && h >= 8 {
            TileCdfSelector::MostProbableStxSetAdst
        } else {
            TileCdfSelector::MostProbableStxSet
        };
        assert_eq!(
            intra_ist_most_probable_stx_selector(tx, ADST_ADST).unwrap(),
            exp_stx
        );
        assert_eq!(
            intra_ist_most_probable_stx_selector(tx, DCT_DCT).unwrap(),
            TileCdfSelector::MostProbableStxSet
        );
    }
    for (mode, row) in INV_MOST_PROBABLE_STX_MAPPING.iter().enumerate() {
        for set in 0..row.len() {
            assert!(intra_secondary_transform_kernel(mode, DCT_DCT, set, 8, 8).is_ok());
        }
    }
    for (mode, row) in INV_MOST_PROBABLE_STX_MAPPING_ADST.iter().enumerate() {
        for set in 0..row.len() {
            assert!(intra_secondary_transform_kernel(mode, ADST_ADST, set, 8, 8).is_ok());
        }
    }

    let bad_ist = LumaCoeffBlock {
        intra_ist: Some(IntraIstSyntax {
            sec_tx_type: 1,
            most_probable_stx_set: Some(0),
        }),
        ..coeff_block(2, 16, DCT_DCT)
    };
    assert_eq!(
        invalid_ctx(&reconstruct::resolve_secondary_inverse_transform(
            bad_ist.view(&[0; 16]),
            1,
            2,
            BitDepth::Eight,
            Some(dc_ctx())
        )),
        Some("intra IST transform shape")
    );

    assert_eq!(inter_tx_type_long_ctx(INTER_TX, INTER_EOB).unwrap(), 0);
    for ((tx, (w, h)), wl) in TX_WIDTH
        .into_iter()
        .zip(TX_HEIGHT)
        .enumerate()
        .zip(TX_WIDTH_LOG2)
    {
        let (max_d, w, h) = (
            (w.min(32) + h.min(32) - 4) as usize,
            w.min(32) as usize,
            h.min(32) as usize,
        );
        for eob in 1..=w * h {
            let d = ((eob - 1) % w) + ((eob - 1) >> wl.min(5));
            assert_eq!(
                inter_tx_type_long_ctx(tx, eob).unwrap(),
                if d < 2 {
                    1
                } else if d > max_d {
                    2
                } else {
                    0
                }
            );
            assert_eq!(
                inter_ist_can_read_sec_tx(tx, eob).unwrap(),
                w >= 16 && h >= 16 && eob <= ist_eob_limit(tx, DCT_DCT).unwrap()
            );
        }
    }

    let sqr = TX_SIZE_SQR[INTER_TX] as usize;
    let read_i = |tx_set, seq: &[(TileCdfSelector, u8)]| {
        let p = encode_syms(seq);
        read_active_inter_transform_type(
            &mut tile_cdfs(),
            &mut symbol_decoder(&p, ByteOffset::new(0), CdfUpdateMode::Disabled),
            INTER_TX,
            tx_set,
            INTER_EOB,
        )
        .unwrap()
    };
    let s1 = TileCdfSelector::InterTxTypeSet1 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    let s2 = TileCdfSelector::InterTxTypeSet2 { ctx: 0 };
    let s3 = TileCdfSelector::InterTxTypeSet3 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    let s4 = TileCdfSelector::InterTxTypeSet4 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    for (set, seq, exp) in [
        (
            TX_SET_INTER_1,
            &[
                (s1, 0),
                (TileCdfSelector::InterTxTypeIndexSet1 { ctx: 0 }, 7),
            ][..],
            DCT_DCT,
        ),
        (
            TX_SET_INTER_1,
            &[
                (s1, 1),
                (TileCdfSelector::InterTxTypeOffsetSet1 { ctx: 0 }, 0),
            ][..],
            ADST_DCT,
        ),
        (
            TX_SET_INTER_2,
            &[
                (s2, 0),
                (TileCdfSelector::InterTxTypeIndexSet2 { ctx: 0 }, 3),
            ][..],
            DCT_DCT,
        ),
        (
            TX_SET_INTER_2,
            &[
                (s2, 1),
                (TileCdfSelector::InterTxTypeOffsetSet2 { ctx: 0 }, 0),
            ][..],
            ADST_ADST,
        ),
        (TX_SET_DCT_IDTX, &[(s3, 0)][..], IDTX),
        (TX_SET_DCT_IDTX, &[(s3, 1)][..], DCT_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 0)][..], DCT_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 1)][..], V_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 2)][..], H_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 3)][..], IDTX),
    ] {
        assert_eq!(read_i(set, seq), exp);
    }

    let luma = crate::bitstream::tile_payload::cdf::block_context::reconstruct_y_mode_top_left(
        crate::bitstream::tile_payload::cdf::block_context::ModeIndex::try_new(19).unwrap(),
    )
    .unwrap();
    assert_eq!((luma.y_mode.value(), luma.angle_delta_y), (8, -2));
    assert_eq!(
        md_idx_luma_tx_type(TX_8X16, LumaTransformTypeContext::new(luma.y_mode, -2), 4).unwrap(),
        DCT_FLIPADST
    );
    assert_eq!(
        md_idx_luma_tx_type(
            TX_8X16,
            LumaTransformTypeContext::with_mrl_indices(luma.y_mode, -2, 2, None),
            4
        )
        .unwrap(),
        FLIPADST_DCT
    );
    assert_eq!(
        (TX_TYPE_INV_LONG[1][0][0], TX_TYPE_INV_LONG[1][1][0]),
        (DCT_DCT, DCT_DCT)
    );
    assert!(TX_TYPE_INV_LONG[0][0][0] != DCT_DCT && TX_TYPE_INV_LONG[0][1][0] != DCT_DCT);

    let (lf, t1) = (
        lossless_facts(),
        md_idx_luma_tx_type(TX_8X8, dc_ctx(), 1).unwrap(),
    );
    let meta = |luma_tx_type| TransformToolResidualMetadata {
        luma_tx_type,
        ..Default::default()
    };
    assert_eq!(
        staged_transform_tool_lossless_base_config(
            &facts_base(),
            0,
            0,
            0,
            DCT_DCT,
            false,
            meta(t1)
        )
        .luma_tx_type,
        t1
    );
    for (plane, tx_size, inter, coloc, ltx) in [
        (0, TX_8X4, false, DCT_DCT, IDTX),
        (0, TX_4X4, true, DCT_DCT, IDTX),
        (1, TX_4X4, true, IDTX, DCT_DCT),
    ] {
        let cfg =
            staged_transform_tool_lossless_base_config(&lf, plane, 0, 0, coloc, true, meta(ltx));
        assert_eq!(
            staged_transform_tool_plane_tx_type(
                CoeffOrdinaryTxSizeGeometryConfig { plane, tx_size },
                inter,
                true,
                0,
                cfg
            )
            .unwrap(),
            IDTX
        );
    }
    let tool_f = TileCoeffFrameFacts {
        allow_tcq: true,
        allow_parity_hiding: true,
        ..facts_base()
    };
    for (ltx, ph, tcq) in [
        (ADST_DCT, true, true),
        (IDTX, false, true),
        (V_DCT, true, false),
    ] {
        let cfg =
            staged_transform_tool_lossless_base_config(&tool_f, 0, 0, 0, DCT_DCT, false, meta(ltx));
        assert_eq!((cfg.parity_hiding, cfg.use_tcq), (ph, tcq));
    }
}

#[test]
fn secondary_scan_prefix_fsc_tcq_cctx_qm_and_compact_tails() {
    let packed = std::array::from_fn::<_, 35, _>(|i| (i as i32 * 11 + 28) % 29 - 14);
    let scan = splot_recon::coefficient_scan_slice(32, 32, splot_recon::tx_class(DCT_DCT)).unwrap();
    let pred = [128u8; 1024];
    let rec = |vals: &[i32], scan_order, eob| {
        let blk = LumaCoeffBlock {
            eob,
            intra_ist: Some(IntraIstSyntax {
                sec_tx_type: 1,
                most_probable_stx_set: Some(0),
            }),
            scan_order,
            ..LumaCoeffBlock::empty(DCT_DCT, false)
        }
        .with_span(0..vals.len(), 1024)
        .unwrap();
        let mut out = Vec::new();
        rec_into(
            blk.view(vals),
            &pred,
            &mut out,
            (
                180,
                PlaneId::Y,
                5,
                5,
                false,
                Some(dc_ctx()),
                BitDepth::Eight,
            ),
        )
        .unwrap();
        out
    };
    for qm in [
        None,
        Some(QmFrameLevels {
            levels_gt8: [8; 3],
            levels_le8: [[8; 3]; 16],
        }),
    ] {
        let _qm = FrameQmScope::install(qm);
        for slice in [&packed[..6], &packed] {
            let mut raster = [0; 1024];
            for (&pos, &v) in scan.iter().zip(slice) {
                raster[usize::from(pos)] = v;
            }
            let exp = rec(&raster, false, slice.len() as u16);
            assert_ne!(exp.as_slice(), pred.as_slice());
            assert_eq!(rec(slice, true, slice.len() as u16), exp);
        }
    }

    let q_fsc = [0, 0, 0, 3, 0, 0, 2, 9, 0, 0, 0, 6, 0, 0, 0, 6];
    let p_fsc = [
        38u8, 40, 42, 43, 40, 41, 42, 43, 41, 41, 42, 42, 42, 42, 42, 42,
    ];
    for (tcq, exp) in [
        (
            false,
            [
                38u8, 40, 42, 61, 40, 41, 54, 96, 41, 41, 42, 77, 42, 42, 42, 77,
            ],
        ),
        (
            true,
            [
                38u8, 40, 42, 52, 40, 41, 48, 69, 41, 41, 42, 60, 42, 42, 42, 60,
            ],
        ),
    ] {
        let (blk, mut out) = (
            LumaCoeffBlock {
                use_tcq: tcq,
                ..coeff_block(16, 16, IDTX)
            },
            Vec::new(),
        );
        rec_into(
            blk.view(&q_fsc),
            &p_fsc,
            &mut out,
            (78, PlaneId::Y, 2, 2, true, None, BitDepth::Eight),
        )
        .unwrap();
        assert_eq!(out, exp);
    }

    let q_u = [-2, -1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
    let (u_blk, v_blk) = (
        LumaCoeffBlock {
            cctx_type: Some(5),
            ..coeff_block(7, 16, DCT_ADST)
        },
        LumaCoeffBlock::empty(DCT_DCT, false),
    );
    let u_p = [
        124u8, 125, 125, 126, 126, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127,
    ];
    let v_p = [
        126u8, 126, 126, 127, 126, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127,
    ];
    let (u, v) = reconstruct_general_intra_chroma_cctx_pair_with_predictions(
        u_blk.view(&q_u),
        &u_p,
        v_blk.view(&[]),
        &v_p,
        83,
        2,
        2,
        5,
        false,
        BitDepth::Eight,
    )
    .unwrap();
    assert_eq!(
        u,
        [
            123, 122, 124, 127, 123, 120, 119, 120, 125, 123, 124, 125, 125, 123, 124, 126
        ]
    );
    assert_eq!(
        v,
        [
            127, 127, 127, 127, 128, 131, 131, 131, 128, 129, 129, 128, 128, 129, 129, 128
        ]
    );

    assert!(resolve_block_qm(PlaneId::Y, DCT_DCT, 32, 32, 5, 5).is_none());
    {
        let mut le8 = [[0u8; 3]; 16];
        (le8[0], le8[3]) = ([5, 2, 6], [9, 10, 11]);
        let _s = FrameQmScope::install(Some(QmFrameLevels {
            levels_gt8: [8, 3, 4],
            levels_le8: le8,
        }));
        let y = resolve_block_qm(PlaneId::Y, DCT_DCT, 32, 32, 5, 5).unwrap();
        assert_eq!(
            (y.seg_level, y.plane_is_chroma, y.qm_offset),
            (8, false, QM_OFFSET[tx_size_index(5, 5).unwrap()] as usize)
        );
        let cv = resolve_block_qm(PlaneId::V, DCT_DCT, 8, 8, 3, 3).unwrap();
        assert_eq!((cv.seg_level, cv.plane_is_chroma), (6, true));
        let _seg = FrameQmSegmentScope::install(3);
        assert_eq!(
            resolve_block_qm(PlaneId::Y, DCT_DCT, 8, 8, 3, 3)
                .unwrap()
                .seg_level,
            9
        );
        assert!(resolve_block_qm(PlaneId::Y, IDTX, 32, 32, 5, 5).is_none());
    }
    {
        let _s = FrameQmScope::install(Some(QmFrameLevels {
            levels_gt8: [6; 3],
            levels_le8: [[6; 3]; 16],
        }));
        let mut levels: [Option<FrameUserQmLevel>; NUM_CUSTOM_QMS] = std::array::from_fn(|_| None);
        let mut transforms = std::array::from_fn(|_| std::array::from_fn(|_| None));
        transforms[0][0] = Some(QmUserPlane {
            width: 8,
            height: 8,
            values: Arc::from([16; 64]),
        });
        levels[6] = Some(FrameUserQmLevel { transforms });
        let _u = FrameUserQmScope::install(Some(Arc::new(levels)));
        assert!(
            resolve_block_qm(PlaneId::Y, DCT_DCT, 4, 4, 2, 2)
                .unwrap()
                .user
                .is_some()
        );
        assert!(
            resolve_block_qm(PlaneId::Y, DCT_DCT, 32, 32, 5, 5)
                .unwrap()
                .user
                .is_none()
        );
    }
    {
        let _f = FrameQmScope::install(Some(QmFrameLevels {
            levels_gt8: [NUM_CUSTOM_QMS as u8, 0, 0],
            levels_le8: [[0; 3]; 16],
        }));
        assert!(resolve_block_qm(PlaneId::Y, DCT_DCT, 32, 32, 5, 5).is_none());
    }

    let mut arena = Vec::new();
    for side in [4, 8, 16, 32] {
        let len = side * side;
        for last in [None, Some(0), Some(len / 2), Some(len - 1)] {
            let mut dense = vec![0; len];
            if let Some(i) = last {
                dense[i] = -17;
            }
            let blk = LumaCoeffBlock::empty(DCT_DCT, false).with_coeffs(&mut arena, &dense);
            assert_eq!(blk.quant_range().len(), last.map_or(0, |i| i + 1));
            let view = CoeffBlock::new(&blk, &arena).unwrap();
            let (coded, tail) = dense.split_at(view.quant.len());
            assert_eq!((view.dense_len(), view.quant), (len, coded));
            assert!(tail.iter().all(|&v| v == 0));
        }
    }
    let mut inv = LumaCoeffBlock::empty(DCT_DCT, false);
    (inv.quant_start, inv.quant_len) = (arena.len() as u32, 1);
    assert!(CoeffBlock::new(&inv, &arena).is_err());
    (inv.quant_len, inv.zero_tail) = (0, u16::MAX);
    assert_eq!(
        CoeffBlock::new(&inv, &arena).unwrap().dense_len(),
        usize::from(u16::MAX)
    );

    let deltas = |o: i32| QuantizerDeltas {
        y_dc: o,
        u_dc: 2 * o,
        v_dc: -o,
        u_ac: 3 * o,
        v_ac: -2 * o,
    };
    let exp_q = |p, q, d| {
        (
            dc_quantizer(p, q, d, BitDepth::Eight),
            ac_quantizer(p, q, d, BitDepth::Eight),
        )
    };
    let _outer = FrameQuantizerDeltasScope::install(deltas(5));
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            current_quantizers(plane, 120, BitDepth::Eight),
            exp_q(plane, 120, deltas(5))
        );
        {
            let _inner = FrameQuantizerDeltasScope::install(deltas(-7));
            for q in [120, 0, 255] {
                assert_eq!(
                    current_quantizers(plane, q, BitDepth::Eight),
                    exp_q(plane, q, deltas(-7))
                );
            }
        }
        assert_eq!(
            current_quantizers(plane, 120, BitDepth::Eight),
            exp_q(plane, 120, deltas(5))
        );
    }
}
