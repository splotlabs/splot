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
use super::*;

use GeneralIntraChromaBlockMode as ChromaMode;
use GeneralIntraChromaModeContext as ChromaCtx;
use GeneralIntraChromaToolConfig as Tools;

const B8: usize = 3;
const B16: usize = 6;
const B32X16: usize = 8;
const B64: usize = 12;
const B4X16: usize = 19;
const TX_4X4: usize = 0;
const TX_16X16: usize = 2;
const TX_32X32: usize = 3;
const SB: usize = 16;
const PAYLOAD: [u8; 2] = [0x12, 0xFB];
const YM0: (S, u8) = (S::YModeSet, 0);

fn wu(payload: &[u8]) -> DecodeTileWorkUnit {
    make_test_work_unit(payload, CdfUpdateMode::Disabled)
}

fn dec(payload: &[u8]) -> SymbolDecoder<'_> {
    symbol_decoder(payload, ByteOffset::new(0), CdfUpdateMode::Disabled)
}

fn bs(index: usize) -> BlockSize {
    BlockSize::new(index).unwrap()
}

fn ymi(val: u8) -> (S, u8) {
    (S::YModeIndex { ctx: 0 }, val)
}

fn uvn(val: u8) -> (S, u8) {
    (S::UvModeCflNotAllowed { ctx: 0 }, val)
}

fn c0() -> ChromaCtx {
    ChromaCtx::shared_or_non_sdp(0)
}

fn empty_edges() -> TileMiSizeState {
    TileMiSizeState::new_for_tile(0..(2 * SB), 0..(2 * SB), bs(B64)).unwrap()
}

fn dc_facts(fsc: u8, mrl: MrlSelection) -> IntraFacts {
    IntraFacts::luma(IntraJointMode::DC, IntraYMode::Dc, 0, fsc, mrl)
}

fn record_luma(facts: &mut TileMiSizeState, (r, c): (usize, usize), n4: usize, luma: IntraFacts) {
    let bsize = bs(if n4 == 1 { 0 } else { B64 });
    facts
        .update_luma_block(r, c, bsize, Some(luma), None)
        .unwrap();
}

fn encode_with(build: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder)) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);
    let mut enc = SymbolEncoder::with_config(cfg);
    build(&mut tile, &mut enc);
    enc.finish().unwrap().into_bytes()
}

fn write_syms(tile: &mut TileCdfSubset, enc: &mut SymbolEncoder, seq: &[(S, u8)]) {
    for &(sel, val) in seq {
        tile.with_row_mut(sel, |row| enc.write_symbol_u16(row, Symbol::new(val)))
            .unwrap()
            .unwrap();
    }
}

fn decode_luma<'a>(
    payload: &'a [u8],
    tools: Tools,
    facts: &TileMiSizeState,
    bsize: usize,
    (r, c, w, h): (usize, usize, usize, usize),
    intra_fsc: bool,
) -> (GeneralIntraLumaBlockMode, SymbolDecoder<'a>) {
    let (mut w_u, mut sym) = (wu(payload), dec(payload));
    let nbrs = facts.intra_neighbours(r, c, w, h);
    let luma = decode_general_intra_luma_block_mode_with_fsc_context(
        &mut w_u,
        &mut sym,
        tools,
        nbrs,
        intra_fsc,
        bs(bsize),
        w,
        h,
    )
    .unwrap();
    (luma, sym)
}

fn decode_chroma(
    payload: &[u8],
    tools: Tools,
    ctx: ChromaCtx,
    bsize: usize,
    (w, h): (usize, usize),
) -> (
    Result<ChromaMode, GeneralIntraBlockModeError>,
    SymbolDecoder<'_>,
) {
    let (mut w_u, mut sym) = (wu(payload), dec(payload));
    let res = decode_general_intra_chroma_block_mode(
        &mut w_u,
        &mut sym,
        tools,
        ctx,
        IntraYMode::Dc,
        bs(bsize),
        w,
        h,
    );
    (res, sym)
}

fn decode_modes_at(
    payload: &[u8],
    sym: &mut SymbolDecoder<'_>,
    tools: Tools,
    facts: &TileMiSizeState,
    bsize: usize,
    (r, c, w, h): (usize, usize, usize, usize),
    chroma_n4: Option<(usize, usize)>,
) -> GeneralIntraBlockModes {
    let mut w_u = wu(payload);
    decode_general_intra_block_modes_with_fsc_context(
        &mut w_u,
        sym,
        tools,
        facts,
        facts.intra_neighbours(r, c, w, h),
        true,
        0,
        bs(bsize),
        r,
        c,
        w,
        h,
        chroma_n4,
        8,
    )
    .unwrap()
}

