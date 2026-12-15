// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::ops::Range;

use super::super::TileCoeffFrameFacts;
use super::super::cdf::{
    FrameCdfSubset, TileCdfPolicyInput, TileCdfSelector as S, TileCdfWorkUnitBoundary,
    tile_cdf_save_policy,
};
use super::tree_walk::{TileTraversalStorage, leaf_fn};
use super::*;
use crate::bitstream::tile_payload::encode_symbol_sequence;
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use crate::{DecodeLimitError, DecodeLimitThreshold};
use splot_core::segment::MAX_SEGMENTS;
use splot_core::span::{ByteOffset, ByteSpan};
use splot_core::symbol::{
    CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderCheckpoint, SymbolDecoderConfig,
};
use splot_core::tables::cdf::DEFAULT_Y_MODE_SET_CDF;

use PartitionTreeType as Tree;
use PartitionType as Part;
use TilePartitionLoopRestorationPlaneTool as LrTool;
use TilePartitionLoopRestorationState as LrState;
use TilePartitionTraversalUnsupported as Unsup;

const B4: usize = 0;
const B4X8: usize = 1;
const B8X4: usize = 2;
const B8: usize = 3;
const B16X8: usize = 5;
const B32: usize = 9;
const B64X32: usize = 11;
const B64: usize = 12;
const B128X64: usize = 14;
const B128: usize = 15;
const B32X8: usize = 22;
const EN: CdfUpdateMode = CdfUpdateMode::Enabled;
const DIS: CdfUpdateMode = CdfUpdateMode::Disabled;
const REG_64X32: S = S::RegionType { ctx: 3 };
const REG_32X32: S = S::RegionType { ctx: 2 };
const REG_32X16: S = S::RegionType { ctx: 1 };
#[rustfmt::skip]
const RECT_32X16: S = S::RectType { plane_start: 0, ctx: 8 };
#[rustfmt::skip]
const EXT_32X16: S = S::DoExtPartition { plane_start: 0, ctx: 8 };
#[rustfmt::skip]
const SPLIT_16X8: S = S::DoSplit { plane_start: 0, ctx: 4 };

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

#[derive(Clone, Copy)]
struct CapturedLeaf {
    fr: DecodeBlockFrontier,
    n: u64,
    cp: SymbolDecoderCheckpoint,
}
type SbRun<'p> = (Vec<CapturedLeaf>, GeneralIntraPartitionTreeOutput<'p>);
type SbRes<'p> = Result<SbRun<'p>, GeneralIntraTreeWalkError>;

fn bs(i: usize) -> BlockSize {
    BlockSize::new(i).unwrap()
}
fn do_split(ctx: usize) -> S {
    S::DoSplit {
        plane_start: 0,
        ctx,
    }
}
fn sym_at(p: &[u8], off: ByteOffset, m: CdfUpdateMode) -> SymbolDecoder<'_> {
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(m);
    SymbolDecoder::with_base_and_config(p, off, cfg).unwrap()
}
fn context_of(sz: usize, sb: usize) -> TileMiSizeState {
    let mut s = TileMiSizeState::new_for_tile(0..sz, 0..sz, bs(sb)).unwrap();
    s.visit_region(0..sz, &(0..sz), |l| l.fill(63), |_| {});
    s
}
fn frame(sb: usize) -> TilePartitionFrameFacts {
    let ff = PartitionFeatureFlags::new(true, true);
    TilePartitionFrameFacts::new(
        64,
        64,
        sb,
        3,
        true,
        true,
        true,
        false,
        false,
        false,
        LrState::NoSyntax,
        ff,
        4,
    )
    .unwrap()
}
fn luma_lr(t: LrTool, on: bool, u: usize) -> LrState {
    let (ts, f, us) = (
        [t, LrTool::None, LrTool::None],
        [on, false, false],
        [u, 0, 0],
    );
    LrState::Frame(TilePartitionLoopRestorationFrameState::new(ts, f, us))
}
fn chroma_lr(t: LrTool, u: usize) -> LrState {
    let (ts, f, us) = (
        [LrTool::None, t, LrTool::None],
        [false, true, false],
        [0, u, 0],
    );
    LrState::Frame(TilePartitionLoopRestorationFrameState::new(ts, f, us))
}
fn wn_lr(u: usize) -> LrState {
    luma_lr(LrTool::WienerNs, true, u)
}
fn with_lr(sb: usize, lr: LrState) -> TilePartitionFrameFacts {
    let mut f = frame(sb);
    f.loop_restoration = lr;
    f
}
fn lr_row(wu: &mut DecodeTileWorkUnit, row: S) -> [u16; 3] {
    wu.cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(row, |c| [c[0], c[1], c[2]])
        .unwrap()
}

