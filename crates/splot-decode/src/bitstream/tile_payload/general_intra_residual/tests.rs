// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra transform-block coefficient decode helpers.

use crate::bitstream::tile_payload::{TileCoeffFrameFacts, symbol_decoder};
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::tables::conversion::{MAX_TX_SIZE_RECT, TX_WIDTH_LOG2};

use super::*;
use crate::bitstream::tile_payload::cdf::TileCdfSelector as S;
use GeneralIntraResidualError as E;

const PAYLOAD: [u8; 2] = [0x00, 0x80];
const INTER_TX: usize = TX_8X16;
const INTER_EOB: usize = 10;
const DIS: CdfUpdateMode = CdfUpdateMode::Disabled;

type RecSpec = (
    u32,
    PlaneId,
    u32,
    u32,
    bool,
    Option<LumaTransformTypeContext>,
    BitDepth,
);
type HandoffArgs = (usize, usize, bool, bool, bool, usize, bool);

fn tile_cdfs() -> TileCdfSubset {
    crate::bitstream::tile_payload::FrameCdfSubset::from_defaults().tile_copy()
}

fn encode_syms(seq: &[(S, u8)]) -> Vec<u8> {
    let mut cdfs = tile_cdfs();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(DIS);
    let mut enc = SymbolEncoder::with_config(cfg);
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

fn facts_tools(intra_ist: bool, chroma_dctonly: bool, cctx: bool) -> TileCoeffFrameFacts {
    TileCoeffFrameFacts {
        enable_fsc: false,
        enable_intra_ist: intra_ist,
        enable_inter_ist: false,
        enable_chroma_dctonly: chroma_dctonly,
        enable_cctx: cctx,
        reduced_tx_part_set: false,
        reduced_tx_set: 0,
        lossless_array: [false; MAX_SEGMENTS],
        allow_tcq: false,
        allow_parity_hiding: false,
        base_q_idx: 128,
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

fn invalid_ctx<T>(r: &Result<T, E>) -> Option<&'static str> {
    match r {
        Err(E::InvalidReconstructionState { context }) => Some(*context),
        _ => None,
    }
}

fn rec_into<T: splot_recon::ReconSample>(
    blk: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    (q, plane, lw, lh, fsc, luma, bd): RecSpec,
) -> Result<(), E> {
    reconstruct_general_intra_coeff_block_rect_with_prediction_into(
        blk, pred, out, q, plane, lw, lh, fsc, luma, None, bd,
    )
}

fn rec_y<T: splot_recon::ReconSample>(
    blk: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    q: u32,
    (lw, lh): (u32, u32),
    bd: BitDepth,
) -> Result<(), E> {
    rec_into(blk, pred, out, (q, PlaneId::Y, lw, lh, false, None, bd))
}

fn run_handoff(
    facts: &TileCoeffFrameFacts,
    (plane, tx, inter, lossless, fsc, eob, cctx_ok): HandoffArgs,
    luma: Option<LumaTransformTypeContext>,
    payload: &[u8],
) -> (Result<TransformToolResidualMetadata, E>, u64) {
    let mut cdfs = tile_cdfs();
    let mut syms = symbol_decoder(payload, ByteOffset::new(0), DIS);
    let tx_set = if lossless {
        0
    } else {
        tx_set_for(facts, plane, tx, inter)
    };
    let input = TransformToolResidualInput {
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
    };
    let res = ensure_transform_tool_residual_handoff(&mut cdfs, &mut syms, input);
    (res, syms.symbol_count())
}

fn handoff_ok(
    facts: &TileCoeffFrameFacts,
    args: HandoffArgs,
    luma: Option<LumaTransformTypeContext>,
    payload: &[u8],
) -> (TransformToolResidualMetadata, u64) {
    let (res, n) = run_handoff(facts, args, luma, payload);
    (res.unwrap(), n)
}

#[test]
fn reconstruct_with_prediction_shapes_errors_reuse_and_scratch_isolation() {
    let (mut q16, b16) = (vec![0i32; 16], coeff_block(1, 16, DCT_DCT));
    q16[0] = 1;
    let r = rec_y(
        b16.view(&q16),
        &[128u8; 8],
        &mut Vec::new(),
        64,
        (2, 2),
        BitDepth::Eight,
    );
    assert!(matches!(
        r,
        Err(E::PredictionLength {
            expected: 16,
            actual: 8
        })
    ));

    let mut out16 = vec![u16::MAX; 64];
    let alloc = out16.as_ptr();
    for (lw, lh) in [(2, 3), (2, 2), (3, 3), (2, 3)] {
        let n = 1 << (lw + lh);
        let mut q = vec![0; n];
        q[0] = 1;
        let (blk, pred, mut exp) = (coeff_block(1, n, DCT_DCT), vec![301u16; n], Vec::new());
        out16.fill(u16::MAX);
        for dst in [&mut exp, &mut out16] {
            rec_y(blk.view(&q), &pred, dst, 80, (lw, lh), BitDepth::Ten).unwrap();
        }
        assert_eq!((out16.as_slice(), out16.as_ptr()), (exp.as_slice(), alloc));
        if (lw, lh) == (2, 3) {
            assert_eq!(out16, vec![302; 32]);
        }
    }

    let mut q64 = vec![0; 1024];
    q64[0] = 1;
    let (b64, pred64) = (coeff_block(1, 1024, DCT_DCT), vec![128u8; 4096]);
    let mut out64 = Vec::with_capacity(4096);
    let alloc64 = out64.as_ptr();
    rec_y(
        b64.view(&q64),
        &pred64,
        &mut out64,
        64,
        (6, 6),
        BitDepth::Eight,
    )
    .unwrap();
    assert_eq!((out64.as_ptr(), out64), (alloc64, pred64));

    let (mut q15, b15) = (vec![0; 15], coeff_block(1, 15, DCT_DCT));
    let (mut kept, pred16) = (vec![91u8; 7], vec![128u8; 16]);
    q15[0] = 1;
    let e1 = rec_y(
        b15.view(&q15),
        &pred16,
        &mut kept,
        64,
        (2, 2),
        BitDepth::Eight,
    );
    let e2 = rec_y(
        b15.view(&q15),
        &pred16[..15],
        &mut kept,
        64,
        (2, 2),
        BitDepth::Eight,
    );
    assert!(matches!(
        e1,
        Err(E::QuantLength {
            expected: 16,
            actual: 15
        })
    ));
    assert!(matches!(
        e2,
        Err(E::PredictionLength {
            expected: 16,
            actual: 15
        })
    ));
    assert_eq!(kept, vec![91; 7]);

    let run = |len, entries: &[(usize, i32)], eob, pv, q, plane, l| -> Vec<u16> {
        let mut quant = vec![0i32; len];
        for &(i, val) in entries {
            quant[i] = val;
        }
        let mut out = Vec::new();
        let spec = (q, plane, l, l, false, None, BitDepth::Ten);
        let blk = coeff_block(eob, len, DCT_DCT);
        rec_into(blk.view(&quant), &vec![pv; len], &mut out, spec).unwrap();
        out
    };
    let ra = move || run(16, &[(0, 37), (1, -21), (5, 9)], 6, 301, 80, PlaneId::Y, 2);
    let rb = move || run(64, &[(0, -5), (9, 61)], 10, 144, 96, PlaneId::U, 3);
    let (a1, b1, a2) = (ra(), rb(), ra());
    let (fa, fb) = std::thread::spawn(move || (ra(), rb())).join().unwrap();
    assert_eq!((a1, b1, a2), (fa.clone(), fb, fa));
}

#[test]
fn luma_transform_partitions_geometry_cdfs_and_bounds() {
    use LumaTxPartition as P;
    type Geom = (usize, usize, usize, usize, bool);

    let ctx_cases = [
        (0, 0),
        (1, 1),
        (2, 2),
        (3, 3),
        (TX_64X64, 4),
        (usize::MAX, 0),
        (TX_SIZE_SQR.len(), 0),
    ];
    for (tx, exp) in ctx_cases {
        assert_eq!(txb_skip_tx_size_ctx(tx), exp);
    }
    let parts: Vec<_> = (0..=6).map(P::from_partition_type_symbol).collect();
    assert_eq!(
        parts,
        [
            P::Split,
            P::Horz,
            P::Vert,
            P::Horz4,
            P::Vert4,
            P::Horz5,
            P::Vert5
        ]
    );
    for (i, &max_tx) in MAX_TX_SIZE_RECT.iter().enumerate() {
        let bs = BlockSize::new(i).unwrap();
        let c = LumaTransformPartitionContext::new(bs);
        assert_eq!((c.block_size(), c.max_tx_size()), (bs, max_tx as usize));
    }

    let cases: &[(P, &[Geom])] = &[
        (P::None, &[(64, 32, 16, 16, false)]),
        (
            P::Split,
            &[
                (64, 32, 8, 8, false),
                (72, 32, 8, 8, false),
                (64, 40, 8, 8, false),
                (72, 40, 8, 8, false),
            ],
        ),
        (P::Horz, &[(64, 32, 16, 8, false), (64, 40, 16, 8, false)]),
        (P::Vert, &[(64, 32, 8, 16, false), (72, 32, 8, 16, false)]),
        (
            P::Horz4,
            &[
                (64, 32, 16, 4, false),
                (64, 36, 16, 4, false),
                (64, 40, 16, 4, false),
                (64, 44, 16, 4, false),
            ],
        ),
        (
            P::Vert4,
            &[
                (64, 32, 4, 16, false),
                (68, 32, 4, 16, false),
                (72, 32, 4, 16, false),
                (76, 32, 4, 16, false),
            ],
        ),
        (
            P::Horz5,
            &[
                (64, 32, 8, 4, false),
                (72, 32, 8, 4, true),
                (64, 36, 16, 8, true),
                (64, 44, 8, 4, true),
                (72, 44, 8, 4, true),
            ],
        ),
        (
            P::Vert5,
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
        let actual: Vec<_> = luma_transform_records_for_partition(64, 32, TX_16X16, part)
            .unwrap()
            .map(|r| {
                let (w, h) = tx_size_dimensions(r.tx_size).unwrap();
                (r.x, r.y, w, h, r.middle)
            })
            .collect();
        assert_eq!(actual, exp, "{part:?}");
    }

    let read_p = |seq: &[(S, u8)], bs, can_h, can_v, red| {
        let p = encode_syms(seq);
        let mut syms = symbol_decoder(&p, ByteOffset::new(0), DIS);
        let mut cdfs = tile_cdfs();
        let r =
            read_luma_tx_partition_type(&mut cdfs, &mut syms, bs, false, false, can_h, can_v, red);
        syms.exit_symbol().unwrap();
        r.unwrap()
    };
    let do_p = |g| {
        (
            S::TxDoPartition {
                fsc_mode: 0,
                is_inter: 0,
                txfm_split_group: g,
            },
            1,
        )
    };
    let tpt = |red, sym| {
        (
            S::TxPartitionType {
                fsc_mode: 0,
                is_inter: 0,
                ctx: 0,
                reduced: red,
            },
            sym,
        )
    };
    let t23 = (
        S::Tx2Or3PartitionType {
            fsc_mode: 0,
            is_inter: 0,
            ctx: 0,
        },
        1,
    );
    for red in [false, true] {
        assert_eq!(
            read_p(&[do_p(1), tpt(red, 3)], 3, true, true, red),
            P::Horz4
        );
    }
    assert_eq!(read_p(&[do_p(8), t23], 19, true, false, false), P::Horz4);
    assert_eq!(read_p(&[do_p(8)], 19, true, false, true), P::Horz);

    let mut f = facts_tools(false, false, false);
    f.reduced_tx_set = 3;
    assert_eq!((f.reduced_tx_set, f.reduced_tx_part_set()), (3, false));
    (f.reduced_tx_set, f.reduced_tx_part_set) = (0, true);
    assert_eq!((f.reduced_tx_set, f.reduced_tx_part_set()), (0, true));

    let max_tx = LumaTransformPartitionContext::new(BlockSize::new(3).unwrap()).max_tx_size();
    let (tw, th) = tx_size_dimensions(max_tx).unwrap();
    let can_h = tx_size_from_dimensions(tw, th >> 1).is_some();
    let can_v = tx_size_from_dimensions(tw >> 1, th).is_some();
    for (sym, exp_part, (w, h)) in [
        (3, P::Horz4, (8, 0)),
        (4, P::Vert4, (0, 8)),
        (5, P::Horz5, (4, 0)),
        (6, P::Vert5, (0, 4)),
    ] {
        let part = read_p(&[do_p(1), tpt(false, sym)], 3, can_h, can_v, false);
        assert_eq!(part, exp_part);
        let res = luma_transform_records_for_partition(0, 0, max_tx, part);
        assert!(
            matches!(res, Err(E::InvalidTransformPartitionDimensions { width, height }) if (width, height) == (w, h))
        );
    }

    let split = luma_transform_records_for_partition(64, 32, TX_16X16, P::Split).unwrap();
    let first = split.clone().next().unwrap();
    assert!(!luma_partition_record_fills_block(
        true,
        split.len(),
        first,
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
    let full = LumaTransformPartitionRecord {
        middle: false,
        x: 64,
        y: 32,
        tx_size: TX_16X16,
    };
    assert!(luma_partition_record_fills_block(true, 1, full, 64, 32));
    let vis: Vec<_> = luma_transform_records_for_partition(320, 64, TX_64X64, P::Split)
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
            (S::IntraTxTypeSet1 { tx_size_sqr: sqr }, it),
            (
                S::SecTxType {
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
            S::IntraTxTypeSet1 {
                tx_size_sqr: TX_SIZE_SQR[tx] as usize,
            },
            it,
        )])
    };
    let sec_only = |tx, st, mps| {
        let mut s = vec![(
            S::SecTxType {
                is_inter: 0,
                tx_size_sqr: TX_SIZE_SQR[tx] as usize,
            },
            st,
        )];
        if let Some(m) = mps {
            s.push((S::MostProbableStxSet, m));
        }
        encode_syms(&s)
    };
    let luma_h = |f: &TileCoeffFrameFacts, tx, ll, fsc, eob, ctx, p: &[u8]| {
        handoff_ok(f, (0, tx, false, ll, fsc, eob, true), ctx, p)
    };
    let (lf, ist_f, plain, dc) = (
        lossless_facts(),
        facts_tools(true, false, false),
        facts_tools(false, false, false),
        dc_ctx(),
    );
    let fsc_f = TileCoeffFrameFacts {
        enable_fsc: true,
        ..plain
    };

    let p = set1_sec(TX_8X8, 1, 1, S::MostProbableStxSet, 2);
    let (m, n) = luma_h(&lf, TX_8X8, true, false, 2, Some(dc), &p);
    assert_eq!((m.luma_tx_type, m.intra_ist, n), (DCT_DCT, None, 0));
    assert_eq!(
        luma_h(&lf, TX_8X8, true, true, 2, None, &set1(TX_8X8, 1))
            .0
            .luma_tx_type,
        IDTX
    );
    let (m, _) = handoff_ok(&lf, (1, TX_4X4, false, true, true, 2, true), None, &PAYLOAD);
    assert_eq!(m.luma_tx_type, IDTX);
    let (m, _) = luma_h(&fsc_f, TX_8X8, false, true, 2, None, &PAYLOAD);
    assert_eq!((m.luma_tx_type, m.intra_ist), (IDTX, None));

    for (facts, tx, exp_ctx) in [
        (fsc_f, TX_8X8, "active luma transform context"),
        (ist_f, TX_32X32, "intra IST luma context"),
    ] {
        let (mut cdfs, mut syms) = (
            tile_cdfs(),
            symbol_decoder(&PAYLOAD, ByteOffset::new(0), DIS),
        );
        let (before, sc, cb) = (cdfs.clone(), syms.symbol_count(), syms.consumed_bits());
        let input = TransformToolResidualInput {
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
        };
        let r = ensure_transform_tool_residual_handoff(&mut cdfs, &mut syms, input);
        let got = (
            invalid_ctx(&r),
            syms.symbol_count(),
            syms.consumed_bits(),
            cdfs,
        );
        assert_eq!(got, (Some(exp_ctx), sc, cb, before));
    }

    for eob in [IST_8X8_HEIGHT + 1, 2] {
        let r = run_handoff(
            &ist_f,
            (0, TX_32X32, false, false, false, eob, true),
            Some(dc),
            &PAYLOAD,
        );
        assert!(r.0.is_ok());
    }
    let ist_1_2 = Some(IntraIstSyntax {
        sec_tx_type: 1,
        most_probable_stx_set: Some(2),
    });
    let p = sec_only(TX_32X32, 1, Some(2));
    assert_eq!(
        luma_h(&ist_f, TX_32X32, false, false, 2, Some(dc), &p)
            .0
            .intra_ist,
        ist_1_2
    );

    assert_eq!(md_idx_luma_tx_type(TX_8X8, dc, 0).unwrap(), DCT_DCT);
    let t1 = md_idx_luma_tx_type(TX_8X8, dc, 1).unwrap();
    let t2 = md_idx_luma_tx_type(TX_8X8, dc, 2).unwrap();
    assert!(t1 != DCT_DCT && t2 != DCT_DCT && t2 != ADST_ADST);
    assert_eq!(
        luma_h(&plain, TX_8X8, false, false, 2, Some(dc), &set1(TX_8X8, 1))
            .0
            .luma_tx_type,
        t1
    );
    let (m2, _) = luma_h(&ist_f, TX_8X8, false, false, 2, Some(dc), &set1(TX_8X8, 2));
    assert_eq!((m2.luma_tx_type, m2.intra_ist), (t2, None));
    let (m_red, _) = luma_h(
        &ist_f,
        TX_16X16,
        false,
        false,
        IST_8X8_HEIGHT_RED + 1,
        Some(dc),
        &set1(TX_16X16, 1),
    );
    assert_eq!((m_red.luma_tx_type, m_red.intra_ist), (ADST_ADST, None));
    let p_adst = set1_sec(TX_8X8, 1, 1, S::MostProbableStxSetAdst, 2);
    let (m_adst, _) = luma_h(&ist_f, TX_8X8, false, false, 5, Some(dc), &p_adst);
    assert_eq!(
        (m_adst.luma_tx_type, m_adst.intra_ist),
        (ADST_ADST, ist_1_2)
    );

    let cctx_p = encode_syms(&[(S::CctxType, 1)]);
    let mut lf_cctx = facts_tools(false, false, true);
    lf_cctx.lossless_array[0] = true;
    let (m, n) = handoff_ok(
        &lf_cctx,
        (1, TX_8X8, false, true, false, 2, true),
        None,
        &cctx_p,
    );
    assert_eq!((m.cctx_type, n), (None, 0));

    let cf = facts_tools(false, false, true);
    for (inter, eob) in [(false, 2), (true, 1)] {
        for (ok, exp_c, exp_n) in [(false, None, 0), (true, Some(1), 1)] {
            let (m, n) = handoff_ok(
                &cf,
                (1, TX_32X32, inter, false, false, eob, ok),
                None,
                &cctx_p,
            );
            assert_eq!((m.cctx_type, n), (exp_c, exp_n));
        }
        for ct in [0u8, 1] {
            let p = encode_syms(&[(S::CctxType, ct)]);
            let (m, _) = handoff_ok(&cf, (1, TX_8X8, inter, false, false, eob, true), None, &p);
            assert_eq!(m.cctx_type, Some(usize::from(ct)));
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
        let p = encode_syms(&[(S::LosslessInterTxType, sym)]);
        let (m, n) = handoff_ok(&lf, (0, TX_4X4, true, true, false, 16, true), None, &p);
        assert_eq!((m.luma_tx_type, n), (exp, 1));
    }
    let (m, _) = handoff_ok(&lf, (0, TX_8X8, true, true, false, 16, true), None, &[]);
    assert_eq!(m.luma_tx_type, IDTX);
    let p_ll = encode_syms(&[(S::LosslessInterTxType, 1)]);
    let (m, n) = handoff_ok(&lf, (1, TX_4X4, true, true, false, 16, true), None, &p_ll);
    assert_eq!((m.luma_tx_type, n), (DCT_DCT, 0));
    for (plane, inter) in [(1, false), (2, true)] {
        assert!(
            run_handoff(
                &plain,
                (plane, TX_8X8, inter, false, false, 1, true),
                None,
                &PAYLOAD
            )
            .0
            .is_ok()
        );
    }
}

#[test]
fn tx_type_tables_ist_domains_and_staged_configs() {
    use IntraYMode as Y;
    const MODES: [Y; 13] = [
        Y::Dc,
        Y::Vertical,
        Y::Horizontal,
        Y::D45,
        Y::D135,
        Y::D113,
        Y::D157,
        Y::D203,
        Y::D67,
        Y::Smooth,
        Y::SmoothVertical,
        Y::SmoothHorizontal,
        Y::Paeth,
    ];
    fn check_stx<T, const N: usize>(tx_type: usize, table: &[[T; N]]) {
        for (mode, row) in table.iter().enumerate() {
            for set in 0..row.len() {
                assert!(intra_secondary_transform_kernel(mode, tx_type, set, 8, 8).is_ok());
            }
        }
    }

    for tx in 0..TX_WIDTH.len() {
        let (w, h) = tx_size_dimensions(tx).unwrap();
        for mode in MODES {
            for delta in -3..=3 {
                for mrl in 0..=3 {
                    let ctx = LumaTransformTypeContext::with_mrl_indices(mode, delta, mrl, None);
                    assert!(directional_intra_dir(ctx, (w, h), "test").is_ok());
                }
            }
        }
        assert_eq!(
            most_probable_stx_uses_adst(tx, ADST_ADST).unwrap(),
            w >= 8 && h >= 8
        );
        assert!(!most_probable_stx_uses_adst(tx, DCT_DCT).unwrap());
    }
    check_stx(DCT_DCT, &INV_MOST_PROBABLE_STX_MAPPING);
    check_stx(ADST_ADST, &INV_MOST_PROBABLE_STX_MAPPING_ADST);

    let bad_ist = LumaCoeffBlock {
        intra_ist: Some(IntraIstSyntax {
            sec_tx_type: 1,
            most_probable_stx_set: Some(0),
        }),
        ..coeff_block(2, 16, DCT_DCT)
    };
    let r = reconstruct::resolve_secondary_inverse_transform(
        bad_ist.view(&[0; 16]),
        1,
        2,
        BitDepth::Eight,
        Some(dc_ctx()),
    );
    assert_eq!(invalid_ctx(&r), Some("intra IST transform shape"));

    assert_eq!(inter_tx_type_long_ctx(INTER_TX, INTER_EOB).unwrap(), 0);
    for ((tx, (w, h)), wl) in TX_WIDTH
        .into_iter()
        .zip(TX_HEIGHT)
        .enumerate()
        .zip(TX_WIDTH_LOG2)
    {
        let (w, h) = (w.min(32) as usize, h.min(32) as usize);
        let max_d = w + h - 4;
        for eob in 1..=w * h {
            let d = ((eob - 1) % w) + ((eob - 1) >> wl.min(5));
            let exp_ctx = if d < 2 {
                1
            } else if d > max_d {
                2
            } else {
                0
            };
            assert_eq!(inter_tx_type_long_ctx(tx, eob).unwrap(), exp_ctx);
            assert_eq!(
                inter_ist_can_read_sec_tx(tx, eob).unwrap(),
                w >= 16 && h >= 16 && eob <= ist_eob_limit(tx, DCT_DCT).unwrap()
            );
        }
    }

    let sqr = TX_SIZE_SQR[INTER_TX] as usize;
    let s1 = S::InterTxTypeSet1 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    let s2 = S::InterTxTypeSet2 { ctx: 0 };
    let s3 = S::InterTxTypeSet3 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    let s4 = S::InterTxTypeSet4 {
        ctx: 0,
        tx_size_sqr: sqr,
    };
    for (set, seq, exp) in [
        (
            TX_SET_INTER_1,
            &[(s1, 0), (S::InterTxTypeIndexSet1 { ctx: 0 }, 7)][..],
            DCT_DCT,
        ),
        (
            TX_SET_INTER_1,
            &[(s1, 1), (S::InterTxTypeOffsetSet1 { ctx: 0 }, 0)],
            ADST_DCT,
        ),
        (
            TX_SET_INTER_2,
            &[(s2, 0), (S::InterTxTypeIndexSet2 { ctx: 0 }, 3)],
            DCT_DCT,
        ),
        (
            TX_SET_INTER_2,
            &[(s2, 1), (S::InterTxTypeOffsetSet2 { ctx: 0 }, 0)],
            ADST_ADST,
        ),
        (TX_SET_DCT_IDTX, &[(s3, 0)], IDTX),
        (TX_SET_DCT_IDTX, &[(s3, 1)], DCT_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 0)], DCT_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 1)], V_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 2)], H_DCT),
        (TX_SET_DCT_IDTX_IDDCT, &[(s4, 3)], IDTX),
    ] {
        let p = encode_syms(seq);
        let mut syms = symbol_decoder(&p, ByteOffset::new(0), DIS);
        let got =
            read_active_inter_transform_type(&mut tile_cdfs(), &mut syms, INTER_TX, set, INTER_EOB);
        assert_eq!(got.unwrap(), exp);
    }

    let bc_mode =
        crate::bitstream::tile_payload::cdf::block_context::ModeIndex::try_new(19).unwrap();
    let luma =
        crate::bitstream::tile_payload::cdf::block_context::reconstruct_y_mode_top_left(bc_mode)
            .unwrap();
    assert_eq!((luma.y_mode.value(), luma.angle_delta_y), (8, -2));
    let ctx_m2 = LumaTransformTypeContext::new(luma.y_mode, -2);
    let ctx_mrl = LumaTransformTypeContext::with_mrl_indices(luma.y_mode, -2, 2, None);
    assert_eq!(
        md_idx_luma_tx_type(TX_8X16, ctx_m2, 4).unwrap(),
        DCT_FLIPADST
    );
    assert_eq!(
        md_idx_luma_tx_type(TX_8X16, ctx_mrl, 4).unwrap(),
        FLIPADST_DCT
    );
    assert_eq!(
        (TX_TYPE_INV_LONG[1][0][0], TX_TYPE_INV_LONG[1][1][0]),
        (DCT_DCT, DCT_DCT)
    );
    assert!(TX_TYPE_INV_LONG[0][0][0] != DCT_DCT && TX_TYPE_INV_LONG[0][1][0] != DCT_DCT);

    let (lf, base) = (lossless_facts(), facts_tools(false, false, false));
    let t1 = md_idx_luma_tx_type(TX_8X8, dc_ctx(), 1).unwrap();
    let meta = |luma_tx_type| TransformToolResidualMetadata {
        luma_tx_type,
        ..Default::default()
    };
    let base_cfg = |f: &TileCoeffFrameFacts, p, coloc, ll, ltx| {
        staged_transform_tool_lossless_base_config(f, p, 0, 0, coloc, ll, meta(ltx))
    };
    assert_eq!(base_cfg(&base, 0, DCT_DCT, false, t1).luma_tx_type, t1);
    for (plane, tx_size, inter, coloc, ltx) in [
        (0, TX_8X4, false, DCT_DCT, IDTX),
        (0, TX_4X4, true, DCT_DCT, IDTX),
        (1, TX_4X4, true, IDTX, DCT_DCT),
    ] {
        let cfg = base_cfg(&lf, plane, coloc, true, ltx);
        let geom = CoeffOrdinaryTxSizeGeometryConfig { plane, tx_size };
        assert_eq!(
            staged_transform_tool_plane_tx_type(geom, inter, true, 0, cfg).unwrap(),
            IDTX
        );
    }
    let tool_f = TileCoeffFrameFacts {
        allow_tcq: true,
        allow_parity_hiding: true,
        ..base
    };
    for (ltx, ph, tcq) in [
        (ADST_DCT, true, true),
        (IDTX, false, true),
        (V_DCT, true, false),
    ] {
        let cfg = base_cfg(&tool_f, 0, DCT_DCT, false, ltx);
        assert_eq!((cfg.parity_hiding, cfg.use_tcq), (ph, tcq));
    }
}