fn decode_modes<'a>(
    payload: &'a [u8],
    tools: Tools,
    facts: &TileMiSizeState,
    bsize: usize,
    rect: (usize, usize, usize, usize),
    chroma_n4: Option<(usize, usize)>,
) -> (GeneralIntraBlockModes, SymbolDecoder<'a>) {
    let mut s = dec(payload);
    let m = decode_modes_at(payload, &mut s, tools, facts, bsize, rect, chroma_n4);
    (m, s)
}

fn symbols_at_block_start(payload: &[u8]) -> SymbolDecoder<'_> {
    let mut symbols = dec(payload);
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let sel = S::DoSplit {
        plane_start: 0,
        ctx: 15,
    };
    cdfs.with_row_mut(sel, |r| symbols.read_symbol_u16(r))
        .unwrap()
        .unwrap();
    symbols
}

fn finish_count(sym: SymbolDecoder<'_>) -> u64 {
    sym.finish().unwrap().symbol_count
}

#[test]
fn luma_modes_mrl_fsc_palette_dip_and_truncations() {
    type PathSpec<'a> = (&'a [(S, u8)], Option<u32>);
    let td = Tools::disabled();
    let mut sym = symbols_at_block_start(&PAYLOAD);
    let r0 = (0, 0, SB, SB);
    let modes = decode_modes_at(
        &PAYLOAD,
        &mut sym,
        td,
        &empty_edges(),
        B64,
        r0,
        Some((SB, SB)),
    );
    assert_eq!(
        (modes.y_mode, modes.intra_joint_mode),
        (IntraYMode::Dc, IntraJointMode::DC)
    );
    assert!(modes.supported_chroma_mode().is_some());

    for (joint_id, expect_dc) in [(2, true), (36, false)] {
        let mut s = symbols_at_block_start(&PAYLOAD);
        let before = s.symbol_count();
        let mut facts = empty_edges();
        let jm = IntraJointMode::try_new(joint_id).unwrap();
        record_luma(
            &mut facts,
            (0, 0),
            SB,
            IntraFacts::luma(jm, IntraYMode::Dc, 0, 0, MrlSelection::Disabled),
        );
        let m = decode_modes_at(
            &PAYLOAD,
            &mut s,
            td,
            &facts,
            B64,
            (0, SB, SB, SB),
            Some((SB, SB)),
        );
        assert!(s.symbol_count() > before && !m.y_mode.is_directional());
        if expect_dc {
            assert_eq!(m.y_mode, IntraYMode::Dc);
        }
    }

    let paths: [PathSpec<'_>; 3] = [
        (&[YM0, ymi(0)], None),
        (&[YM0, ymi(7), (S::YModeOffset { ctx: 0 }, 0)], None),
        (&[(S::YModeSet, 1)], Some(Y_SECOND_MODE_BITS)),
    ];
    for (seq, lit_bits) in paths {
        let payload = encode_with(|tile, enc| {
            write_syms(tile, enc, seq);
            if let Some(bits) = lit_bits {
                enc.write_literal(0, bits).unwrap();
            }
            enc.write_literal(0, 32).unwrap();
        });
        let (mut w_u, mut s, facts) = (wu(&payload[..1]), dec(&payload[..1]), empty_edges());
        let before = facts.clone();
        let _ = decode_general_intra_luma_block_mode_with_fsc_context(
            &mut w_u,
            &mut s,
            td,
            facts.intra_neighbours(0, 0, SB, SB),
            true,
            bs(B64),
            SB,
            SB,
        );
        let _ = s.read_literal(32);
        assert_eq!(facts, before);
        assert!(matches!(
            s.exit_symbol(),
            Err(CoreError::InvalidSymbolDecoderState { .. })
        ));
    }

    let t_mrl = td.with_enable_mrls(true);
    let p_mrl0 = enc_seq(&[YM0, ymi(5), (S::MrlIndex { ctx: 0 }, 0)]);
    let (l0, s0) = decode_luma(&p_mrl0, t_mrl, &empty_edges(), B64, r0, true);
    assert!(
        l0.y_mode.is_directional() && l0.mrl == MrlSelection::Disabled && finish_count(s0) == 3
    );

    let mrl_10 = MrlSelection::from_symbols(1, Some(0)).unwrap();
    let mrl_11 = MrlSelection::from_symbols(1, Some(1)).unwrap();
    let p_mrl1 = enc_seq(&[
        YM0,
        ymi(5),
        (S::MrlIndex { ctx: 0 }, 1),
        (S::MrlSecIndex { ctx: 0 }, 0),
    ]);
    let (l1, s1) = decode_luma(&p_mrl1, t_mrl, &empty_edges(), B64, r0, true);
    assert_eq!((l1.mrl, s1.symbol_count()), (mrl_10, 4));

    let mut mrl_facts = empty_edges();
    record_luma(&mut mrl_facts, (7, 11), 1, dc_facts(0, mrl_11));
    record_luma(&mut mrl_facts, (11, 7), 1, dc_facts(0, mrl_10));
    let p_mrl_nb = enc_seq(&[
        YM0,
        ymi(5),
        (S::MrlIndex { ctx: 2 }, 1),
        (S::MrlSecIndex { ctx: 1 }, 1),
    ]);
    let (l_nb, s_nb) = decode_luma(&p_mrl_nb, t_mrl, &mrl_facts, B16, (8, 8, 4, 4), true);
    assert_eq!((l_nb.mrl, s_nb.symbol_count()), (mrl_11, 4));

    let t_fsc = td.with_enable_idtx_intra(true);
    let bg = fsc_bsize_group(bs(B16));
    let p_fsc = enc_seq(&[
        YM0,
        ymi(0),
        (
            S::FscMode {
                ctx: 0,
                bsize_group: bg,
            },
            1,
        ),
    ]);
    let (lf, sf) = decode_luma(&p_fsc, t_fsc, &empty_edges(), B16, (0, 0, 4, 4), true);
    assert_eq!(
        (lf.y_mode, lf.fsc_mode, sf.symbol_count()),
        (IntraYMode::Dc, 1, 3)
    );

    let mut fsc_facts = empty_edges();
    for pos in [(7, 11), (11, 7)] {
        record_luma(&mut fsc_facts, pos, 1, dc_facts(1, MrlSelection::Disabled));
    }
    let fsc_sel = S::FscMode {
        ctx: INTER_FSC_MODE_CONTEXT,
        bsize_group: bg,
    };
    let p_fsc_inter = enc_seq(&[YM0, ymi(0), (fsc_sel, 1)]);
    let (lfi, sfi) = decode_luma(&p_fsc_inter, t_fsc, &fsc_facts, B16, (8, 8, 4, 4), false);
    assert_eq!((lfi.fsc_mode, sfi.symbol_count()), (1, 3));

    for (i, &exp) in FSC_BSIZE_GROUPS.iter().enumerate() {
        assert_eq!(fsc_bsize_group(bs(i)), exp);
    }
    assert!(BlockSize::new(FSC_BSIZE_GROUPS.len()).is_err());

    let t_pal = td.with_allow_screen_content_tools(true);
    let p_pal0 = enc_seq(&[YM0, ymi(0), uvn(1), (S::PaletteYMode, 0)]);
    let (m_pal0, sp0) = decode_modes(
        &p_pal0,
        t_pal,
        &empty_edges(),
        B16,
        (0, 0, 4, 4),
        Some((4, 4)),
    );
    assert_eq!(
        (
            m_pal0.y_mode,
            m_pal0.supported_chroma_mode(),
            finish_count(sp0)
        ),
        (IntraYMode::Dc, Some(SupportedChromaMode::Smooth), 4)
    );

    for size_sym in 0..=(PALETTE_MAX_SIZE as u8 - 2) {
        let sz = usize::from(size_sym) + 2;
        let payload = encode_with(|tile, enc| {
            let row_len = tile.with_row_mut(S::PaletteYSize, |r| r.len()).unwrap();
            assert_eq!(row_len, PALETTE_MAX_SIZE);
            let seq = [
                YM0,
                ymi(0),
                uvn(1),
                (S::PaletteYMode, 1),
                (S::PaletteYSize, size_sym),
            ];
            write_syms(tile, enc, &seq);
            enc.write_literal(10, 8).unwrap();
            enc.write_literal(0, 2).unwrap();
            for _ in 1..sz {
                enc.write_literal(0, 5).unwrap();
            }
        });
        let (m, s) = decode_modes(
            &payload,
            t_pal,
            &empty_edges(),
            B16,
            (0, 0, 4, 4),
            Some((4, 4)),
        );
        let pal = m.palette_y().unwrap();
        let expected: Vec<_> = (10..10 + sz as u16).collect();
        let got = (pal.size(), &pal.colors()[..sz], s.symbol_count());
        assert_eq!(got, (sz, expected.as_slice(), (10 + 5 * sz) as u64));
    }

    let t_dip = td.with_enable_dip(true);
    let p_dip = encode_with(|tile, enc| {
        write_syms(tile, enc, &[YM0, ymi(0), uvn(0), (S::UseDip { ctx: 2 }, 1)]);
        enc.write_literal(1, 1).unwrap();
        write_syms(tile, enc, &[(S::DipMode, 5)]);
    });
    let mut dip_facts = empty_edges();
    for pos in [(7, 11), (11, 7)] {
        record_luma(
            &mut dip_facts,
            pos,
            1,
            dc_facts(0, MrlSelection::Disabled).with_dip(true),
        );
    }
    let (md, sd) = decode_modes(&p_dip, t_dip, &dip_facts, B16, (8, 8, 4, 4), Some((4, 4)));
    let got_dip = (
        md.uses_active_dip(),
        md.use_dip,
        md.dip_transpose,
        md.dip_mode,
        finish_count(sd),
    );
    assert_eq!(got_dip, (true, 1, 1, 5, 6));

    let p_lo = enc_seq(&[YM0, ymi(0), (S::UseDip { ctx: 0 }, 0)]);
    let (mlo, slo) = decode_modes(&p_lo, t_dip, &empty_edges(), B16, (0, 0, 4, 4), None);
    let got_lo = (
        mlo.y_mode,
        mlo.chroma(),
        mlo.uses_active_dip(),
        finish_count(slo),
    );
    assert_eq!(got_lo, (IntraYMode::Dc, None, false, 3));
}

