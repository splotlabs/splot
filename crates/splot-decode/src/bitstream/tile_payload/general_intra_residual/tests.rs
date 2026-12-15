// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for general intra transform-block coefficient decode helpers.

use crate::bitstream::tile_payload::cdf::TileCdfSelector as S;
use crate::bitstream::tile_payload::cdf::block_context::{ModeIndex, reconstruct_y_mode_top_left};
use crate::bitstream::tile_payload::{TileCoeffFrameFacts, symbol_decoder};
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::tables::conversion::{MAX_TX_SIZE_RECT, TX_WIDTH_LOG2};

use super::*;
use GeneralIntraResidualError as E;

const PAYLOAD: [u8; 2] = [0x00, 0x80];
const DIS: CdfUpdateMode = CdfUpdateMode::Disabled;
const BD8: BitDepth = BitDepth::Eight;
const BD10: BitDepth = BitDepth::Ten;

type Ltc = Option<LumaTransformTypeContext>;
type RecSpec = (u32, PlaneId, u32, u32, bool, Ltc, BitDepth);
type HandoffArgs = (usize, usize, bool, bool, bool, usize, bool);

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => {{ $(assert_eq!($a, $b);)* }}; }
macro_rules! ok { ($($c:expr);* $(;)?) => {{ $(assert!($c);)* }}; }
macro_rules! encs { ($($s:expr => $v:expr);* $(;)?) => { enc(&[$(($s, $v)),*]) }; }

fn tile_cdfs() -> TileCdfSubset {
    crate::bitstream::tile_payload::FrameCdfSubset::from_defaults().tile_copy()
}
fn enc(seq: &[(S, u8)]) -> Vec<u8> {
    let mut cdfs = tile_cdfs();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(DIS);
    let mut e = SymbolEncoder::with_config(cfg);
    for &(sel, val) in seq {
        cdfs.with_row_mut(sel, |r| e.write_symbol_u16(r, Symbol::new(val)).unwrap())
            .unwrap();
    }
    e.finish().unwrap().into_bytes()
}
fn cblk(eob: u16, len: usize, tx: usize) -> LumaCoeffBlock {
    let mut b = LumaCoeffBlock::empty(tx, false);
    (b.eob, b.quant_len) = (eob, len as u16);
    b
}
fn dc_ctx() -> LumaTransformTypeContext {
    LumaTransformTypeContext::new(IntraYMode::Dc, 0)
}
fn facts_t(intra_ist: bool, cctx: bool, lossless: bool) -> TileCoeffFrameFacts {
    let mut lossless_array = [false; MAX_SEGMENTS];
    lossless_array[0] = lossless;
    TileCoeffFrameFacts {
        enable_fsc: false,
        enable_intra_ist: intra_ist,
        enable_inter_ist: false,
        enable_chroma_dctonly: false,
        enable_cctx: cctx,
        reduced_tx_part_set: false,
        reduced_tx_set: 0,
        lossless_array,
        allow_tcq: false,
        allow_parity_hiding: false,
        base_q_idx: 128,
    }
}
fn tx_set_for(f: &TileCoeffFrameFacts, p: usize, tx: usize, inter: bool) -> usize {
    transform_set_from_flags(f.reduced_tx_set, f.enable_chroma_dctonly, p, tx, inter).unwrap_or(0)
}
fn inv_ctx<T>(r: &Result<T, E>) -> Option<&'static str> {
    match r {
        Err(E::InvalidReconstructionState { context }) => Some(*context),
        _ => None,
    }
}
fn rec_into<T: splot_recon::ReconSample>(
    blk: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    (q, pl, lw, lh, fsc, luma, bd): RecSpec,
) -> Result<(), E> {
    reconstruct_general_intra_coeff_block_rect_with_prediction_into(
        blk, pred, out, q, pl, lw, lh, fsc, luma, None, bd,
    )
}
fn rec_y8(q: &[i32], pred: &[u8], out: &mut Vec<u8>, l: u32) -> Result<(), E> {
    let sp = (64, PlaneId::Y, l, l, false, None, BD8);
    rec_into(cblk(1, q.len(), DCT_DCT).view(q), pred, out, sp)
}
fn h_in(f: &TileCoeffFrameFacts, a: HandoffArgs, luma: Ltc) -> TransformToolResidualInput<'_> {
    let (plane, tx_size, is_inter, lossless, fsc_mode, eob, cctx_allowed) = a;
    let tx_set = if lossless {
        0
    } else {
        tx_set_for(f, plane, tx_size, is_inter)
    };
    TransformToolResidualInput {
        frame_facts: f,
        plane,
        tx_size,
        tx_set,
        is_inter,
        lossless,
        fsc_mode,
        eob,
        cctx_allowed,
        luma_transform_type_context: luma,
    }
}
fn run_h(
    f: &TileCoeffFrameFacts,
    a: HandoffArgs,
    luma: Ltc,
    pay: &[u8],
) -> (Result<TransformToolResidualMetadata, E>, u64) {
    let (mut cdfs, mut syms) = (tile_cdfs(), symbol_decoder(pay, ByteOffset::new(0), DIS));
    let res = ensure_transform_tool_residual_handoff(&mut cdfs, &mut syms, h_in(f, a, luma));
    (res, syms.symbol_count())
}
fn h_ok(
    facts: &TileCoeffFrameFacts,
    args: HandoffArgs,
    luma: Ltc,
    pay: &[u8],
) -> (TransformToolResidualMetadata, u64) {
    let (res, cnt) = run_h(facts, args, luma, pay);
    (res.unwrap(), cnt)
}

