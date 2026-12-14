// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use super::cdf::{TileCdfError, TileCdfPolicyInput, TileCdfSelector as S};
use super::*;
use crate::DecodeLimitThreshold;
use TilePayloadBoundaryError as E;
use splot_core::headers::tile_group::{TileGroupFraming, parse_tile_group_framing};
use splot_core::symbol::{SymbolDecoder, SymbolDecoderConfig};
use splot_core::types::ObuType;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

const MAX: fn(u64) -> DecodeLimitThreshold = DecodeLimitThreshold::Max;
type PlanRes<'a> = Result<DecodeTilePayloadPlan<'a>, E>;

fn g1() -> TileGridFacts<'static> {
    TileGridFacts::new(1, 1, &[0, 16], &[0, 8])
}
fn g2() -> TileGridFacts<'static> {
    TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8])
}
fn base_f() -> TileFrameFacts {
    TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false)
}
fn fr_at(p: &[u8], s: u32, e: u32) -> TileGroupFraming {
    parse_tile_group_framing(p, s, e, 1, false)
}
fn fr1(p: &[u8]) -> TileGroupFraming {
    fr_at(p, 0, 0)
}
fn inp_at<'a>(
    p: &'a [u8],
    off: u64,
    f: &'a TileGroupFraming,
    g: TileGridFacts<'a>,
    fr: TileFrameFacts,
    lim: DecodeLimits,
) -> TilePayloadBoundaryInput<'a, 'a> {
    TilePayloadBoundaryInput::new(p, ByteOffset::new(off), f, g, fr, lim)
}
fn plan_u<'a>(
    p: &'a [u8],
    f: &'a TileGroupFraming,
    g: TileGridFacts<'a>,
    fr: TileFrameFacts,
) -> PlanRes<'a> {
    plan_tile_payload_boundary(&inp_at(p, 256, f, g, fr, DecodeLimits::unlimited()))
}
fn plan_l<'a>(
    p: &'a [u8],
    f: &'a TileGroupFraming,
    g: TileGridFacts<'a>,
    lim: DecodeLimits,
) -> PlanRes<'a> {
    plan_tile_payload_boundary(&inp_at(p, 256, f, g, base_f(), lim))
}
fn plan_sc<'a>(
    i: &TilePayloadBoundaryInput<'a, '_>,
    sc: &mut TilePayloadScratch,
) -> DecodeTilePayloadPlan<'a> {
    plan_tile_payload_boundary_with_storage(i, &mut sc.work_units, &mut sc.tile_cdfs).unwrap()
}