#[test]
fn secondary_scan_prefix_fsc_tcq_cctx_qm_and_compact_tails() {
    let packed = std::array::from_fn::<_, 35, _>(|i| (i as i32 * 11 + 28) % 29 - 14);
    let scan = splot_recon::coefficient_scan_slice(32, 32, splot_recon::tx_class(DCT_DCT)).unwrap();
    let pred = [128u8; 1024];
    let rec = |vals: &[i32], scan_order, eob| {
        let ist = Some(IntraIstSyntax {
            sec_tx_type: 1,
            most_probable_stx_set: Some(0),
        });
        let base = LumaCoeffBlock::empty(DCT_DCT, false);
        let blk = LumaCoeffBlock {
            eob,
            intra_ist: ist,
            scan_order,
            ..base
        }
        .with_span(0..vals.len(), 1024)
        .unwrap();
        let mut out = Vec::new();
        let spec = (
            180,
            PlaneId::Y,
            5,
            5,
            false,
            Some(dc_ctx()),
            BitDepth::Eight,
        );
        rec_into(blk.view(vals), &pred, &mut out, spec).unwrap();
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
        let blk = LumaCoeffBlock {
            use_tcq: tcq,
            ..coeff_block(16, 16, IDTX)
        };
        let mut out = Vec::new();
        let spec = (78, PlaneId::Y, 2, 2, true, None, BitDepth::Eight);
        rec_into(blk.view(&q_fsc), &p_fsc, &mut out, spec).unwrap();
        assert_eq!(out, exp);
    }

    let q_u = [-2, -1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
    let u_blk = LumaCoeffBlock {
        cctx_type: Some(5),
        ..coeff_block(7, 16, DCT_ADST)
    };
    let v_blk = LumaCoeffBlock::empty(DCT_DCT, false);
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

    let qm_y = |tx, n, l| resolve_block_qm(PlaneId::Y, tx, n, n, l, l);
    assert!(qm_y(DCT_DCT, 32, 5).is_none());
    {
        let mut le8 = [[0u8; 3]; 16];
        (le8[0], le8[3]) = ([5, 2, 6], [9, 10, 11]);
        let _s = FrameQmScope::install(Some(QmFrameLevels {
            levels_gt8: [8, 3, 4],
            levels_le8: le8,
        }));
        let y = qm_y(DCT_DCT, 32, 5).unwrap();
        let off = QM_OFFSET[tx_size_index(5, 5).unwrap()] as usize;
        assert_eq!(
            (y.seg_level, y.plane_is_chroma, y.qm_offset),
            (8, false, off)
        );
        let cv = resolve_block_qm(PlaneId::V, DCT_DCT, 8, 8, 3, 3).unwrap();
        assert_eq!((cv.seg_level, cv.plane_is_chroma), (6, true));
        let _seg = FrameQmSegmentScope::install(3);
        assert_eq!(qm_y(DCT_DCT, 8, 3).unwrap().seg_level, 9);
        assert!(qm_y(IDTX, 32, 5).is_none());
    }
    {
        let qm = QmFrameLevels {
            levels_gt8: [6; 3],
            levels_le8: [[6; 3]; 16],
        };
        let _s = FrameQmScope::install(Some(qm));
        let mut levels: [Option<FrameUserQmLevel>; NUM_CUSTOM_QMS] = std::array::from_fn(|_| None);
        let mut transforms = std::array::from_fn(|_| std::array::from_fn(|_| None));
        transforms[0][0] = Some(QmUserPlane {
            width: 8,
            height: 8,
            values: Arc::from([16; 64]),
        });
        levels[6] = Some(FrameUserQmLevel { transforms });
        let _u = FrameUserQmScope::install(Some(Arc::new(levels)));
        assert!(qm_y(DCT_DCT, 4, 2).unwrap().user.is_some());
        assert!(qm_y(DCT_DCT, 32, 5).unwrap().user.is_none());
    }
    {
        let qm = QmFrameLevels {
            levels_gt8: [NUM_CUSTOM_QMS as u8, 0, 0],
            levels_le8: [[0; 3]; 16],
        };
        let _f = FrameQmScope::install(Some(qm));
        assert!(qm_y(DCT_DCT, 32, 5).is_none());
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