pub(crate) fn make_work_unit(payload: &[u8], update_mode: CdfUpdateMode) -> DecodeTileWorkUnit {
    make_work_unit_at(payload, update_mode, 0..64, 0..64)
}

pub(crate) fn make_work_unit_at(
    payload: &[u8],
    update_mode: CdfUpdateMode,
    mi_row_range: Range<u32>,
    mi_col_range: Range<u32>,
) -> DecodeTileWorkUnit {
    let save = tile_cdf_save_policy(TileCdfPolicyInput::single_tile_default(), 0).unwrap();
    let coeff = TileCoeffFrameFacts {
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
        base_q_idx: 0,
    };
    let cdfs = std::sync::Arc::new(FrameCdfSubset::from_defaults());
    DecodeTileWorkUnit {
        tile_num: 0,
        mi_row_range,
        mi_col_range,
        payload_index: 0,
        tile_byte_span: ByteSpan::new(ByteOffset::new(128), payload.len() as u64),
        coeff_frame_facts: coeff,
        cdf: TileCdfWorkUnitBoundary::new(update_mode, save, cdfs),
        bru_tile_active: None,
        #[cfg(feature = "block-evidence")]
        entropy_transform: None,
    }
}

fn run_first_sb<'p>(
    pay: &'p [u8],
    wu: &mut DecodeTileWorkUnit,
    f: TilePartitionFrameFacts,
    lim: DecodeLimits,
) -> SbRes<'p> {
    let (rr, cr) = (wu.mi_row_range(), wu.mi_col_range());
    let rows = rr.start as usize..(rr.end as usize).min(f.mi_rows);
    let cols = cr.start as usize..(cr.end as usize).min(f.mi_cols);
    let mut mi = TileMiSizeState::new_for_tile(rows, cols, f.sb_size()).unwrap();
    let stor = TileTraversalStorage::default();
    let mut cur = GeneralIntraPartitionTreeCursor::new_with_bytes(wu, pay, f, lim, stor)?;
    let mut fs = Vec::new();
    let mut on_leaf = leaf_fn(|_, syms, fr, _| {
        let (n, cp) = (syms.symbol_count(), syms.checkpoint());
        fs.push(CapturedLeaf { fr: *fr, n, cp });
        let l = if fr.is_chroma_part() {
            GeneralIntraLeafMode::chroma(0)
        } else {
            let m = MrlSelection::Disabled;
            GeneralIntraLeafMode::luma(IntraJointMode::DC, IntraYMode::Dc, 0, 0, m).with_uv(0)
        };
        Ok((l, ()))
    });
    cur.decode_next_superblock_with_publication(wu, &mut mi, &mut on_leaf, &mut |_, ()| {})?;
    Ok((fs, cur.into_output()))
}
fn run_wu<'p>(p: &'p [u8], wu: &mut DecodeTileWorkUnit, f: TilePartitionFrameFacts) -> SbRes<'p> {
    run_first_sb(p, wu, f, DecodeLimits::DEFAULT)
}
fn run_sb(p: &[u8], m: CdfUpdateMode, f: TilePartitionFrameFacts) -> SbRun<'_> {
    run_wu(p, &mut make_work_unit(p, m), f).unwrap()
}
fn assert_step_limit(err: &GeneralIntraTreeWalkError, actual: u64) {
    ok! { matches!(err, GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::Limit(DecodeLimitError::LimitExceeded { check })) if check.name() == DecodeLimitName::MaxTilePartitionSteps && check.actual() == actual); }
}
fn assert_cursor_unsup(f: TilePartitionFrameFacts, exp: Unsup) {
    let p = [0x00, 0x80];
    let wu = make_work_unit(&p, EN);
    let before = wu.cdf().tile_cdfs().clone();
    let stor = TileTraversalStorage::default();
    let r =
        GeneralIntraPartitionTreeCursor::new_with_bytes(&wu, &p, f, DecodeLimits::DEFAULT, stor);
    ok! { matches!(r.err().unwrap(), TilePartitionTraversalError::Unsupported(a) if a == exp); wu.cdf().tile_cdfs() == &before; }
}
fn root_call(b: usize) -> TilePartitionCall {
    TilePartitionCall::root(0, 0, bs(b), true)
}
fn ext_child(b: usize, par: usize, tree: Tree, ok: bool) -> TilePartitionCall {
    TilePartitionCall::child(0, 0, bs(b), Some(bs(par)), false, true, tree, ok, false)
}
fn children_of(
    call: TilePartitionCall,
    part: Part,
    f: &TilePartitionFrameFacts,
    inherited: bool,
) -> Vec<(TilePartitionCall, ChromaRefGeometry)> {
    let sub = valid_subsize(part, call.b_size).unwrap();
    let ch = child_calls(call, call.own_chroma_ref(), part, sub, f, inherited).unwrap();
    ch.as_slice()
        .iter()
        .copied()
        .zip(ch.chroma_refs().iter().copied())
        .collect()
}
fn walk_edge_sb(ext: bool, p: &[u8]) -> SbRun<'_> {
    let mut f = frame(B64);
    (
        f.mi_rows,
        f.mi_cols,
        f.frame_is_intra,
        f.enable_extended_sdp,
    ) = (2, 8, false, ext);
    run_sb(p, DIS, f)
}
fn assert_walk_end(out: &mut GeneralIntraPartitionTreeOutput<'_>, n: usize) {
    assert_eq!(out.symbols.symbol_count(), n as u64);
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let v = cdfs
        .with_row_mut(S::DeltaQ, |r| out.symbols.read_symbol_u16(r).unwrap())
        .unwrap();
    assert_eq!(v.get(), 2);
}
fn shape(l: &CapturedLeaf) -> (u64, usize, usize, bool) {
    (l.n, l.fr.c, l.fr.b_size.index(), l.fr.intra_region)
}
fn dq_term(syms: &[(S, u8)]) -> Vec<u8> {
    let mut s = syms.to_vec();
    s.push((S::DeltaQ, 2));
    encode_symbol_sequence(&s)
}
fn walk_bru(act: bool, p: &[u8]) -> SbRun<'_> {
    let mut wu = make_work_unit(p, DIS);
    let mut f = frame(B32);
    (wu.bru_tile_active, f.frame_is_intra, f.enable_extended_sdp) = (Some(act), false, true);
    run_wu(p, &mut wu, f).unwrap()
}