#[test]
fn reconstruct_with_prediction_shapes_errors_reuse_and_scratch_isolation() {
    let mut q16 = [0i32; 16];
    q16[0] = 1;
    let r = rec_y8(&q16, &[128u8; 8], &mut Vec::new(), 2);
    ok! { matches!(r, Err(E::PredictionLength { expected: 16, actual: 8 })); }
    let mut out16 = vec![u16::MAX; 64];
    let alloc = out16.as_ptr();
    for (lw, lh) in [(2, 3), (2, 2), (3, 3), (2, 3)] {
        let n = 1 << (lw + lh);
        let (mut q, pred, mut exp) = (vec![0; n], vec![301u16; n], Vec::new());
        q[0] = 1;
        out16.fill(u16::MAX);
        let (blk, sp) = (
            cblk(1, n, DCT_DCT),
            (80, PlaneId::Y, lw, lh, false, None, BD10),
        );
        for dst in [&mut exp, &mut out16] {
            rec_into(blk.view(&q), &pred, dst, sp).unwrap();
        }
        eqs! { (out16.as_slice(), out16.as_ptr()) => (exp.as_slice(), alloc); }
        if (lw, lh) == (2, 3) {
            assert_eq!(out16, vec![302; 32]);
        }
    }
    let (mut q64, pred64) = (vec![0; 1024], vec![128u8; 4096]);
    q64[0] = 1;
    let mut out64 = Vec::with_capacity(4096);
    let alloc64 = out64.as_ptr();
    rec_y8(&q64, &pred64, &mut out64, 6).unwrap();
    eqs! { (out64.as_ptr(), out64) => (alloc64, pred64); }
    let (mut q15, mut kept, pred16) = ([0; 15], vec![91u8; 7], [128u8; 16]);
    q15[0] = 1;
    let e1 = rec_y8(&q15, &pred16, &mut kept, 2);
    let e2 = rec_y8(&q15, &pred16[..15], &mut kept, 2);
    ok! {
        matches!(e1, Err(E::QuantLength { expected: 16, actual: 15 }));
        matches!(e2, Err(E::PredictionLength { expected: 16, actual: 15 })); kept == [91; 7];
    }
    let run = |len, ents: &[(usize, i32)], eob, pv, q, pl, l| -> Vec<u16> {
        let (mut qv, mut out) = (vec![0i32; len], Vec::new());
        for &(i, v) in ents {
            qv[i] = v;
        }
        let sp = (q, pl, l, l, false, None, BD10);
        rec_into(
            cblk(eob, len, DCT_DCT).view(&qv),
            &vec![pv; len],
            &mut out,
            sp,
        )
        .unwrap();
        out
    };
    let ra = move || run(16, &[(0, 37), (1, -21), (5, 9)], 6, 301, 80, PlaneId::Y, 2);
    let rb = move || run(64, &[(0, -5), (9, 61)], 10, 144, 96, PlaneId::U, 3);
    let (a1, b1, a2) = (ra(), rb(), ra());
    let (fa, fb) = std::thread::spawn(move || (ra(), rb())).join().unwrap();
    eqs! { (a1, b1, a2) => (fa.clone(), fb, fa); }
}