#[test]
fn single_multi_tile_cdf_policy_and_continuation_scratch_reuse() {
    #[rustfmt::skip]
    const SEL0: S = S::DoSplit { plane_start: 0, ctx: 0 };
    let (p2, f2) = ([0x80, 0x00], fr1(&[0x80, 0x00]));
    let mut plan = plan_u(&p2, &f2, g1(), base_f()).unwrap();
    assert_eq!(plan.work_units().len(), 1);
    let (tb, u) = plan.tile_mut(0).unwrap();
    let sp0 = u.cdf().save_policy();
    eqs! {
        (u.tile_num(), u.mi_row_range(), u.mi_col_range(), tb) => (0, 0..8, 0..16, p2.as_slice());
        (u.tile_byte_span(), u.tile_size()) => (ByteSpan::new(ByteOffset::new(256), 2), 2);
        (u.cdf().update_mode(), sp0.copy_cdf, sp0.avg_cdf) => (CdfUpdateMode::Enabled, true, false);
    }
    let before = u
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(SEL0, |r| r.to_vec())
        .unwrap();
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled);
    let mut sym = SymbolDecoder::with_base_and_config(&p2, ByteOffset::new(256), cfg).unwrap();
    let tc = plan.work_units_mut()[0].cdf_mut().tile_cdfs_mut();
    tc.read_partition_entry_symbol(SEL0, &mut sym).unwrap();
    eqs! { before => splot_core::tables::cdf::DEFAULT_DO_SPLIT_CDF[0][0]; }
    ok! { tc.with_row_mut(SEL0, |r| r.to_vec()).unwrap() != before; plan.reaches_last_tile_group(); }
    let mut df = base_f();
    df.disable_cdf_update = true;
    let pf = base_f().with_cdf_policy(TileCdfPolicyInput::new(16, 1, true, true, 0));
    let sp = plan_u(&p2, &f2, g1(), pf).unwrap().work_units()[0]
        .cdf()
        .save_policy();
    let bad_pf = base_f().with_cdf_policy(TileCdfPolicyInput::new(16, 1, false, false, 2));
    eqs! {
        plan_u(&[0x80], &fr1(&[0x80]), g1(), df).unwrap().work_units()[0].cdf().update_mode() => CdfUpdateMode::Disabled;
        (sp.num_log2, sp.avg_cdf, sp.copy_cdf) => (0, true, false);
    }
    ok! { matches!(plan_u(&p2, &f2, g1(), bad_pf), Err(E::Cdf(TileCdfError::ContextUpdateTileOutOfRange { context_update_tile_id: 2, tile_count: 1 }))); }
    let (mp, mf) = ([0x00, 0x80, 0x00], fr_at(&[0x00, 0x80, 0x00], 0, 1));
    let mplan = plan_u(&mp, &mf, g2(), base_f()).unwrap();
    assert_eq!(mplan.work_units().len(), 2);
    for (i, cols, bs, off, copy) in [
        (0, 0..16, &[0x80][..], 257, true),
        (1, 16..32, &[0x00], 258, false),
    ] {
        let wu = &mplan.work_units()[i];
        eqs! {
            (wu.tile_num(), wu.mi_col_range(), mplan.resolved_tile_bytes(wu)) => (i as u32, cols, Some(bs));
            (wu.tile_byte_span(), wu.cdf().save_policy().copy_cdf) => (ByteSpan::new(ByteOffset::new(off), 1), copy);
        }
    }
    let mut st = TileCdfStorage::default();
    let low = Arc::clone(TileCdfStorage::defaults(&mut st.defaults, 0));
    ok! { Arc::ptr_eq(&low, TileCdfStorage::defaults(&mut st.defaults, 90)); }
    let high = TileCdfStorage::defaults(&mut st.defaults, 255);
    ok! { **high == FrameCdfSubset::default_for_base_q(255); *low == FrameCdfSubset::from_defaults(); }
    let ptr = Arc::as_ptr(high);
    let reset = TileCdfStorage::defaults(&mut st.defaults, 91);
    ok! { ptr == Arc::as_ptr(reset); **reset == FrameCdfSubset::default_for_base_q(91); }
    let init = Arc::new(FrameCdfSubset::from_defaults());
    let (f1, mut sc) = (fr1(&[0x80]), TilePayloadScratch::default());
    let f_init = base_f().with_initial_cdfs(Arc::clone(&init));
    let i1 = inp_at(&[0x80], 256, &f1, g1(), f_init, DecodeLimits::unlimited());
    let rc0 = Arc::strong_count(&init);
    let p_1 = plan_sc(&i1, &mut sc);
    let cdf_ptr = std::ptr::from_ref(p_1.work_units()[0].cdf().tile_cdfs());
    assert_eq!(Arc::strong_count(&init), rc0 + 1);
    p_1.retire_into(&mut sc);
    assert_eq!(Arc::strong_count(&init), rc0);
    let p_2 = plan_sc(&i1, &mut sc);
    eqs! { std::ptr::from_ref(p_2.work_units()[0].cdf().tile_cdfs()) => cdf_ptr; }
    let (pa, pb, fa, fb) = ([0x80], [0x00], fr_at(&[0x80], 0, 0), fr_at(&[0x00], 1, 1));
    let f_a = TileFrameFacts::new(ObuType::ClosedLoopKey, true, false, 42, false);
    let ia = inp_at(&pa, 17, &fa, g2(), f_a, DecodeLimits::unlimited());
    let ib = inp_at(&pb, 901, &fb, g2(), base_f(), DecodeLimits::unlimited());
    let mut c1 = plan_tile_payload_boundary(&ia).unwrap();
    let (c2, src) = (
        plan_tile_payload_boundary(&ib).unwrap(),
        SourceBytes::new(&pa, 17),
    );
    ok! { c1.uses_only(src); !c1.uses_only(SourceBytes::new(&pa, 18)); }
    c1.append_continuation(c2, &mut Vec::new()).unwrap();
    ok! { !c1.uses_only(src); }
    let (w0, w1) = (&c1.work_units()[0], &c1.work_units()[1]);
    eqs! {
        (c1.resolved_tile_bytes(w0), c1.resolved_tile_bytes(w1)) => (Some(&[0x80][..]), Some(&[0x00][..]));
        (w0.tile_byte_span().start.get(), w1.tile_byte_span().start.get()) => (17, 901);
    }
    let (mut s2, mut cptr) = (TilePayloadScratch::default(), std::ptr::null());
    for pass in 0..2 {
        let mut a = plan_sc(&ia, &mut s2);
        core::mem::swap(&mut s2.work_units, &mut s2.continuation_work_units);
        let b = plan_sc(&ib, &mut s2);
        if pass == 1 {
            assert_eq!(b.work_units.as_ptr(), cptr);
        }
        a.append_continuation(b, &mut s2.continuation_work_units)
            .unwrap();
        if pass == 0 {
            cptr = s2.continuation_work_units.as_ptr();
            a.retire_into(&mut s2);
        } else {
            assert_eq!(a.work_units.len(), 2);
        }
    }
    let mut grow = TilePayloadScratch::default();
    grow.work_units.reserve_exact(1);
    let mi = inp_at(&mp, 256, &mf, g2(), base_f(), DecodeLimits::unlimited());
    eqs! { plan_sc(&mi, &mut grow).work_units().len() => 2; }
}