fn walk_edge_dq(ext: bool, syms: &[(S, u8)]) -> Vec<CapturedLeaf> {
    let pay = dq_term(syms);
    let (ls, mut out) = walk_edge_sb(ext, &pay);
    assert_walk_end(&mut out, syms.len());
    ls
}
fn walk_bru_dq(act: bool, syms: &[(S, u8)]) -> Vec<CapturedLeaf> {
    let pay = dq_term(syms);
    let (ls, mut out) = walk_bru(act, &pay);
    assert_walk_end(&mut out, syms.len());
    ls
}

#[test]
fn walk_reads_intra_region_type_then_luma_tree_then_chroma_block() {
    #[rustfmt::skip]
    const SYMS: [(S, u8); 5] = [
        (REG_64X32, INTRA_REGION), (RECT_32X16, 1), (EXT_32X16, 0), (SPLIT_16X8, 0), (SPLIT_16X8, 0),
    ];
    let ls = walk_edge_dq(true, &SYMS);
    eqs! {
        ls.iter().map(shape).collect::<Vec<_>>() => [(4, 0, B16X8, true), (5, 4, B16X8, true), (5, 0, B64X32, true)];
        (ls[0].fr.part, ls[1].fr.part, ls[2].fr.is_chroma_part()) => (DecodeBlockPart::LumaPart, DecodeBlockPart::LumaPart, true);
    }
}
#[test]
fn bru_inactive_superblock_reads_mode_then_infers_partition_none() {
    let ls = walk_bru_dq(true, &[(S::BruMode, 0)]);
    eqs! { (ls.len(), ls[0].n, ls[0].fr.b_size.index(), ls[0].fr.bru_active()) => (1, 1, B32, false); }
}
#[test]
fn bru_active_superblock_reads_its_partition() {
    let ls = walk_bru_dq(true, &[(S::BruMode, 2), (do_split(8), 0)]);
    eqs! { (ls.len(), ls[0].n, ls[0].fr.bru_active()) => (1, 2, true); }
}
#[test]
fn inactive_bru_tile_reads_no_mode_symbol() {
    let ls = walk_bru_dq(false, &[]);
    eqs! { (ls[0].n, ls[0].fr.bru_active()) => (0, false); }
}
#[test]
fn frame_level_lr_symbol_precedes_partition_read() {
    let p = [0, 0, 0x80];
    let pc = luma_lr(LrTool::PcWiener, false, 256);
    for (lr, row) in [(wn_lr(256), S::UseWienerNs), (pc, S::UsePcWiener)] {
        let mut wu = make_work_unit(&p, EN);
        let before = lr_row(&mut wu, row);
        let (fs, out) = run_wu(&p, &mut wu, with_lr(B32, lr)).unwrap();
        eqs! { (fs.len(), fs[0].n, fs[0].cp) => (1, 2, out.symbols.checkpoint()); }
        assert_ne!(lr_row(&mut wu, row), before);
    }
}
#[test]
fn switchable_luma_selection_controls_current_source_output() {
    const F0: S = S::FlexRestorationType { tool: 0, plane: 0 };
    const F1: S = S::FlexRestorationType { tool: 1, plane: 0 };
    #[rustfmt::skip]
    type LrCase<'a> = (&'a [(S, u8)], LrUnitRestorationType, u64, bool);
    const CASES: [LrCase<'_>; 3] = [
        (&[(F0, 1)], LrUnitRestorationType::None, 1, false),
        (
            &[(F0, 0), (F1, 1)],
            LrUnitRestorationType::PcWiener,
            2,
            true,
        ),
        (
            &[(F0, 0), (F1, 0)],
            LrUnitRestorationType::WienerNonsep,
            2,
            true,
        ),
    ];
    for (base, exp_t, exp_n, rd2) in CASES {
        let mut seq = base.to_vec();
        seq.push((do_split(8), 0));
        let p = encode_symbol_sequence(&seq);
        let mut wu = make_work_unit(&p, EN);
        let (b0, b1) = (lr_row(&mut wu, F0), lr_row(&mut wu, F1));
        let f = with_lr(B32, luma_lr(LrTool::Switchable, true, 256));
        let (fs, out) = run_wu(&p, &mut wu, f).unwrap();
        let blks = &out.storage.active_source_blocks;
        eqs! {
            (fs[0].n, out.symbols.symbol_count()) => (exp_n + 1, exp_n + 1);
            blks.is_empty() => !exp_t.is_active();
            (lr_row(&mut wu, F0) != b0, lr_row(&mut wu, F1) != b1) => (true, rd2);
        }
        assert!(blks.iter().all(|b| b.restoration_type == exp_t));
    }
}
#[test]
fn switchable_luma_without_frame_filter_reads_unit_wiener_filter() {
    let mut t = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(DIS);
    let mut enc = SymbolEncoder::with_config(cfg);
    for tool in 0..2 {
        let s = S::FlexRestorationType { tool, plane: 0 };
        t.with_row_mut(s, |r| enc.write_symbol_u16(r, Symbol::new(0)).unwrap())
            .unwrap();
    }
    enc.write_literal(1, 1).unwrap();
    let pay = enc.finish().unwrap().into_bytes();
    let (_, out) = run_sb(
        &pay,
        DIS,
        with_lr(B32, luma_lr(LrTool::Switchable, false, 256)),
    );
    let f = &out.storage.unit_filters[0];
    let blks = &out.storage.active_source_blocks;
    eqs! { (out.symbols.symbol_count(), out.storage.unit_filters.len(), f.plane, f.unit_row, f.unit_col) => (4, 1, 0, 0, 0); }
    assert!(blks.iter().all(|b| b.unit_filter_index == Some(0)));
}
#[test]
fn switchable_lr_rejects_chroma_before_symbol_read() {
    assert_cursor_unsup(
        with_lr(B32, chroma_lr(LrTool::Switchable, 128)),
        Unsup::ReadLoopRestoration,
    );
}
#[test]
fn inactive_frame_level_wiener_ns_advances_current_cursor_without_source_output() {
    let (fs, out) = run_sb(&[0x00, 0x80], EN, with_lr(B32, wn_lr(256)));
    eqs! { (fs[0].n, out.symbols.symbol_count()) => (2, 2); }
    ok! { out.symbols.consumed_bits().get() > 0; out.storage.active_source_blocks.is_empty(); out.storage.unit_filters.is_empty(); }
}
#[test]
fn current_cursor_retains_active_frame_level_wiener_ns_source_blocks() {
    let (_, out) = run_sb(&[0xFF, 0x00, 0x80], EN, with_lr(B32, wn_lr(256)));
    let b = &out.storage.active_source_blocks[0];
    eqs! {
        out.storage.active_source_blocks.len() => 5;
        (b.restoration_type, b.plane, b.unit_row, b.unit_col, b.unit_filter_index) => (LrUnitRestorationType::WienerNonsep, 0, 0, 0, None);
        (b.tile_mi_row_start, b.tile_mi_row_end, b.tile_mi_col_end, b.x, b.y, b.width, b.height) => (0, 64, 64, 0, 0, 256, 56);
        (b.luma_start_x, b.luma_end_x, b.luma_start_y, b.luma_end_y, b.luma_stripe_start_y, b.luma_stripe_end_y) => (0, 255, 0, 255, 0, 55);
    }
}
#[test]
fn wiener_ns_unit_filter_reads_use_bank_for_merged_units_after_bank_growth() {
    let (mut cdfs, mut st) = (
        FrameCdfSubset::from_defaults().tile_copy(),
        WienerNsUnitFilterState::default(),
    );
    let (zeros, ones) = ([0; 2048], [0xFF; 32]);
    for exp in 1..=2 {
        let mut s = sym_at(&zeros, ByteOffset::new(0), DIS);
        read_wiener_ns_unit_filter(1, &mut cdfs, &mut s, &mut st).unwrap();
        assert_eq!(st.bank_size[1], exp);
    }
    let mut sym = sym_at(&ones, ByteOffset::new(0), DIS);
    let before = sym.symbol_count();
    read_wiener_ns_unit_filter(1, &mut cdfs, &mut sym, &mut st).unwrap();
    eqs! { (sym.symbol_count() - before, st.bank_size[1]) => (2, 2); }
}
#[test]
fn active_lr_source_blocks_track_stripe_bounds() {
    let (_, out) = run_sb(&[0xFF, 0x00, 0x80], EN, with_lr(B64, wn_lr(256)));
    let blks = &out.storage.active_source_blocks;
    let b = blks.iter().find(|b| b.y == 56 && b.x == 0).unwrap();
    eqs! { blks.len() => 5; (b.y, b.luma_stripe_start_y, b.luma_stripe_end_y) => (56, 56, 119); }
}
#[test]
fn active_lr_source_bounds_clamp_to_tile_when_loopfilters_across_tiles_disabled() {
    let p = [0xFF, 0, 0x80];
    let mut wu = make_work_unit_at(&p, EN, 0..32, 0..32);
    let mut f = with_lr(B32, wn_lr(256));
    f.disable_loopfilters_across_tiles = true;
    let (_, out) = run_wu(&p, &mut wu, f).unwrap();
    let b = &out.storage.active_source_blocks[0];
    eqs! { (out.storage.active_source_blocks.len(), b.luma_end_x, b.luma_end_y) => (3, 127, 127); }
}
#[test]
fn current_cursor_honors_zero_step_limit_before_lr_symbol() {
    let p = [0, 0x80];
    let mut wu = make_work_unit(&p, EN);
    let before = wu.cdf().tile_cdfs().clone();
    let lim = DecodeLimits::unlimited().with_max_tile_partition_steps(DecodeLimitThreshold::Max(0));
    let err = run_first_sb(&p, &mut wu, with_lr(B32, wn_lr(256)), lim)
        .err()
        .unwrap();
    assert_step_limit(&err, 1);
    assert_eq!(wu.cdf().tile_cdfs(), &before);
}
#[test]
fn current_cursor_retains_sdp_chroma_lr_source_blocks() {
    let p = encode_symbol_sequence(&[(do_split(12), 0), (S::UseWienerNs, 1)]);
    let mut f = with_lr(B64, chroma_lr(LrTool::WienerNs, 256));
    f.enable_sdp = true;
    let blks = &run_sb(&p, EN, f).1.storage.active_source_blocks;
    assert!(!blks.is_empty() && blks.iter().all(|b| b.plane == 1));
}
#[test]
fn current_cursor_advances_every_covered_inactive_wiener_ns_unit() {
    let (fs, out) = run_sb(&[0; 12], EN, with_lr(B128, wn_lr(64)));
    eqs! { (fs[0].n, out.symbols.symbol_count()) => (5, 5); }
    ok! { out.storage.active_source_blocks.is_empty(); }
}
#[test]
fn frame_level_wiener_ns_rejects_invalid_unit_size_before_partition_read() {
    let p = [0, 0x80];
    let err = run_wu(&p, &mut make_work_unit(&p, EN), with_lr(B32, wn_lr(0)))
        .err()
        .unwrap();
    ok! { matches!(err, GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::InvalidLoopRestorationUnitSize { plane: 0, unit_size: 0 })); }
}