#[test]
fn luma_transform_partitions_geometry_cdfs_and_bounds() {
    use LumaTxPartition as P;
    type Geom = (usize, usize, usize, usize, bool);
    #[rustfmt::skip]
    const CASES: &[(P, &[Geom])] = &[
        (P::None, &[(64, 32, 16, 16, false)]),
        (P::Split, &[(64, 32, 8, 8, false), (72, 32, 8, 8, false), (64, 40, 8, 8, false), (72, 40, 8, 8, false)]),
        (P::Horz, &[(64, 32, 16, 8, false), (64, 40, 16, 8, false)]),
        (P::Vert, &[(64, 32, 8, 16, false), (72, 32, 8, 16, false)]),
        (P::Horz4, &[(64, 32, 16, 4, false), (64, 36, 16, 4, false), (64, 40, 16, 4, false), (64, 44, 16, 4, false)]),
        (P::Vert4, &[(64, 32, 4, 16, false), (68, 32, 4, 16, false), (72, 32, 4, 16, false), (76, 32, 4, 16, false)]),
        (P::Horz5, &[(64, 32, 8, 4, false), (72, 32, 8, 4, true), (64, 36, 16, 8, true), (64, 44, 8, 4, true), (72, 44, 8, 4, true)]),
        (P::Vert5, &[(64, 32, 4, 8, false), (64, 40, 4, 8, true), (68, 32, 8, 16, true), (76, 32, 4, 8, true), (76, 40, 4, 8, true)]),
    ];
    #[rustfmt::skip]
    const SKIP_CASES: [(usize, usize); 7] = [
        (0, 0), (1, 1), (2, 2), (3, 3), (TX_64X64, 4), (usize::MAX, 0), (TX_SIZE_SQR.len(), 0),
    ];
    #[rustfmt::skip]
    const BAD_PARTS: [(u8, P, (usize, usize)); 4] = [
        (3, P::Horz4, (8, 0)), (4, P::Vert4, (0, 8)), (5, P::Horz5, (4, 0)), (6, P::Vert5, (0, 4)),
    ];
    for (tx, e) in SKIP_CASES {
        assert_eq!(txb_skip_tx_size_ctx(tx), e);
    }
    let parts: Vec<_> = (0..=6).map(P::from_partition_type_symbol).collect();
    eqs! { parts => [P::Split, P::Horz, P::Vert, P::Horz4, P::Vert4, P::Horz5, P::Vert5]; }
    for (i, &max_tx) in MAX_TX_SIZE_RECT.iter().enumerate() {
        let bs = BlockSize::new(i).unwrap();
        let c = LumaTransformPartitionContext::new(bs);
        eqs! { (c.block_size(), c.max_tx_size()) => (bs, max_tx as usize); }
    }
    for &(part, exp) in CASES {
        let it = luma_transform_records_for_partition(64, 32, TX_16X16, part).unwrap();
        let got: Vec<_> = it
            .map(|r| {
                let (w, h) = tx_size_dimensions(r.tx_size).unwrap();
                (r.x, r.y, w, h, r.middle)
            })
            .collect();
        assert_eq!(got, exp, "{part:?}");
    }
    let read_p = |p: &[u8], bs, ch, cv, red| {
        let mut syms = symbol_decoder(p, ByteOffset::new(0), DIS);
        let r =
            read_luma_tx_partition_type(&mut tile_cdfs(), &mut syms, bs, false, false, ch, cv, red);
        syms.exit_symbol().unwrap();
        r.unwrap()
    };
    for red in [false, true] {
        let p = encs! { S::TxDoPartition { fsc_mode: 0, is_inter: 0, txfm_split_group: 1 } => 1; S::TxPartitionType { fsc_mode: 0, is_inter: 0, ctx: 0, reduced: red } => 3 };
        eqs! { read_p(&p, 3, true, true, red) => P::Horz4; }
    }
    let p_23 = encs! { S::TxDoPartition { fsc_mode: 0, is_inter: 0, txfm_split_group: 8 } => 1; S::Tx2Or3PartitionType { fsc_mode: 0, is_inter: 0, ctx: 0 } => 1 };
    let p_8 = encs! { S::TxDoPartition { fsc_mode: 0, is_inter: 0, txfm_split_group: 8 } => 1 };
    eqs! { read_p(&p_23, 19, true, false, false) => P::Horz4; read_p(&p_8, 19, true, false, true) => P::Horz; }
    let mut f = facts_t(false, false, false);
    f.reduced_tx_set = 3;
    eqs! { (f.reduced_tx_set, f.reduced_tx_part_set()) => (3, false); }
    (f.reduced_tx_set, f.reduced_tx_part_set) = (0, true);
    eqs! { (f.reduced_tx_set, f.reduced_tx_part_set()) => (0, true); }
    let max_tx = LumaTransformPartitionContext::new(BlockSize::new(3).unwrap()).max_tx_size();
    let (tw, th) = tx_size_dimensions(max_tx).unwrap();
    let ch = tx_size_from_dimensions(tw, th >> 1).is_some();
    let cv = tx_size_from_dimensions(tw >> 1, th).is_some();
    for (s, ep, wh) in BAD_PARTS {
        let p = encs! { S::TxDoPartition { fsc_mode: 0, is_inter: 0, txfm_split_group: 1 } => 1; S::TxPartitionType { fsc_mode: 0, is_inter: 0, ctx: 0, reduced: false } => s };
        let part = read_p(&p, 3, ch, cv, false);
        assert_eq!(part, ep);
        let r = luma_transform_records_for_partition(0, 0, max_tx, part);
        ok! { matches!(r, Err(E::InvalidTransformPartitionDimensions { width, height }) if (width, height) == wh); }
    }
    let split = luma_transform_records_for_partition(64, 32, TX_16X16, P::Split).unwrap();
    let full = LumaTransformPartitionRecord {
        middle: false,
        x: 64,
        y: 32,
        tx_size: TX_16X16,
    };
    ok! {
        !luma_partition_record_fills_block(true, split.len(), split.clone().next().unwrap(), 64, 32);
        luma_partition_record_fills_block(true, 1, full, 64, 32);
    }
    eqs! { (txb_skip_ctx_luma(0, 0, false, false), txb_skip_ctx_luma(0, 0, true, false)) => (1, 0); }
    let it = luma_transform_records_for_partition(320, 64, TX_64X64, P::Split).unwrap();
    let vis: Vec<_> = it
        .filter(|r| luma_transform_record_starts_in_frame(r, 352, 288))
        .map(|r| (r.x, r.y))
        .collect();
    assert_eq!(vis, [(320, 64), (320, 96)]);
}

