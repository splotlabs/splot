// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::bitstream::tile_payload::symbol_decoder;
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol};
use splot_core::tables::conversion::{
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, TX_HEIGHT, TX_WIDTH,
};

use super::super::cdf::{FrameCdfSubset, TileCdfSelector as S};
use super::super::encode_symbol_sequence as enc_seq;
use super::super::intra_joint_modes::IntraFacts;
use super::super::partition_traversal::tests::make_work_unit as make_test_work_unit;
use super::decode_general_intra_block_modes_with_fsc_context as dec_bm_fsc;
use super::decode_general_intra_chroma_block_mode as dec_cbm;
use super::decode_general_intra_luma_block_mode_with_fsc_context as dec_lbm_fsc;
use super::*;

use GeneralIntraChromaBlockMode as ChromaMode;
use GeneralIntraChromaModeContext as ChromaCtx;
use GeneralIntraChromaToolConfig as Tools;

const B8: usize = 3;
const B16: usize = 6;
const B32X16: usize = 8;
const B64: usize = 12;
const B4X16: usize = 19;
const SB: usize = 16;
const PAYLOAD: [u8; 2] = [0x12, 0xFB];
const YM0: S = S::YModeSet;
const YMI0: S = S::YModeIndex { ctx: 0 };
const UVN0: S = S::UvModeCflNotAllowed { ctx: 0 };
const ISCFL0: S = S::IsCfl { ctx: 0 };

type Rect = (usize, usize, usize, usize);
type ChromaRes = Result<ChromaMode, GeneralIntraBlockModeError>;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }
macro_rules! encs { ($($s:expr => $v:expr);* $(;)?) => { enc_seq(&[$(($s, $v)),*]) }; }
macro_rules! allow_chk { ($f:ident; $($cfg:expr => [$($w:expr, $h:expr => $e:expr);*]);* $(;)?) => { $($(assert_eq!($f($cfg, $w, $h), $e);)*)* }; }

fn wu(p: &[u8]) -> DecodeTileWorkUnit {
    make_test_work_unit(p, CdfUpdateMode::Disabled)
}
fn dec(p: &[u8]) -> SymbolDecoder<'_> {
    symbol_decoder(p, ByteOffset::new(0), CdfUpdateMode::Disabled)
}
fn bs(i: usize) -> BlockSize {
    BlockSize::new(i).unwrap()
}
fn c0() -> ChromaCtx {
    ChromaCtx::shared_or_non_sdp(0)
}
fn empty_edges() -> TileMiSizeState {
    TileMiSizeState::new_for_tile(0..2 * SB, 0..2 * SB, bs(B64), None).unwrap()
}
fn dc_facts(fsc: u8, mrl: MrlSelection) -> IntraFacts {
    IntraFacts::luma(IntraJointMode::DC, IntraYMode::Dc, 0, fsc, mrl)
}
fn rec_luma(state: &mut TileMiSizeState, (row, col): (usize, usize), n4: usize, leaf: IntraFacts) {
    let bsz = bs(if n4 == 1 { 0 } else { B64 });
    state
        .update_luma_block(row, col, bsz, Some(leaf), None)
        .unwrap();
}
fn enc_with(build: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder)) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);
    let mut enc = SymbolEncoder::with_config(cfg);
    build(&mut tile, &mut enc);
    enc.finish().unwrap().into_bytes()
}
fn write_syms(tile: &mut TileCdfSubset, enc: &mut SymbolEncoder, seq: &[(S, u8)]) {
    for &(sel, val) in seq {
        tile.with_row_mut(sel, |r| enc.write_symbol_u16(r, Symbol::new(val)).unwrap())
            .unwrap();
    }
}
fn dec_luma<'a>(
    pay: &'a [u8],
    tools: Tools,
    facts: &TileMiSizeState,
    bsz: usize,
    (row, col, w4, h4): Rect,
    fsc: bool,
) -> (GeneralIntraLumaBlockMode, SymbolDecoder<'a>) {
    let (mut w_u, mut syms, nb) = (wu(pay), dec(pay), facts.intra_neighbours(row, col, w4, h4));
    let luma = dec_lbm_fsc(&mut w_u, &mut syms, tools, nb, fsc, bs(bsz), w4, h4).unwrap();
    (luma, syms)
}
fn dec_chroma(
    pay: &[u8],
    tools: Tools,
    ctx: ChromaCtx,
    bsz: usize,
    (w4, h4): (usize, usize),
) -> (ChromaRes, u64) {
    let (mut w_u, mut syms) = (wu(pay), dec(pay));
    let res = dec_cbm(
        &mut w_u,
        &mut syms,
        tools,
        ctx,
        IntraYMode::Dc,
        bs(bsz),
        w4,
        h4,
    );
    (res, syms.finish().unwrap().symbol_count)
}
fn dec_modes_at(
    pay: &[u8],
    syms: &mut SymbolDecoder<'_>,
    tools: Tools,
    facts: &TileMiSizeState,
    bsz: usize,
    (row, col, w4, h4): Rect,
    cn4: Option<(usize, usize)>,
) -> GeneralIntraBlockModes {
    let nb = facts.intra_neighbours(row, col, w4, h4);
    dec_bm_fsc(
        &mut wu(pay),
        syms,
        tools,
        facts,
        nb,
        true,
        0,
        bs(bsz),
        row,
        col,
        w4,
        h4,
        cn4,
        8,
    )
    .unwrap()
}
fn dec_modes<'a>(
    pay: &'a [u8],
    tools: Tools,
    facts: &TileMiSizeState,
    bsz: usize,
    rect: Rect,
    cn4: Option<(usize, usize)>,
) -> (GeneralIntraBlockModes, SymbolDecoder<'a>) {
    let mut syms = dec(pay);
    let modes = dec_modes_at(pay, &mut syms, tools, facts, bsz, rect, cn4);
    (modes, syms)
}
fn at_start(p: &[u8]) -> SymbolDecoder<'_> {
    let (mut s, mut cdfs) = (dec(p), FrameCdfSubset::from_defaults().tile_copy());
    let sel = S::DoSplit {
        plane_start: 0,
        ctx: 15,
    };
    let _ = cdfs
        .with_row_mut(sel, |r| s.read_symbol_u16(r).unwrap())
        .unwrap();
    s
}