#[test]
fn geometry_sdp_bounds_and_child_order() {
    #[rustfmt::skip]
    type ChildPos<'a> = (Part, usize, &'a [(usize, usize)]);
    const CHILD_POS: [ChildPos<'_>; 9] = [
        (Part::Horz, B32, &[(0, 0), (4, 0)]),
        (Part::Vert, B32, &[(0, 0), (0, 4)]),
        (Part::Split, B128, &[(0, 0), (0, 16), (16, 0), (16, 16)]),
        (Part::Horz3, B32, &[(0, 0), (2, 0), (2, 4), (6, 0)]),
        (Part::Vert3, B32, &[(0, 0), (0, 2), (4, 2), (0, 6)]),
        (Part::Horz4A, B32, &[(0, 0), (1, 0), (3, 0), (7, 0)]),
        (Part::Horz4B, B32, &[(0, 0), (1, 0), (5, 0), (7, 0)]),
        (Part::Vert4A, B32, &[(0, 0), (0, 1), (0, 3), (0, 7)]),
        (Part::Vert4B, B32, &[(0, 0), (0, 1), (0, 5), (0, 7)]),
    ];
    #[rustfmt::skip]
    const AVAIL: [(usize, usize, bool, bool); 4] = [
        (16, 16, false, false), (16, 20, false, true), (20, 16, true, false), (20, 20, true, true),
    ];
    let (r64, f64) = (root_call(B64), frame(B64));
    let geom = r64.chroma_ref(ChromaRefGeometry::new(4, 4, bs(B32)));
    eqs! { (geom.row, geom.col, geom.size.index()) => (0, 0, B64); }
    for (ch, inherited) in children_of(r64, Part::Horz, &f64, true) {
        let cg = ch.chroma_ref(inherited);
        eqs! { (cg.row, cg.col, cg.size.index()) => (0, 0, B64); }
    }
    let mix = TilePartitionCall::child(
        30,
        184,
        bs(B4X8),
        Some(bs(B32X8)),
        true,
        false,
        Tree::Shared,
        true,
        false,
    );
    let cref = mix.chroma_ref(ChromaRefGeometry::new(28, 184, bs(B32X8)));
    let fr = decode_block_frontier(mix, cref, &f64, mix.b_size, true, DecodeBlockPart::Shared);
    assert!(fr.shared_mixed_chroma_ref_forces_inter());
    let (lr, cr) = (
        r64.with_tree_type(Tree::LumaPart),
        r64.with_tree_type(Tree::ChromaPart),
    );
    for (cp, exp) in [(Part::Horz, true), (Part::Vert, false)] {
        let mut s = SdpPartitionState::default();
        ok! { s.record_partition(&f64, lr, Part::Horz4A); s.record_partition(&f64, cr, cp) == exp; }
    }
    for part in [Part::None, Part::Horz] {
        let mut s = SdpPartitionState::default();
        ok! { s.record_partition(&f64, lr, part); s.forced_chroma_partition(&f64, cr) == Some(part); }
    }
    let (mut s1, mut s2) = (SdpPartitionState::default(), SdpPartitionState::default());
    let mut inter = f64;
    s1.record_partition(&f64, lr, Part::Split);
    s2.record_partition(&f64, lr, Part::None);
    inter.frame_is_intra = false;
    let cr128 = root_call(B128).with_tree_type(Tree::ChromaPart);
    eqs! {
        s1.forced_chroma_partition(&f64, cr) => None;
        (s2.forced_chroma_partition(&f64, lr), s2.forced_chroma_partition(&f64, cr128), s2.forced_chroma_partition(&inter, cr)) => (None, None, None);
    }
    let no_cfl = children_of(cr.with_cfl_allowed_in_sdp(false), Part::Vert, &f64, false);
    assert!(no_cfl.iter().all(|(c, _)| !c.cfl_allowed_in_sdp()));
    for (part, b, exp) in CHILD_POS {
        let ch = children_of(root_call(b), part, &frame(b), false);
        let pos: Vec<_> = ch.into_iter().map(|(c, _)| (c.r(), c.c())).collect();
        assert_eq!(pos.as_slice(), exp);
    }
    let bnd = TilePartitionBounds::new(16..80, 16..80);
    for (row, col, up, left) in AVAIL {
        let call = TilePartitionCall::root(row, col, bs(B32), true);
        eqs! { (bnd.avail_u(call), bnd.avail_l(call)) => (up, left); }
    }
    let decide =
        |call, facts, wu: &DecodeTileWorkUnit, ctx: &TileMiSizeState, s: &mut SymbolDecoder<'_>| {
            let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
            let b = TilePartitionBounds::from_work_unit(wu);
            read_frontier_partition_decision(call, facts, b, ctx, None, &mut cdfs, s).unwrap()
        };
    let (p1, p2) = ([0xFF, 0xFF], [0xFF, 0, 0x80]);
    let wu1 = make_work_unit(&p1, EN);
    let wu2 = make_work_unit_at(&p2, EN, 16..160, 16..160);
    let (mut ef, mut f256) = (frame(B32), frame(B128));
    (ef.mi_cols, f256.mi_rows, f256.mi_cols) = (4, 256, 256);
    let mut sym1 = sym_at(&p1, wu1.tile_byte_span().start, EN);
    let mut sym2 = sym_at(&p2, wu2.tile_byte_span().start, EN);
    eqs! {
        (decide(root_call(B32), ef, &wu1, &context_of(64, B64), &mut sym1), sym1.symbol_count()) => (Part::Vert, 0);
        decide(TilePartitionCall::root(16, 16, bs(B128), true), f256, &wu2, &context_of(256, B128), &mut sym2) => Part::Split;
        (partition_cdf_plane(Tree::Shared), partition_cdf_plane(Tree::LumaPart), partition_cdf_plane(Tree::ChromaPart)) => (0, 0, 1);
    }
    ok! {
        matches!(checked_add("r", usize::MAX, 1).unwrap_err(), TilePartitionTraversalError::CoordinateOverflow { coordinate: "r", base: usize::MAX, offset: 1 });
        matches!(checked_scaled_add("c", 0, usize::MAX, 2).unwrap_err(), TilePartitionTraversalError::CoordinateOffsetOverflow { coordinate: "c", left: usize::MAX, right: 2 });
        matches!(valid_subsize(Part::Vert, bs(B4X8)).unwrap_err(), TilePartitionTraversalError::InvalidPartitionSubsize { partition: Part::Vert, b_size: B4X8 });
    }
}