#[test]
fn chroma_cfl_mhccp_dpcm_and_lossless_tx_size() {
    let t_cfl = Tools::new(true, false);
    for (cfg, w, h, exp) in [
        (t_cfl, 16, 16, true),
        (t_cfl, 32, 32, true),
        (t_cfl, 33, 32, false),
        (t_cfl, 32, 33, false),
        (t_cfl.with_chroma_subsampling(0, 0), 16, 16, true),
        (t_cfl.with_chroma_subsampling(0, 0), 17, 16, false),
        (t_cfl.with_chroma_subsampling(1, 0), 32, 16, true),
        (t_cfl.with_chroma_subsampling(1, 0), 32, 17, false),
        (Tools::disabled(), 16, 16, false),
    ] {
        assert_eq!(cfl_allowed_for_non_lossless(cfg, w, h), exp);
    }

    let t_mh = Tools::new(false, true);
    for (cfg, w, h, exp) in [
        (t_mh, 4, 4, true),
        (t_mh, 16, 16, true),
        (t_mh, 2, 2, false),
        (t_mh, 17, 16, false),
        (t_mh.with_chroma_subsampling(0, 0), 2, 2, true),
        (t_mh.with_chroma_subsampling(0, 0), 1, 1, false),
        (t_mh.with_chroma_subsampling(0, 0), 8, 8, true),
        (t_mh.with_chroma_subsampling(0, 0), 9, 8, false),
        (t_mh.with_chroma_subsampling(1, 0), 2, 2, true),
        (t_mh.with_chroma_subsampling(1, 0), 16, 8, true),
        (t_mh.with_chroma_subsampling(1, 0), 16, 9, false),
        (Tools::disabled(), 4, 4, false),
    ] {
        assert_eq!(mhccp_allowed_for_non_lossless(cfg, w, h), exp);
    }

    let p_cfl = enc_seq(&[(S::IsCfl { ctx: 0 }, 1), (S::CflIndex, 1)]);
    let (res, s) = decode_chroma(&p_cfl, t_cfl, c0(), B64, (SB, SB));
    let mode = res.unwrap();
    assert_eq!(
        (mode.coeff_uv_mode(), mode, finish_count(s)),
        (
            usize::from(UV_CFL_PRED_MODE),
            ChromaMode::Cfl(CflParams::DerivedAlpha),
            2
        )
    );

    let sg16 = cfl_mh_dir_size_group(bs(B16));
    let dirs = [
        (0, CflMultiDirection::Direct),
        (1, CflMultiDirection::Above),
        (2, CflMultiDirection::Left),
    ];
    for (sym, direction) in dirs {
        let p = enc_seq(&[
            (S::IsCfl { ctx: 0 }, 1),
            (S::CflMhDir { size_group: sg16 }, sym),
        ]);
        let (r, s) = decode_chroma(&p, t_mh, c0(), B16, (4, 4));
        assert_eq!(
            (r.unwrap(), finish_count(s)),
            (ChromaMode::Cfl(CflParams::Multi { direction }), 2)
        );
    }

    let sg4x16 = cfl_mh_dir_size_group(bs(B4X16));
    assert_ne!(sg4x16, cfl_mh_dir_size_group(bs(B32X16)));
    let p_sh = enc_seq(&[
        YM0,
        ymi(0),
        (S::IsCfl { ctx: 0 }, 1),
        (S::CflMhDir { size_group: sg4x16 }, 2),
    ]);
    let (msh, ssh) = decode_modes(
        &p_sh,
        t_mh,
        &empty_edges(),
        B4X16,
        (0, 15, 1, 4),
        Some((8, 4)),
    );
    let multi_left = ChromaMode::Cfl(CflParams::Multi {
        direction: CflMultiDirection::Left,
    });
    assert_eq!((msh.chroma(), finish_count(ssh)), (Some(multi_left), 4));

    let p_sdp = enc_seq(&[uvn(0)]);
    let sdp_ctx = ChromaCtx::sdp_chroma_part(false, 0);
    let (rs, ss) = decode_chroma(&p_sdp, Tools::new(true, true), sdp_ctx, B64, (SB, SB));
    assert_eq!(
        (rs.unwrap().supported_chroma_mode(), finish_count(ss)),
        (Some(SupportedChromaMode::Dc), 1)
    );

    for uv_idx in [6u8, 7] {
        let p = encode_with(|tile, enc| {
            write_syms(tile, enc, &[uvn(CHROMA_MODE_COUNT - 1)]);
            enc.write_literal(u32::from(uv_idx), UV_MODE_IDX_BITS)
                .unwrap();
        });
        let (r, s) = decode_chroma(&p, Tools::disabled(), c0(), B64, (SB, SB));
        let exp = CHROMA_MODE_COUNT - 1 + uv_idx;
        assert!(
            matches!(r.unwrap_err(), GeneralIntraBlockModeError::InvalidUvMode { uv_mode } if uv_mode == exp)
        );
        assert_eq!(finish_count(s), 4);
    }

    let ll420 = Tools::new(true, true).with_lossless(true);
    let ll444 = ll420.with_chroma_subsampling(0, 0);
    let ll_cases = [
        (ll420, 2, 2, true),
        (ll420, 1, 2, true),
        (ll420, 4, 2, false),
        (ll444, 1, 1, true),
        (ll444, 2, 2, false),
    ];
    for (cfg, w, h, exp) in ll_cases {
        assert_eq!(lossless_chroma_plane_is_4x4(cfg, w, h), exp);
    }
    let sg8 = cfl_mh_dir_size_group(bs(B8));
    let p_ll = enc_seq(&[
        (S::UseDpcmUv, 0),
        (S::IsCfl { ctx: 0 }, 1),
        (S::CflMhccp, 1),
        (S::CflMhDir { size_group: sg8 }, 2),
    ]);
    let (rll, sll) = decode_chroma(&p_ll, ll420, c0(), B8, (2, 2));
    assert_eq!((rll.unwrap(), finish_count(sll)), (multi_left, 4));
    let p_ll_no = enc_seq(&[(S::UseDpcmUv, 0), uvn(0)]);
    for (cfg, bsz, n4) in [(ll420, B16, (4, 4)), (ll444, B8, (2, 2))] {
        let (r, s) = decode_chroma(&p_ll_no, cfg, c0(), bsz, n4);
        assert_eq!(
            (r.unwrap().supported_chroma_mode(), finish_count(s)),
            (Some(SupportedChromaMode::Dc), 2)
        );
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
    for (sym, mode, coeff_uv_mode, dpcm) in [
        (
            0,
            SupportedChromaMode::Vertical,
            DPCM_VERTICAL_UV_MODE,
            DpcmDirection::Vertical,
        ),
        (
            1,
            SupportedChromaMode::Horizontal,
            DPCM_HORIZONTAL_UV_MODE,
            DpcmDirection::Horizontal,
        ),
    ] {
        let got = ChromaMode::dpcm(sym);
        assert_eq!(
            got,
            ChromaMode::Prediction {
                mode,
                coeff_uv_mode,
                dpcm: Some(dpcm)
            }
        );
        let combined = GeneralIntraBlockModes::from_luma_chroma_palette(luma, got, None);
        assert_eq!(
            (combined.chroma(), combined.supported_chroma_mode()),
            (Some(got), Some(mode))
        );
    }

    let p_alp = enc_seq(&[
        (S::CflIndex, CFL_EXPLICIT),
        (S::CflSign, 7),
        (S::CflAlpha { ctx: 5 }, 3),
        (S::CflAlpha { ctx: 5 }, 4),
    ]);
    let (mut wa, mut sa) = (wu(&p_alp), dec(&p_alp));
    let params = read_cfl_alphas(&mut wa, &mut sa, t_cfl, bs(B64), SB, SB).unwrap();
    assert_eq!(
        (params, finish_count(sa)),
        (
            CflParams::Explicit {
                alpha_u: 4,
                alpha_v: 5
            },
            4
        )
    );
    let (mut we, mut se) = (wu(&[]), dec(&[]));
    read_cfl_alphas(&mut we, &mut se, t_cfl, bs(B64), SB, SB).unwrap();
    assert!(se.finish().is_err());

    let u_ctx: Vec<_> = (0..=7)
        .filter(|&s| (s + 1) / 3 != CFL_SIGN_ZERO)
        .map(|s| (s, cfl_alpha_u_ctx((s + 1) / 3, (s + 1) % 3)))
        .collect();
    let v_ctx: Vec<_> = (0..=7)
        .filter(|&s| (s + 1) % 3 != CFL_SIGN_ZERO)
        .map(|s| (s, cfl_alpha_v_ctx((s + 1) / 3, (s + 1) % 3)))
        .collect();
    assert_eq!(u_ctx, [(2, 0), (3, 1), (4, 2), (5, 3), (6, 4), (7, 5)]);
    assert_eq!(v_ctx, [(0, 0), (1, 3), (3, 1), (4, 4), (6, 2), (7, 5)]);

    let read_ll = |bsize, inter, sym, fsc| {
        let b = bs(bsize);
        let sel = S::LosslessTxSize {
            size_group: lossless_tx_size_group(b),
            is_inter: usize::from(inter),
        };
        let p = enc_seq(&[(sel, sym)]);
        let (mut w_u, mut s) = (wu(&p), dec(&p));
        let tx = read_lossless_tx_size(&mut w_u, &mut s, b, fsc, true, inter).unwrap();
        (tx, s.symbol_count())
    };
    for (bsize, inter, sym, fsc, exp) in [
        (B16, false, 1, true, TX_16X16),
        (B16, false, 0, true, TX_4X4),
        (B16, true, 1, false, TX_16X16),
        (B64, false, 1, true, TX_32X32),
    ] {
        assert_eq!(read_ll(bsize, inter, sym, fsc), (exp, 1));
    }
    let (mut ws0, mut ss0) = (wu(&[]), dec(&[]));
    assert_eq!(
        read_lossless_luma_tx_size(&mut ws0, &mut ss0, bs(B16), false, true).unwrap(),
        TX_4X4
    );
    assert_eq!(ss0.symbol_count(), 0);
    for (i, &exp) in SIZE_GROUP.iter().enumerate() {
        let b = bs(i);
        assert_eq!(
            (cfl_mh_dir_size_group(b), lossless_tx_size_group(b)),
            (exp as usize, exp as usize)
        );
        let tx = lossless_max_tx_size(b);
        let exp_w = (NUM_4X4_BLOCKS_WIDE[i] as usize * 4).min(32);
        let exp_h = (NUM_4X4_BLOCKS_HIGH[i] as usize * 4).min(32);
        assert_eq!(
            (TX_WIDTH[tx] as usize, TX_HEIGHT[tx] as usize),
            (exp_w, exp_h)
        );
    }
    assert!(BlockSize::new(SIZE_GROUP.len()).is_err());
}