#[test]
fn luma_modes_mrl_fsc_palette_dip_and_truncations() {
    type ModePath<'a> = (&'a [(S, u8)], Option<u32>);
    #[rustfmt::skip]
    const PATHS: [ModePath<'_>; 3] = [
        (&[(YM0, 0), (YMI0, 0)], None),
        (&[(YM0, 0), (YMI0, 7), (S::YModeOffset { ctx: 0 }, 0)], None),
        (&[(YM0, 1)], Some(Y_SECOND_MODE_BITS)),
    ];
    let (td, r0, r4) = (Tools::new(false, false), (0, 0, SB, SB), (0, 0, 4, 4));
    let (ee, mut s0) = (empty_edges(), at_start(&PAYLOAD));
    let m = dec_modes_at(&PAYLOAD, &mut s0, td, &ee, B64, r0, Some((SB, SB)));
    eqs! { m.y_mode => IntraYMode::Dc; m.intra_joint_mode => IntraJointMode::DC; }
    assert!(m.supported_chroma_mode().is_some());
    for (jid, exp_dc) in [(2, true), (36, false)] {
        let (mut s, mut facts) = (at_start(&PAYLOAD), empty_edges());
        let before = s.symbol_count();
        let jm = IntraJointMode::try_new(jid).unwrap();
        let l = IntraFacts::luma(jm, IntraYMode::Dc, 0, 0, MrlSelection::Disabled);
        rec_luma(&mut facts, (0, 0), SB, l);
        let m = dec_modes_at(
            &PAYLOAD,
            &mut s,
            td,
            &facts,
            B64,
            (0, SB, SB, SB),
            Some((SB, SB)),
        );
        ok! { s.symbol_count() > before; !m.y_mode.is_directional(); !exp_dc || m.y_mode == IntraYMode::Dc; }
    }
    for (seq, bits) in PATHS {
        let pay = enc_with(|t, e| {
            write_syms(t, e, seq);
            if let Some(b) = bits {
                e.write_literal(0, b).unwrap();
            }
            e.write_literal(0, 32).unwrap();
        });
        let (mut w_u, mut s, facts) = (wu(&pay[..1]), dec(&pay[..1]), empty_edges());
        let (before, nb) = (facts.clone(), facts.intra_neighbours(0, 0, SB, SB));
        let _ = decode_general_intra_luma_block_mode_with_fsc_context(
            &mut w_u,
            &mut s,
            td,
            nb,
            true,
            bs(B64),
            SB,
            SB,
        );
        let _ = s.read_literal(32);
        ok! { facts == before; matches!(s.exit_symbol(), Err(CoreError::InvalidSymbolDecoderState { .. })); }
    }
    let t_mrl = td.with_enable_mrls(true);
    let m10 = MrlSelection::from_symbols(1, Some(0)).unwrap();
    let m11 = MrlSelection::from_symbols(1, Some(1)).unwrap();
    let p_m0 = encs! { YM0 => 0; YMI0 => 5; S::MrlIndex { ctx: 0 } => 0 };
    let (l0, s0) = dec_luma(&p_m0, t_mrl, &ee, B64, r0, true);
    ok! { l0.y_mode.is_directional(); l0.mrl == MrlSelection::Disabled; s0.finish().unwrap().symbol_count == 3; }
    let p_m1 =
        encs! { YM0 => 0; YMI0 => 5; S::MrlIndex { ctx: 0 } => 1; S::MrlSecIndex { ctx: 0 } => 0 };
    let (l1, s1) = dec_luma(&p_m1, t_mrl, &ee, B64, r0, true);
    let mut mf = empty_edges();
    rec_luma(&mut mf, (7, 11), 1, dc_facts(0, m11));
    rec_luma(&mut mf, (11, 7), 1, dc_facts(0, m10));
    let p_mb =
        encs! { YM0 => 0; YMI0 => 5; S::MrlIndex { ctx: 2 } => 1; S::MrlSecIndex { ctx: 1 } => 1 };
    let (lnb, snb) = dec_luma(&p_mb, t_mrl, &mf, B16, (8, 8, 4, 4), true);
    eqs! { (l1.mrl, s1.symbol_count()) => (m10, 4); (lnb.mrl, snb.symbol_count()) => (m11, 4); }
    let (t_fsc, bg) = (td.with_enable_idtx_intra(true), fsc_bsize_group(bs(B16)));
    let p_f = encs! { YM0 => 0; YMI0 => 0; S::FscMode { ctx: 0, bsize_group: bg } => 1 };
    let (lf, sf) = dec_luma(&p_f, t_fsc, &ee, B16, r4, true);
    let mut ff = empty_edges();
    for pos in [(7, 11), (11, 7)] {
        rec_luma(&mut ff, pos, 1, dc_facts(1, MrlSelection::Disabled));
    }
    let p_fi = encs! { YM0 => 0; YMI0 => 0; S::FscMode { ctx: INTER_FSC_MODE_CONTEXT, bsize_group: bg } => 1 };
    let (lfi, sfi) = dec_luma(&p_fi, t_fsc, &ff, B16, (8, 8, 4, 4), false);
    eqs! { (lf.y_mode, lf.fsc_mode, sf.symbol_count()) => (IntraYMode::Dc, 1, 3); (lfi.fsc_mode, sfi.symbol_count()) => (1, 3); }
    ok! { FSC_BSIZE_GROUPS.iter().enumerate().all(|(i, &e)| fsc_bsize_group(bs(i)) == e); BlockSize::new(FSC_BSIZE_GROUPS.len()).is_err(); }
    let t_pal = td.with_allow_screen_content_tools(true);
    let p_p0 = encs! { YM0 => 0; YMI0 => 0; UVN0 => 1; S::PaletteYMode => 0 };
    let (mp0, sp0) = dec_modes(&p_p0, t_pal, &ee, B16, r4, Some((4, 4)));
    eqs! { (mp0.y_mode, mp0.supported_chroma_mode(), sp0.finish().unwrap().symbol_count) => (IntraYMode::Dc, Some(SupportedChromaMode::Smooth), 4); }
    for sym in 0..=(PALETTE_MAX_SIZE as u8 - 2) {
        let sz = usize::from(sym) + 2;
        let pay = enc_with(|t, e| {
            eqs! { t.with_row_mut(S::PaletteYSize, |r| r.len()).unwrap() => PALETTE_MAX_SIZE; }
            let seq = [
                (YM0, 0),
                (YMI0, 0),
                (UVN0, 1),
                (S::PaletteYMode, 1),
                (S::PaletteYSize, sym),
            ];
            write_syms(t, e, &seq);
            e.write_literal(10, 8).unwrap();
            e.write_literal(0, 2).unwrap();
            for _ in 1..sz {
                e.write_literal(0, 5).unwrap();
            }
        });
        let (m, s) = dec_modes(&pay, t_pal, &ee, B16, r4, Some((4, 4)));
        let (pal, exp): (_, Vec<_>) = (m.palette_y().unwrap(), (10..10 + sz as u16).collect());
        eqs! { (pal.size(), &pal.colors()[..sz], s.symbol_count()) => (sz, exp.as_slice(), (10 + 5 * sz) as u64); }
    }
    let t_dip = td.with_enable_dip(true);
    let p_dip = enc_with(|t, e| {
        write_syms(
            t,
            e,
            &[(YM0, 0), (YMI0, 0), (UVN0, 0), (S::UseDip { ctx: 2 }, 1)],
        );
        e.write_literal(1, 1).unwrap();
        write_syms(t, e, &[(S::DipMode, 5)]);
    });
    let (mut df, dfacts) = (
        empty_edges(),
        dc_facts(0, MrlSelection::Disabled).with_dip(true),
    );
    for pos in [(7, 11), (11, 7)] {
        rec_luma(&mut df, pos, 1, dfacts);
    }
    let (md, sd) = dec_modes(&p_dip, t_dip, &df, B16, (8, 8, 4, 4), Some((4, 4)));
    let p_lo = encs! { YM0 => 0; YMI0 => 0; S::UseDip { ctx: 0 } => 0 };
    let (mlo, slo) = dec_modes(&p_lo, t_dip, &ee, B16, r4, None);
    eqs! {
        (md.uses_active_dip(), md.use_dip, md.dip_transpose, md.dip_mode, sd.finish().unwrap().symbol_count) => (true, 1, 1, 5, 6);
        (mlo.y_mode, mlo.chroma(), mlo.uses_active_dip(), slo.finish().unwrap().symbol_count) => (IntraYMode::Dc, None, false, 3);
    }
}