#[test]
fn cursor_extended_sdp_bru_lr_gates_and_limits() {
    #[rustfmt::skip]
    const PART_OK: [(Part, bool); 10] = [
        (Part::Horz, true), (Part::Vert, true), (Part::Horz3, true), (Part::Vert3, true),
        (Part::None, false), (Part::Split, false), (Part::Horz4A, false), (Part::Horz4B, false),
        (Part::Vert4A, false), (Part::Vert4B, false),
    ];
    #[rustfmt::skip]
    const MIX_S: [(S, u8); 9] = [
        (REG_64X32, MIXED_REGION), (REG_32X32, MIXED_REGION), (RECT_32X16, 1), (EXT_32X16, 0),
        (REG_32X16, MIXED_REGION), (REG_32X16, MIXED_REGION), (SPLIT_16X8, 0),
        (REG_32X16, MIXED_REGION), (SPLIT_16X8, 0),
    ];
    #[rustfmt::skip]
    const NO_S: [(S, u8); 4] = [(RECT_32X16, 1), (EXT_32X16, 0), (SPLIT_16X8, 0), (SPLIT_16X8, 0)];
    let (fs, mut out) = run_sb(&[0, 0x80], EN, frame(B32));
    let (c, f) = (&fs[0], fs[0].fr);
    eqs! {
        (fs.len(), f.r, f.c, f.b_size.index(), c.n, c.cp.symbol_count) => (1, 0, 0, B32, 1, 1);
        c.cp => out.symbols.checkpoint();
        (out.symbols.read_symbol_u16(&mut DEFAULT_Y_MODE_SET_CDF.clone()).unwrap().get(), out.symbols.symbol_count()) => (0, 2);
    }
    let f4 = run_sb(&[0x80], EN, frame(B4)).0;
    eqs! { (f4.len(), f4[0].fr.b_size.index(), f4[0].fr.chroma_offset, f4[0].fr.has_chroma) => (1, B4, true, true); }
    let (r128, mut f_sdp, mut f_ext) = (root_call(B128), frame(B128), frame(B128));
    let (mut f_rsdp, mut f_iesdp) = (frame(B64), frame(B32));
    (
        f_sdp.enable_sdp,
        f_ext.enable_extended_sdp,
        f_ext.frame_is_intra,
    ) = (true, true, false);
    (f_rsdp.enable_sdp, f_iesdp.enable_extended_sdp) = (true, true);
    let c0 = children_of(r128, Part::Split, &f_sdp, false)[0].0;
    let ce = children_of(r128, Part::Split, &f_ext, false)[0].0;
    let can_read = should_read_extended_sdp_region_type;
    ok! {
        c0.b_size.index() == B64 && is_intra_sdp_shared_root(&f_sdp, c0);
        ce.b_size.index() == B64 && ce.extended_sdp_allowed() && can_read(&f_ext, ce, Part::Horz, true);
    }
    let (fl, ol) = run_sb(&[0, 0x80], EN, f_rsdp);
    let (fi, oi) = run_sb(&[0, 0x80], EN, f_iesdp);
    eqs! {
        (fl[0].fr.b_size.index(), fl[0].fr.has_chroma, ol.symbols.symbol_count()) => (B64, false, 1);
        (fi[0].fr.b_size.index(), oi.symbols.symbol_count()) => (B32, 1);
    }
    let c32_64 = ext_child(B32, B64, Tree::Shared, true);
    let c32_128 = ext_child(B32, B128, Tree::Shared, true);
    for (sb, mut call, part, bru, reg, exp) in [
        (B32, root_call(B32), Part::Horz, true, MIXED_REGION, 0),
        (B64, c32_64, Part::Horz, true, MIXED_REGION, 1),
        (B128, c32_128, Part::Vert, false, INTRA_REGION, 0),
    ] {
        let p = encode_symbol_sequence(&[(REG_32X32, reg)]);
        let mut sym = sym_at(&p, ByteOffset::new(0), DIS);
        let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
        let mut facts = frame(sb);
        (facts.enable_extended_sdp, facts.frame_is_intra) = (true, false);
        let u = read_extended_sdp_region_type(&facts, &mut call, part, bru, &mut cdfs, &mut sym)
            .unwrap();
        eqs! { (u, call.tree_type(), call.intra_region(), sym.symbol_count()) => (false, Tree::Shared, false, exp); }
    }
    for (p, exp) in PART_OK {
        assert_eq!(can_read(&f_ext, c32_128, p, true), exp);
    }
    let (mut intra_f, mut off_f) = (f_ext, f_ext);
    (intra_f.frame_is_intra, off_f.enable_extended_sdp) = (true, false);
    ok! {
        !can_read(&f_ext, c32_128, Part::Horz, false); !can_read(&f_ext, r128, Part::Horz, true);
        !can_read(&f_ext, ext_child(B32, B128, Tree::LumaPart, true), Part::Horz, true);
        !can_read(&f_ext, ext_child(B32, B128, Tree::Shared, false), Part::Horz, true);
        !can_read(&intra_f, c32_128, Part::Horz, true); !can_read(&off_f, c32_128, Part::Horz, true);
    }
    for (sz, exp) in [(B8, true), (B64, true), (B8X4, false), (B128X64, false)] {
        let ch = ext_child(sz, B128, Tree::Shared, true);
        assert_eq!(can_read(&f_ext, ch, Part::Vert, true), exp);
    }
    let lm = walk_edge_dq(true, &MIX_S);
    eqs! { lm.iter().map(shape).collect::<Vec<_>>() => [(7, 0, B16X8, false), (9, 4, B16X8, false)]; }
    assert!(lm.iter().all(|l| l.fr.part == DecodeBlockPart::Shared));
    let ln = walk_edge_dq(false, &NO_S);
    eqs! { ln.iter().map(shape).collect::<Vec<_>>() => [(3, 0, B16X8, false), (4, 4, B16X8, false)]; }
    let (le, oe) = walk_edge_sb(true, &[]);
    let ls = walk_bru_dq(true, &[(S::BruMode, 1)]);
    let (_, ob) = walk_bru(true, &[]);
    ok! {
        le[0].n >= 1 && oe.symbols.exit_symbol().is_err(); !ls[0].fr.bru_active();
        ob.symbols.symbol_count() >= 1 && ob.symbols.exit_symbol().is_err();
    }
    assert_cursor_unsup(
        with_lr(B32, LrState::UnsupportedReadLrSyntax),
        Unsup::ReadLoopRestoration,
    );
    let p3 = [0, 0, 0x80];
    let mut wu_bad = make_work_unit(&p3, EN);
    wu_bad
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(S::UseWienerNs, |r| r[1] = u16::MAX)
        .unwrap();
    let e_lr = run_wu(&p3, &mut wu_bad, with_lr(B32, wn_lr(256)))
        .err()
        .unwrap();
    ok! { matches!(e_lr, GeneralIntraTreeWalkError::Traversal(TilePartitionTraversalError::LoopRestorationSymbol(splot_core::Error::InvalidSymbolCdf { .. }))); }
    let f_pc = with_lr(B32, luma_lr(LrTool::PcWiener, false, 256));
    let pc_b = &run_sb(&[0xFF, 0, 0x80], EN, f_pc)
        .1
        .storage
        .active_source_blocks;
    ok! { pc_b.len() == 5 && pc_b.iter().all(|b| b.restoration_type == LrUnitRestorationType::PcWiener); }
    let p_dis = [0, 0x80];
    let mut wu_dis = make_work_unit(&p_dis, DIS);
    let before = wu_dis.cdf().tile_cdfs().clone();
    eqs! { (run_wu(&p_dis, &mut wu_dis, frame(B32)).unwrap().1.symbols.symbol_count(), wu_dis.cdf().tile_cdfs()) => (1, &before); }
    let wu_ok = make_work_unit(&p_dis, EN);
    for (ext, intra) in [(true, false), (false, false)] {
        let mut f_ok = frame(B32);
        (f_ok.enable_extended_sdp, f_ok.frame_is_intra) = (ext, intra);
        let stor = TileTraversalStorage::default();
        ok! { GeneralIntraPartitionTreeCursor::new_with_bytes(&wu_ok, &p_dis, f_ok, DecodeLimits::DEFAULT, stor).is_ok(); }
    }
    let (p_lim, max) = ([0xFF, 0, 0x80], DecodeLimitThreshold::Max);
    let lim1 = DecodeLimits::unlimited().with_max_tile_partition_steps(max(1));
    let e1 = run_first_sb(&p_lim, &mut make_work_unit(&p_lim, EN), frame(B32), lim1)
        .err()
        .unwrap();
    assert_step_limit(&e1, 2);
    let lim2 = DecodeLimits::unlimited()
        .with_max_tile_count(max(1))
        .with_max_tile_partition_steps(max(64));
    ok! { run_first_sb(&p_lim, &mut make_work_unit(&p_lim, EN), frame(B32), lim2).unwrap().0.len() > 1; }
}