#[test]
fn transform_tool_handoff_lossless_fsc_ist_and_cctx_rules() {
    #[rustfmt::skip]
    const GEOM: [(bool, usize, usize, bool); 7] = [
        (true, 64, 64, true), (false, 16, 64, true), (false, 64, 16, true), (false, 16, 16, true),
        (false, 32, 32, false), (false, 32, 64, false), (false, 64, 64, false),
    ];
    let sqr = |tx: usize| TX_SIZE_SQR[tx] as usize;
    let lh = |f: &TileCoeffFrameFacts, tx, ll, fsc, eob, ctx, p: &[u8]| {
        h_ok(f, (0, tx, false, ll, fsc, eob, true), ctx, p)
    };
    let (lf, ist_f) = (facts_t(true, false, true), facts_t(true, false, false));
    let (plain, dc) = (facts_t(false, false, false), dc_ctx());
    let mut fsc_f = plain;
    fsc_f.enable_fsc = true;
    let p_s1 = encs! { S::IntraTxTypeSet1 { tx_size_sqr: sqr(TX_8X8) } => 1; S::SecTxType { is_inter: 0, tx_size_sqr: sqr(TX_8X8) } => 1; S::MostProbableStxSet => 2 };
    let (m, n) = lh(&lf, TX_8X8, true, false, 2, Some(dc), &p_s1);
    let (mf, _) = lh(&fsc_f, TX_8X8, false, true, 2, None, &PAYLOAD);
    let p_81 = encs! { S::IntraTxTypeSet1 { tx_size_sqr: sqr(TX_8X8) } => 1 };
    eqs! {
        (m.luma_tx_type, m.intra_ist, n) => (DCT_DCT, None, 0);
        lh(&lf, TX_8X8, true, true, 2, None, &p_81).0.luma_tx_type => IDTX;
        h_ok(&lf, (1, TX_4X4, false, true, true, 2, true), None, &PAYLOAD).0.luma_tx_type => IDTX;
        (mf.luma_tx_type, mf.intra_ist) => (IDTX, None);
    }
    for (f, tx, ec) in [
        (fsc_f, TX_8X8, "active luma transform context"),
        (ist_f, TX_32X32, "intra IST luma context"),
    ] {
        let (mut cdfs, mut syms) = (
            tile_cdfs(),
            symbol_decoder(&PAYLOAD, ByteOffset::new(0), DIS),
        );
        let (before, sc, cb) = (cdfs.clone(), syms.symbol_count(), syms.consumed_bits());
        let inp = h_in(&f, (0, tx, false, false, false, 2, true), None);
        let r = ensure_transform_tool_residual_handoff(&mut cdfs, &mut syms, inp);
        eqs! { (inv_ctx(&r), syms.symbol_count(), syms.consumed_bits(), cdfs) => (Some(ec), sc, cb, before); }
    }
    let lhi = |tx, eob, pay: &[u8]| {
        h_ok(
            &ist_f,
            (0, tx, false, false, false, eob, true),
            Some(dc),
            pay,
        )
        .0
    };
    for eob in [IST_8X8_HEIGHT + 1, 2] {
        let a = (0, TX_32X32, false, false, false, eob, true);
        assert!(run_h(&ist_f, a, Some(dc), &PAYLOAD).0.is_ok());
    }
    let ist12 = Some(IntraIstSyntax {
        sec_tx_type: 1,
        most_probable_stx_set: Some(2),
    });
    let p_sec = encs! { S::SecTxType { is_inter: 0, tx_size_sqr: sqr(TX_32X32) } => 1; S::MostProbableStxSet => 2 };
    eqs! { lhi(TX_32X32, 2, &p_sec).intra_ist => ist12; }
    let t1 = md_idx_luma_tx_type(TX_8X8, dc, 1).unwrap();
    let t2 = md_idx_luma_tx_type(TX_8X8, dc, 2).unwrap();
    ok! { md_idx_luma_tx_type(TX_8X8, dc, 0).unwrap() == DCT_DCT && t1 != DCT_DCT && t2 != DCT_DCT && t2 != ADST_ADST; }
    let m2 = lhi(
        TX_8X8,
        2,
        &encs! { S::IntraTxTypeSet1 { tx_size_sqr: sqr(TX_8X8) } => 2 },
    );
    let mr = lhi(
        TX_16X16,
        IST_8X8_HEIGHT_RED + 1,
        &encs! { S::IntraTxTypeSet1 { tx_size_sqr: sqr(TX_16X16) } => 1 },
    );
    let p_adst = encs! { S::IntraTxTypeSet1 { tx_size_sqr: sqr(TX_8X8) } => 1; S::SecTxType { is_inter: 0, tx_size_sqr: sqr(TX_8X8) } => 1; S::MostProbableStxSetAdst => 2 };
    let ma = lhi(TX_8X8, 5, &p_adst);
    eqs! {
        lh(&plain, TX_8X8, false, false, 2, Some(dc), &p_81).0.luma_tx_type => t1;
        (m2.luma_tx_type, m2.intra_ist) => (t2, None); (mr.luma_tx_type, mr.intra_ist) => (ADST_ADST, None);
        (ma.luma_tx_type, ma.intra_ist) => (ADST_ADST, ist12);
    }
    let cp = encs! { S::CctxType => 1 };
    let (lf_c, cf) = (facts_t(false, true, true), facts_t(false, true, false));
    let (mc, nc) = h_ok(&lf_c, (1, TX_8X8, false, true, false, 2, true), None, &cp);
    eqs! { (mc.cctx_type, nc) => (None, 0); }
    for (inter, eob) in [(false, 2), (true, 1)] {
        for (cok, ec, en) in [(false, None, 0), (true, Some(1), 1)] {
            let (m, n) = h_ok(&cf, (1, TX_32X32, inter, false, false, eob, cok), None, &cp);
            eqs! { (m.cctx_type, n) => (ec, en); }
        }
        for ct in [0u8, 1] {
            let p = encs! { S::CctxType => ct };
            let (m, _) = h_ok(&cf, (1, TX_8X8, inter, false, false, eob, true), None, &p);
            assert_eq!(m.cctx_type, Some(usize::from(ct)));
        }
    }
    for (inter, w, h, exp) in GEOM {
        assert_eq!(is_cctx_geometry_allowed(inter, w, h), exp);
    }
    for (sym, exp) in [(0u8, DCT_DCT), (1, IDTX)] {
        let p = encs! { S::LosslessInterTxType => sym };
        let (m, n) = h_ok(&lf, (0, TX_4X4, true, true, false, 16, true), None, &p);
        eqs! { (m.luma_tx_type, n) => (exp, 1); }
    }
    let (ml0, _) = h_ok(&lf, (0, TX_8X8, true, true, false, 16, true), None, &[]);
    let p_ll = encs! { S::LosslessInterTxType => 1 };
    let (ml1, nl1) = h_ok(&lf, (1, TX_4X4, true, true, false, 16, true), None, &p_ll);
    eqs! { ml0.luma_tx_type => IDTX; (ml1.luma_tx_type, nl1) => (DCT_DCT, 0); }
    for (pl, inter) in [(1, false), (2, true)] {
        assert!(
            run_h(
                &plain,
                (pl, TX_8X8, inter, false, false, 1, true),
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
    #[rustfmt::skip]
    const MODES: [Y; 13] = [
        Y::Dc, Y::Vertical, Y::Horizontal, Y::D45, Y::D135, Y::D113, Y::D157, Y::D203, Y::D67,
        Y::Smooth, Y::SmoothVertical, Y::SmoothHorizontal, Y::Paeth,
    ];
    #[rustfmt::skip]
    const LL_CASES: [(usize, usize, bool, usize, usize); 3] = [
        (0, TX_8X4, false, DCT_DCT, IDTX), (0, TX_4X4, true, DCT_DCT, IDTX),
        (1, TX_4X4, true, IDTX, DCT_DCT),
    ];
    #[rustfmt::skip]
    const TOOL_CASES: [(usize, bool, bool); 3] = [
        (ADST_DCT, true, true), (IDTX, false, true), (V_DCT, true, false),
    ];
    fn check_stx<T, const N: usize>(tt: usize, tbl: &[[T; N]]) {
        for (m, row) in tbl.iter().enumerate() {
            for s in 0..row.len() {
                assert!(intra_secondary_transform_kernel(m, tt, s, 8, 8).is_ok());
            }
        }
    }
    for tx in 0..TX_WIDTH.len() {
        let (wd, ht) = tx_size_dimensions(tx).unwrap();
        for mode in MODES {
            for delta in -3..=3 {
                for mrl in 0..=3 {
                    let ctx = LumaTransformTypeContext::with_mrl_indices(mode, delta, mrl, None);
                    assert!(directional_intra_dir(ctx, (wd, ht), "test").is_ok());
                }
            }
        }
        eqs! { most_probable_stx_uses_adst(tx, ADST_ADST).unwrap() => wd >= 8 && ht >= 8; }
        ok! { !most_probable_stx_uses_adst(tx, DCT_DCT).unwrap(); }
    }
    check_stx(DCT_DCT, &INV_MOST_PROBABLE_STX_MAPPING);
    check_stx(ADST_ADST, &INV_MOST_PROBABLE_STX_MAPPING_ADST);
    let mut bad_ist = cblk(2, 16, DCT_DCT);
    bad_ist.intra_ist = Some(IntraIstSyntax {
        sec_tx_type: 1,
        most_probable_stx_set: Some(0),
    });
    let r = reconstruct::resolve_secondary_inverse_transform(
        bad_ist.view(&[0; 16]),
        1,
        2,
        BD8,
        Some(dc_ctx()),
    );
    eqs! { inv_ctx(&r) => Some("intra IST transform shape"); inter_tx_type_long_ctx(TX_8X16, 10).unwrap() => 0; }
    for tx in 0..TX_WIDTH.len() {
        let (w, h) = tx_size_dimensions(tx).unwrap();
        let (w, h, wl) = (w.min(32), h.min(32), TX_WIDTH_LOG2[tx].min(5));
        for eob in 1..=w * h {
            let d = ((eob - 1) % w) + ((eob - 1) >> wl);
            let ec = match d {
                ..2 => 1,
                _ if d > w + h - 4 => 2,
                _ => 0,
            };
            eqs! {
                inter_tx_type_long_ctx(tx, eob).unwrap() => ec;
                inter_ist_can_read_sec_tx(tx, eob).unwrap() => w >= 16 && h >= 16 && eob <= ist_eob_limit(tx, DCT_DCT).unwrap();
            }
        }
    }
    let sq = TX_SIZE_SQR[TX_8X16] as usize;
    let itx = |set, p: &[u8]| {
        let mut syms = symbol_decoder(p, ByteOffset::new(0), DIS);
        read_active_inter_transform_type(&mut tile_cdfs(), &mut syms, TX_8X16, set, 10).unwrap()
    };
    eqs! {
        itx(TX_SET_INTER_1, &encs! { S::InterTxTypeSet1 { ctx: 0, tx_size_sqr: sq } => 0; S::InterTxTypeIndexSet1 { ctx: 0 } => 7 }) => DCT_DCT;
        itx(TX_SET_INTER_1, &encs! { S::InterTxTypeSet1 { ctx: 0, tx_size_sqr: sq } => 1; S::InterTxTypeOffsetSet1 { ctx: 0 } => 0 }) => ADST_DCT;
        itx(TX_SET_INTER_2, &encs! { S::InterTxTypeSet2 { ctx: 0 } => 0; S::InterTxTypeIndexSet2 { ctx: 0 } => 3 }) => DCT_DCT;
        itx(TX_SET_INTER_2, &encs! { S::InterTxTypeSet2 { ctx: 0 } => 1; S::InterTxTypeOffsetSet2 { ctx: 0 } => 0 }) => ADST_ADST;
        itx(TX_SET_DCT_IDTX, &encs! { S::InterTxTypeSet3 { ctx: 0, tx_size_sqr: sq } => 0 }) => IDTX;
        itx(TX_SET_DCT_IDTX, &encs! { S::InterTxTypeSet3 { ctx: 0, tx_size_sqr: sq } => 1 }) => DCT_DCT;
        itx(TX_SET_DCT_IDTX_IDDCT, &encs! { S::InterTxTypeSet4 { ctx: 0, tx_size_sqr: sq } => 0 }) => DCT_DCT;
        itx(TX_SET_DCT_IDTX_IDDCT, &encs! { S::InterTxTypeSet4 { ctx: 0, tx_size_sqr: sq } => 1 }) => V_DCT;
        itx(TX_SET_DCT_IDTX_IDDCT, &encs! { S::InterTxTypeSet4 { ctx: 0, tx_size_sqr: sq } => 2 }) => H_DCT;
        itx(TX_SET_DCT_IDTX_IDDCT, &encs! { S::InterTxTypeSet4 { ctx: 0, tx_size_sqr: sq } => 3 }) => IDTX;
    }
    let luma = reconstruct_y_mode_top_left(ModeIndex::try_new(19).unwrap()).unwrap();
    let cm2 = LumaTransformTypeContext::new(luma.y_mode, -2);
    let cmrl = LumaTransformTypeContext::with_mrl_indices(luma.y_mode, -2, 2, None);
    eqs! {
        (luma.y_mode.value(), luma.angle_delta_y) => (8, -2);
        md_idx_luma_tx_type(TX_8X16, cm2, 4).unwrap() => DCT_FLIPADST;
        md_idx_luma_tx_type(TX_8X16, cmrl, 4).unwrap() => FLIPADST_DCT;
        (TX_TYPE_INV_LONG[1][0][0], TX_TYPE_INV_LONG[1][1][0]) => (DCT_DCT, DCT_DCT);
    }
    ok! { TX_TYPE_INV_LONG[0][0][0] != DCT_DCT && TX_TYPE_INV_LONG[0][1][0] != DCT_DCT; }
    let (lf, base) = (facts_t(true, false, true), facts_t(false, false, false));
    let t1 = md_idx_luma_tx_type(TX_8X8, dc_ctx(), 1).unwrap();
    let bcfg = |f: &TileCoeffFrameFacts, p, col, ll, luma_tx_type| {
        let md = TransformToolResidualMetadata {
            luma_tx_type,
            ..Default::default()
        };
        staged_transform_tool_lossless_base_config(f, p, 0, 0, col, ll, md)
    };
    assert_eq!(bcfg(&base, 0, DCT_DCT, false, t1).luma_tx_type, t1);
    for (plane, tx_size, inter, col, ltx) in LL_CASES {
        let cfg = bcfg(&lf, plane, col, true, ltx);
        let g = CoeffOrdinaryTxSizeGeometryConfig { plane, tx_size };
        eqs! { staged_transform_tool_plane_tx_type(g, inter, true, 0, cfg).unwrap() => IDTX; }
    }
    let mut tool_f = base;
    (tool_f.allow_tcq, tool_f.allow_parity_hiding) = (true, true);
    for (ltx, ph, tcq) in TOOL_CASES {
        let c = bcfg(&tool_f, 0, DCT_DCT, false, ltx);
        eqs! { (c.parity_hiding, c.use_tcq) => (ph, tcq); }
    }
}

#[test]
fn secondary_scan_prefix_fsc_tcq_cctx_qm_and_compact_tails() {
    #[rustfmt::skip]
    const FSC_CASES: [(bool, [u8; 16]); 2] = [
        (false, [38, 40, 42, 61, 40, 41, 54, 96, 41, 41, 42, 77, 42, 42, 42, 77]),
        (true, [38, 40, 42, 52, 40, 41, 48, 69, 41, 41, 42, 60, 42, 42, 42, 60]),
    ];
    #[rustfmt::skip]
    const P_FSC: [u8; 16] = [38, 40, 42, 43, 40, 41, 42, 43, 41, 41, 42, 42, 42, 42, 42, 42];
    #[rustfmt::skip]
    const UP: [u8; 16] = [124, 125, 125, 126, 126, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127];
    #[rustfmt::skip]
    const VP: [u8; 16] = [126, 126, 126, 127, 126, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127, 127];
    let packed = std::array::from_fn::<_, 35, _>(|i| (i as i32 * 11 + 28) % 29 - 14);
    let scan = splot_recon::coefficient_scan_slice(32, 32, splot_recon::tx_class(DCT_DCT)).unwrap();
    let pred = [128u8; 1024];
    let ist0 = Some(IntraIstSyntax {
        sec_tx_type: 1,
        most_probable_stx_set: Some(0),
    });
    let rec = |vals: &[i32], scan_order, eob| {
        let mut blk = LumaCoeffBlock::empty(DCT_DCT, false);
        (blk.eob, blk.scan_order, blk.intra_ist) = (eob, scan_order, ist0);
        let blk = blk.with_span(0..vals.len(), 1024).unwrap();
        let (mut out, sp) = (
            Vec::new(),
            (180, PlaneId::Y, 5, 5, false, Some(dc_ctx()), BD8),
        );
        rec_into(blk.view(vals), &pred, &mut out, sp).unwrap();
        out
    };
    let qm_lvl = |v| QmFrameLevels {
        levels_gt8: [v; 3],
        levels_le8: [[v; 3]; 16],
    };
    for qm in [None, Some(qm_lvl(8))] {
        let _qm = FrameQmScope::install(qm);
        for slice in [&packed[..6], &packed] {
            let mut raster = [0; 1024];
            for (&pos, &v) in scan.iter().zip(slice) {
                raster[usize::from(pos)] = v;
            }
            let exp = rec(&raster, false, slice.len() as u16);
            ok! { exp.as_slice() != pred.as_slice(); rec(slice, true, slice.len() as u16) == exp; }
        }
    }
    let q_fsc = [0, 0, 0, 3, 0, 0, 2, 9, 0, 0, 0, 6, 0, 0, 0, 6];
    for (use_tcq, exp) in FSC_CASES {
        let (mut out, mut blk) = (Vec::new(), cblk(16, 16, IDTX));
        blk.use_tcq = use_tcq;
        rec_into(
            blk.view(&q_fsc),
            &P_FSC,
            &mut out,
            (78, PlaneId::Y, 2, 2, true, None, BD8),
        )
        .unwrap();
        assert_eq!(out, exp);
    }
    let q_u = [-2, -1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
    let mut u_blk = cblk(7, 16, DCT_ADST);
    u_blk.cctx_type = Some(5);
    let v_blk = LumaCoeffBlock::empty(DCT_DCT, false);
    let (u, v) = reconstruct_general_intra_chroma_cctx_pair_with_predictions(
        u_blk.view(&q_u),
        &UP,
        v_blk.view(&[]),
        &VP,
        83,
        2,
        2,
        5,
        false,
        BD8,
    )
    .unwrap();
    eqs! {
        u => [123, 122, 124, 127, 123, 120, 119, 120, 125, 123, 124, 125, 125, 123, 124, 126];
        v => [127, 127, 127, 127, 128, 131, 131, 131, 128, 129, 129, 128, 128, 129, 129, 128];
    }
    let qm_y = |tx, n, l| resolve_block_qm(PlaneId::Y, tx, n, n, l, l);
    assert!(qm_y(DCT_DCT, 32, 5).is_none());
    {
        let mut le8 = [[0u8; 3]; 16];
        (le8[0], le8[3]) = ([5, 2, 6], [9, 10, 11]);
        let qm = QmFrameLevels {
            levels_gt8: [8, 3, 4],
            levels_le8: le8,
        };
        let _s = FrameQmScope::install(Some(qm));
        let y = qm_y(DCT_DCT, 32, 5).unwrap();
        let cv = resolve_block_qm(PlaneId::V, DCT_DCT, 8, 8, 3, 3).unwrap();
        let off = QM_OFFSET[tx_size_index(5, 5).unwrap()] as usize;
        eqs! { (y.seg_level, y.plane_is_chroma, y.qm_offset) => (8, false, off); (cv.seg_level, cv.plane_is_chroma) => (6, true); }
        let _seg = FrameQmSegmentScope::install(3);
        ok! { qm_y(DCT_DCT, 8, 3).unwrap().seg_level == 9; qm_y(IDTX, 32, 5).is_none(); }
    }
    {
        let _s = FrameQmScope::install(Some(qm_lvl(6)));
        let mut lvls: [Option<FrameUserQmLevel>; NUM_CUSTOM_QMS] = std::array::from_fn(|_| None);
        let mut txs = std::array::from_fn(|_| std::array::from_fn(|_| None));
        txs[0][0] = Some(QmUserPlane {
            width: 8,
            height: 8,
            values: Arc::from([16; 64]),
        });
        lvls[6] = Some(FrameUserQmLevel { transforms: txs });
        let _u = FrameUserQmScope::install(Some(Arc::new(lvls)));
        ok! { qm_y(DCT_DCT, 4, 2).unwrap().user.is_some(); qm_y(DCT_DCT, 32, 5).unwrap().user.is_none(); }
    }
    {
        let qm = QmFrameLevels {
            levels_gt8: [NUM_CUSTOM_QMS as u8, 0, 0],
            levels_le8: [[0; 3]; 16],
        };
        let _f = FrameQmScope::install(Some(qm));
        assert!(qm_y(DCT_DCT, 32, 5).is_none());
    }
    {
        let mut sc = ResidualScratch::boxed();
        let (d1, d2) = (
            QuantizerDeltas {
                y_dc: 5,
                u_dc: -3,
                u_ac: 2,
                v_dc: 4,
                v_ac: -1,
            },
            QuantizerDeltas {
                y_dc: -7,
                u_dc: 9,
                u_ac: -4,
                v_dc: -2,
                v_ac: 6,
            },
        );
        let mut le8 = [[0u8; 3]; 16];
        (le8[0], le8[3]) = ([5, 2, 6], [9, 10, 11]);
        let qm = Some(QmFrameLevels {
            levels_gt8: [8, 3, 4],
            levels_le8: le8,
        });
        for (d, q, segs) in [
            (d1, qm, [(0, Some(5)), (3, Some(9))]),
            (d2, None, [(0, None), (3, None)]),
        ] {
            let (_ds, _qs) = (
                FrameQuantizerDeltasScope::install(d),
                FrameQmScope::install(q),
            );
            sc.sync_from_tls();
            for p in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                eqs! { sc.quantizers(p, 120, BD8) => (dc_quantizer(p, 120, d, BD8), ac_quantizer(p, 120, d, BD8)); }
            }
            for (seg, want) in segs {
                sc.set_segment_id(seg);
                eqs! { sc.resolve_block_qm(PlaneId::Y, DCT_DCT, 8, 8, 3, 3).map(|m| m.seg_level) => want; }
            }
        }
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
            let view = CoeffBlock::new(&blk, &arena).unwrap();
            let (coded, tail) = dense.split_at(view.quant.len());
            eqs! { blk.quant_range().len() => last.map_or(0, |i| i + 1); (view.dense_len(), view.quant) => (len, coded); }
            assert!(tail.iter().all(|&v| v == 0));
        }
    }
    let mut inv = LumaCoeffBlock::empty(DCT_DCT, false);
    (inv.quant_start, inv.quant_len) = (arena.len() as u32, 1);
    assert!(CoeffBlock::new(&inv, &arena).is_err());
    (inv.quant_len, inv.zero_tail) = (0, u16::MAX);
    eqs! { CoeffBlock::new(&inv, &arena).unwrap().dense_len() => usize::from(u16::MAX); }
    let dlt = |o: i32| QuantizerDeltas {
        y_dc: o,
        u_dc: 2 * o,
        v_dc: -o,
        u_ac: 3 * o,
        v_ac: -2 * o,
    };
    let chk_q = |pl, q, d| eqs! { current_quantizers(pl, q, BD8) => (dc_quantizer(pl, q, d, BD8), ac_quantizer(pl, q, d, BD8)); };
    let _outer = FrameQuantizerDeltasScope::install(dlt(5));
    for pl in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        chk_q(pl, 120, dlt(5));
        {
            let _inner = FrameQuantizerDeltasScope::install(dlt(-7));
            for q in [120, 0, 255] {
                chk_q(pl, q, dlt(-7));
            }
        }
        chk_q(pl, 120, dlt(5));
    }
}