#[test]
fn chroma_cfl_mhccp_dpcm_and_lossless_tx_size() {
    #[rustfmt::skip]
    const DIRS: [(u8, CflMultiDirection); 3] = [
        (0, CflMultiDirection::Direct), (1, CflMultiDirection::Above), (2, CflMultiDirection::Left),
    ];
    #[rustfmt::skip]
    const DPCMS: [(u8, SupportedChromaMode, u8, DpcmDirection); 2] = [
        (0, SupportedChromaMode::Vertical, DPCM_VERTICAL_UV_MODE, DpcmDirection::Vertical),
        (1, SupportedChromaMode::Horizontal, DPCM_HORIZONTAL_UV_MODE, DpcmDirection::Horizontal),
    ];
    #[rustfmt::skip]
    const LL_TX: [(usize, bool, u8, bool, usize); 4] = [
        (B16, false, 1, true, 2), (B16, false, 0, true, 0),
        (B16, true, 1, false, 2), (B64, false, 1, true, 3),
    ];
    let (t_cfl, t_mh) = (Tools::new(true, false), Tools::new(false, true));
    let c444 = t_cfl.with_chroma_subsampling(0, 0);
    let c422 = t_cfl.with_chroma_subsampling(1, 0);
    let m444 = t_mh.with_chroma_subsampling(0, 0);
    let m422 = t_mh.with_chroma_subsampling(1, 0);
    allow_chk! { cfl_allowed_for_non_lossless;
        t_cfl => [16, 16 => true; 32, 32 => true; 33, 32 => false; 32, 33 => false];
        c444 => [16, 16 => true; 17, 16 => false]; c422 => [32, 16 => true; 32, 17 => false];
        Tools::new(false, false) => [16, 16 => false];
    }
    allow_chk! { mhccp_allowed_for_chroma_mode;
        t_mh => [4, 4 => true; 16, 16 => true; 2, 2 => false; 17, 16 => false];
        m444 => [2, 2 => true; 1, 1 => false; 8, 8 => true; 9, 8 => false];
        m422 => [2, 2 => true; 16, 8 => true; 16, 9 => false]; Tools::new(false, false) => [4, 4 => false];
    }
    let p_cfl = encs! { ISCFL0 => 1; S::CflIndex => 1 };
    let (res, cnt) = dec_chroma(&p_cfl, t_cfl, c0(), B64, (SB, SB));
    let mode = res.unwrap();
    eqs! { (mode.coeff_uv_mode(), mode, cnt) => (usize::from(UV_CFL_PRED_MODE), ChromaMode::Cfl(CflParams::DerivedAlpha), 2); }
    let sg16 = cfl_mh_dir_size_group(bs(B16));
    for (sym, direction) in DIRS {
        let pay = encs! { ISCFL0 => 1; S::CflMhDir { size_group: sg16 } => sym };
        let (res, cnt) = dec_chroma(&pay, t_mh, c0(), B16, (4, 4));
        eqs! { (res.unwrap(), cnt) => (ChromaMode::Cfl(CflParams::Multi { direction }), 2); }
    }
    let sg4x16 = cfl_mh_dir_size_group(bs(B4X16));
    assert_ne!(sg4x16, cfl_mh_dir_size_group(bs(B32X16)));
    let ml = ChromaMode::Cfl(CflParams::Multi {
        direction: CflMultiDirection::Left,
    });
    let p_sh = encs! { YM0 => 0; YMI0 => 0; ISCFL0 => 1; S::CflMhDir { size_group: sg4x16 } => 2 };
    let (msh, ssh) = dec_modes(
        &p_sh,
        t_mh,
        &empty_edges(),
        B4X16,
        (0, 15, 1, 4),
        Some((8, 4)),
    );
    let sdp = ChromaCtx::sdp_chroma_part(false, 0);
    let (rs, ns) = dec_chroma(
        &encs! { UVN0 => 0 },
        Tools::new(true, true),
        sdp,
        B64,
        (SB, SB),
    );
    eqs! { (msh.chroma(), ssh.finish().unwrap().symbol_count) => (Some(ml), 4); (rs.unwrap().supported_chroma_mode(), ns) => (Some(SupportedChromaMode::Dc), 1); }
    for uv_idx in [6u8, 7] {
        let pay = enc_with(|tile, enc| {
            write_syms(tile, enc, &[(UVN0, CHROMA_MODE_COUNT - 1)]);
            enc.write_literal(u32::from(uv_idx), UV_MODE_IDX_BITS)
                .unwrap();
        });
        let (res, cnt) = dec_chroma(&pay, Tools::new(false, false), c0(), B64, (SB, SB));
        ok! { matches!(res.unwrap_err().into_kind(), GeneralIntraBlockModeErrorKind::InvalidUvMode { uv_mode } if uv_mode == CHROMA_MODE_COUNT - 1 + uv_idx); cnt == 4; }
    }
    let ll420 = Tools::new(true, true).with_lossless(true);
    let ll444 = ll420.with_chroma_subsampling(0, 0);
    allow_chk! { lossless_chroma_plane_is_4x4;
        ll420 => [2, 2 => true; 1, 2 => true; 4, 2 => false]; ll444 => [1, 1 => true; 2, 2 => false];
    }
    let sg8 = cfl_mh_dir_size_group(bs(B8));
    let p_ll = encs! { S::UseDpcmUv => 0; ISCFL0 => 1; S::CflMhccp => 1; S::CflMhDir { size_group: sg8 } => 2 };
    let (rll, nll) = dec_chroma(&p_ll, ll420, c0(), B8, (2, 2));
    eqs! { (rll.unwrap(), nll) => (ml, 4); }
    let p_no = encs! { S::UseDpcmUv => 0; UVN0 => 0 };
    for (cfg, bsz, n4) in [(ll420, B16, (4, 4)), (ll444, B8, (2, 2))] {
        let (res, cnt) = dec_chroma(&p_no, cfg, c0(), bsz, n4);
        eqs! { (res.unwrap().supported_chroma_mode(), cnt) => (Some(SupportedChromaMode::Dc), 2); }
    }
    let luma = GeneralIntraLumaBlockMode {
        y_mode: IntraYMode::Dc,
        angle_delta_y: 0,
        intra_joint_mode: IntraJointMode::DC,
        mrl: MrlSelection::Disabled,
        fsc_mode: 0,
        use_dip: 0,
        dip_transpose: 0,
        dip_mode: 0,
        use_dpcm_y: 0,
        dpcm_mode_y: 0,
    };
    for (sym, mode, coeff_uv_mode, dpcm) in DPCMS {
        let got = ChromaMode::dpcm(sym);
        let comb = GeneralIntraBlockModes::from_luma_chroma_palette(luma, got, None);
        eqs! {
            got => ChromaMode::Prediction { mode, coeff_uv_mode, dpcm: Some(dpcm) };
            (comb.chroma(), comb.supported_chroma_mode()) => (Some(got), Some(mode));
        }
    }
    let p_a = encs! { S::CflIndex => CFL_EXPLICIT; S::CflSign => 7; S::CflAlpha { ctx: 5 } => 3; S::CflAlpha { ctx: 5 } => 4 };
    let (mut wa, mut sa) = (wu(&p_a), dec(&p_a));
    let pa = read_cfl_alphas(&mut wa, &mut sa, t_cfl, bs(B64), SB, SB).unwrap();
    let (mut we, mut se) = (wu(&[]), dec(&[]));
    read_cfl_alphas(&mut we, &mut se, t_cfl, bs(B64), SB, SB).unwrap();
    eqs! { (pa, sa.finish().unwrap().symbol_count) => (CflParams::Explicit { alpha_u: 4, alpha_v: 5 }, 4); }
    assert!(se.finish().is_err());
    let u_c: Vec<_> = (0..=7)
        .filter(|&sym| (sym + 1) / 3 != CFL_SIGN_ZERO)
        .map(|sym| (sym, cfl_alpha_u_ctx((sym + 1) / 3, (sym + 1) % 3)))
        .collect();
    let v_c: Vec<_> = (0..=7)
        .filter(|&sym| (sym + 1) % 3 != CFL_SIGN_ZERO)
        .map(|sym| (sym, cfl_alpha_v_ctx((sym + 1) / 3, (sym + 1) % 3)))
        .collect();
    eqs! { u_c => [(2, 0), (3, 1), (4, 2), (5, 3), (6, 4), (7, 5)]; v_c => [(0, 0), (1, 3), (3, 1), (4, 4), (6, 2), (7, 5)]; }
    for (bsz, inter, sym, fsc, exp) in LL_TX {
        let blk = bs(bsz);
        let pay = encs! { S::LosslessTxSize { size_group: lossless_tx_size_group(blk), is_inter: usize::from(inter) } => sym };
        let (mut w_u, mut syms) = (wu(&pay), dec(&pay));
        eqs! { (read_lossless_tx_size(&mut w_u, &mut syms, blk, fsc, true, inter).unwrap(), syms.symbol_count()) => (exp, 1); }
    }
    let (mut ws0, mut ss0) = (wu(&[]), dec(&[]));
    eqs! { read_lossless_luma_tx_size(&mut ws0, &mut ss0, bs(B16), false, true).unwrap() => 0; ss0.symbol_count() => 0; }
    for (idx, &exp) in SIZE_GROUP.iter().enumerate() {
        let (blk, tx) = (bs(idx), lossless_max_tx_size(bs(idx)));
        eqs! {
            (cfl_mh_dir_size_group(blk), lossless_tx_size_group(blk)) => (exp as usize, exp as usize);
            (TX_WIDTH[tx] as usize, TX_HEIGHT[tx] as usize) => ((NUM_4X4_BLOCKS_WIDE[idx] as usize * 4).min(32), (NUM_4X4_BLOCKS_HIGH[idx] as usize * 4).min(32));
        }
    }
    assert!(BlockSize::new(SIZE_GROUP.len()).is_err());
}