#[test]
fn boundary_malformed_limits_admission_and_fuzz_safety() {
    use TilePayloadMalformed as M;
    use TilePayloadUnsupportedReason as U;
    #[rustfmt::skip]
    const BAD_GRIDS: [(&[u32], &[u32]); 5] = [
        (&[0], &[0, 8]), (&[0, 16], &[8, 8]), (&[0, 16], &[8, 0]), (&[4, 4], &[0, 8]), (&[16, 0], &[0, 8]),
    ];
    let (p2, f2, p1, f1) = ([0x80, 0x00], fr1(&[0x80, 0x00]), [0x80], fr1(&[0x80]));
    let (u, mp) = (DecodeLimits::unlimited, [0x00, 0x80, 0x80]);
    ok! {
        matches!(plan_u(&p2, &fr_at(&p2, 2, 1), g1(), base_f()), Err(E::Unsupported(u)) if u.reason() == U::MissingTileFramingRecords);
        matches!(plan_u(&p1, &fr_at(&p1, 1, 1), g1(), base_f()), Err(E::Malformed(M::InvalidTileGrid { tile_num: 1 })));
        matches!(plan_u(&[], &fr_at(&[], 0, 0), g1(), base_f()), Err(E::Malformed(M::FramingDefect(d))) if d.label() == "zero-size-tile");
        matches!(check_tile_range(&p1, 0, 0, 2), Err(E::Malformed(M::TileRangeOutOfBounds { tile_num: 0, tile_data_offset: 0, tile_size: 2, payload_len: 1 })));
        matches!(check_tile_range(&p1, 0, u64::MAX, 1), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.op() == Some(DecodeLimitOp::Add));
        matches!(plan_l(&p2, &f2, g1(), u().with_max_tile_payload_bytes(MAX(1))), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.actual() == Some(2));
        matches!(plan_l(&p2, &f2, g1(), u().with_max_tile_count(MAX(0))), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(1));
        plan_l(&p2, &f2, g1(), u().with_max_tile_payload_bytes(MAX(2)).with_max_tile_count(MAX(1))).is_ok();
        plan_l(&mp, &fr_at(&mp, 0, 1), g2(), u().with_max_tile_payload_bytes(MAX(1))).unwrap().work_units().len() == 2;
        matches!(plan_l(&p1, &fr_at(&p1, 1, 1), g2(), u().with_max_tile_count(MAX(1))), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(2));
    }
    let olk_f = TileFrameFacts::new(ObuType::OpenLoopKey, true, true, 0, false);
    let olk = plan_u(&p1, &f1, g1(), olk_f).unwrap();
    eqs! { (olk.work_units().len(), olk.resolved_tile_bytes(&olk.work_units()[0]), olk.reaches_last_tile_group()) => (1, Some(&p1[..]), true); }
    for (o, intra, rsn) in [
        (ObuType::Padding, true, U::NonClosedLoopKey),
        (ObuType::ClosedLoopKey, false, U::NonIntraFrame),
    ] {
        let fr = TileFrameFacts::new(o, intra, true, 0, false);
        ok! { matches!(plan_u(&p1, &f1, g1(), fr), Err(E::Unsupported(u)) if u.reason() == rsn && u.byte_offset() == ByteOffset::new(256) && !u.message().is_empty()); }
    }
    for (cs, rs) in BAD_GRIDS {
        let g = TileGridFacts::new(1, 1, cs, rs);
        ok! { matches!(plan_u(&p1, &f1, g, base_f()), Err(E::Malformed(M::InvalidTileGrid { tile_num: 0 }))); }
    }
    let m = DecodeLimitName::MaxTilePayloadBytes;
    for err in [
        checked_byte_offset(ByteOffset::new(u64::MAX), 1, m).unwrap_err(),
        checked_byte_span(ByteOffset::new(u64::MAX), 1, m).unwrap_err(),
    ] {
        ok! { err.name() == m && err.op() == Some(DecodeLimitOp::Add); }
    }
    for len in 0..=8usize {
        let p = vec![0x80; len];
        let _ = plan_u(&p, &fr1(&p), g1(), base_f());
    }
}
