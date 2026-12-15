// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::{DecodeContext, DecodeLimitThreshold, DecodeLimits};
use DecodeLimitName as L;
use DecodePlannedObuRole as R;
use DecodeSourceIssueKind as K;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};

const SEQ: u8 = 0x04;
const TD: u8 = 0x08;
const CLK: u8 = 0x10;
const RTG: u8 = 0x1C;
const META: u8 = 0x20;
const OPS: u8 = 0x48;
const MSDO: u8 = 0x50;
const PAD: u8 = 0x64;
const RSV26: u8 = 0x68;
const G: R = R::Global;
const SL: R = R::SelectedLayerState;
const FC: R = R::FrameCandidate;
const IFC: R = R::InterFrameCandidate;
const UL: R = R::UnselectedLayer;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }
macro_rules! cat { ($($x:expr);* $(;)?) => { [$(&$x[..]),*].concat() }; }
macro_rules! lims { ($($b:expr, $l:expr => $n:ident);* $(;)?) => { $(chk_lim($b, &DecodeOptions::new($l), L::$n);)* }; }

fn obu(h: u8) -> [u8; 2] {
    [1, h]
}
fn obu_p(h: u8, p: u8) -> [u8; 3] {
    [2, h, p]
}
fn ext(h: u8, e: u8) -> [u8; 3] {
    [2, h, e]
}
fn plan_w(b: &[u8], o: &DecodeOptions) -> Result<DecodeStreamPlan> {
    DecodeContext::plan_bytes(b, *o)
}
fn plan(b: &[u8]) -> DecodeStreamPlan {
    plan_w(b, &DecodeOptions::default()).unwrap()
}
fn roles(p: &DecodeStreamPlan) -> Vec<R> {
    p.obus().map(DecodePlannedObu::role).collect()
}
fn max(n: u64) -> DecodeLimitThreshold {
    DecodeLimitThreshold::Max(n)
}
fn ulim() -> DecodeLimits {
    DecodeLimits::unlimited()
}
fn chk_lim(b: &[u8], o: &DecodeOptions, exp: L) {
    let err = plan_w(b, o).unwrap_err();
    ok! { matches!(err, DecodeError::Limit { source } if source.name() == exp); }
}
fn chk_bad(b: &[u8], o: &DecodeOptions, exp: K, off: Option<u64>, fr: Option<usize>) {
    let err = plan_w(b, o).unwrap_err();
    let off = off.map(ByteOffset::new);
    ok! { matches!(err, DecodeError::MalformedSource { issue } if issue.kind() == exp && (off.is_none() || issue.offset() == off) && (fr.is_none() || issue.frame_index() == fr)); }
}
fn ivf(payloads: &[&[u8]]) -> Vec<u8> {
    let mut b = Vec::new();
    let hdr = IvfHeader::new(*b"AV02", 16, 16, 24, 1, payloads.len() as u32);
    write_ivf_header(&mut b, &hdr).unwrap();
    for (i, p) in payloads.iter().enumerate() {
        write_ivf_frame(&mut b, i as u64 * 10, p).unwrap();
    }
    b
}

#[test]
fn raw_annex_b_and_non_frame_roles() {
    let bytes = cat! { obu(TD); obu(SEQ); obu(CLK); obu(PAD) };
    let p = plan(&bytes);
    let os: Vec<_> = p.obus().collect();
    eqs! {
        p.format() => BitstreamFormat::AnnexB; p.selected_layer() => DecodeLayerSelection::default();
        (p.input_len_bytes(), p.obu_count(), p.frame_candidate_count()) => (bytes.len() as u64, 4, 1);
        (p.frame_candidates_all().count(), os[0].index(), os[0].offset(), os[2].payload_len()) => (1, 0, ByteOffset::new(1), 0);
        roles(&p) => [G, SL, FC, G];
    }
    ok! { os.iter().all(|o| o.source_kind() == DecodeObuSourceKind::AnnexB && o.ivf_frame().is_none()); }
    for h in [OPS, 0x44, 0x40] {
        let sp = plan(&cat! { obu(TD); obu(h); ext(h | 0x80, 0x1F); obu(SEQ); obu(CLK) });
        eqs! { (sp.obu_count(), sp.frame_candidate_count()) => (5, 1); roles(&sp) => [G, SL, G, SL, FC]; }
    }
    eqs! { roles(&plan(&obu(META))) => [SL]; }
}

#[test]
fn non_base_temporal_filtering_limits_and_eof() {
    let bytes = cat! { obu(TD | 1); obu(CLK); obu(RTG | 1); obu(META | 1) };
    let base = TemporalLayerSelection::BASE_ONLY;
    let p = plan_w(
        &bytes,
        &DecodeOptions::default().with_temporal_layer_selection(base),
    )
    .unwrap();
    eqs! {
        p.selected_layer() => DecodeLayerSelection::default().with_temporal_selection(base);
        (p.obu_count(), p.frame_candidate_count()) => (4, 1); roles(&p) => [G, FC, UL, UL];
    }
    let two = cat! { obu(CLK); obu(RTG | 1) };
    let lim21 = ulim()
        .with_max_obus(max(2))
        .with_max_frames_to_decode(max(1));
    eqs! { plan_w(&two, &DecodeOptions::new(lim21).with_temporal_layer_selection(base)).unwrap().frame_candidate_count() => 1; }
    lims! { &two, lim21 => MaxFramesToDecode; &two, ulim().with_max_obus(max(1)) => MaxObus; }
    chk_bad(
        &cat! { obu(RTG | 1); [5, CLK] },
        &DecodeOptions::default(),
        K::AnnexBParseError,
        None,
        None,
    );
}

#[test]
fn reserved_obus_and_frame_candidates_and_continuations() {
    #[rustfmt::skip]
    const FR: [(u8, R); 11] = [
        (CLK, FC), (0x14, FC), (0x18, IFC), (RTG, IFC), (0x28, IFC), (0x2C, IFC),
        (0x30, IFC), (0x34, IFC), (0x38, IFC), (0x4C, IFC), (0x54, IFC),
    ];
    let b = cat! { [2, 0, 0x80]; obu(TD); ext(RSV26 | 0x80, 0x20); obu(SEQ); [2, 0x7C, 0x80]; obu(CLK) };
    let p = plan(&b);
    let os: Vec<_> = p.obus().collect();
    eqs! { (p.obu_count(), p.frame_candidate_count(), os[0].payload_len()) => (6, 1, 1); }
    ok! { [0, 2, 4].into_iter().all(|i| os[i].role() == G && os[i].header().obu_type.is_reserved()); }
    lims! { &b, ulim().with_max_obus(max(5)) => MaxObus; }
    for (h, exp) in FR {
        let fp = plan(&obu(h));
        let got = fp.obus().next().unwrap().role();
        ok! { fp.frame_candidate_count() == 1 && got == exp && got.is_frame_candidate(); }
    }
    let sp = plan(&cat! { obu(TD); obu(SEQ); obu_p(CLK, 0x80); obu_p(CLK, 0) });
    let r3 = sp.obus().nth(3).unwrap().role();
    ok! { sp.frame_candidate_count() == 1 && r3 == R::FrameContinuation && r3.is_frame_continuation(); }
}

#[test]
fn ivf_plan_warnings_malformed_and_error_precedence() {
    let mut tail = ivf(&[&cat! { obu(TD); obu(SEQ) }, &obu(CLK)]);
    tail.push(0xAA);
    let p = plan(&tail);
    let os: Vec<_> = p.obus().collect();
    let (f0, f1) = (os[0].ivf_frame().unwrap(), os[2].ivf_frame().unwrap());
    eqs! {
        (p.format(), p.source_warnings().len(), p.source_warnings()[0].kind()) => (BitstreamFormat::Ivf, 1, K::IvfWarning);
        (os.len(), os[0].source_kind(), os[0].offset()) => (3, DecodeObuSourceKind::Ivf, ByteOffset::new(45));
        (f0.frame_index(), f0.pts(), f0.frame_payload_offset(), f1.frame_index(), f1.pts()) => (0, 0, ByteOffset::new(44), 1, 10);
    }
    let (raw_bad, def) = ([1, TD, 5, CLK], DecodeOptions::default());
    let (ivf_bad, ivf_bad2) = (ivf(&[&[5, CLK]]), ivf(&[&ext(MSDO | 0x80, 3), &[5, CLK]]));
    chk_bad(&raw_bad, &def, K::AnnexBParseError, Some(3), None);
    chk_bad(b"DKIF", &def, K::IvfContainerError, None, None);
    chk_bad(&ivf_bad, &def, K::IvfFramePayloadError, None, Some(0));
    chk_bad(&ivf_bad2, &def, K::IvfFramePayloadError, None, Some(1));
    let (mut th, mut tp) = (Vec::new(), Vec::new());
    let hdr = IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1);
    write_ivf_header(&mut th, &hdr).unwrap();
    th.push(0xAA);
    write_ivf_header(&mut tp, &hdr).unwrap();
    tp.extend_from_slice(&4u32.to_le_bytes());
    tp.extend_from_slice(&0u64.to_le_bytes());
    tp.push(1);
    for inp in [&th, &tp] {
        chk_bad(inp, &def, K::IvfContainerError, None, Some(0));
    }
    let sel = OperatingPointSelection::Global {
        ops_id: 0,
        op_index: 0,
    };
    let ops_o = def.with_operating_point_selection(sel);
    for (pay, k) in [
        (obu(OPS), K::ObuPayloadParseError),
        ([5, CLK], K::IvfUnsupportedCodec),
    ] {
        let mut b = ivf(&[&pay]);
        b[8..12].copy_from_slice(b"AV01");
        chk_bad(&b, &ops_o, k, None, None);
    }
}

#[test]
fn planner_limits_enforced_for_stream_and_bytes() {
    let raw = cat! { obu(SEQ); obu(CLK); obu(CLK) };
    let ivf_empty = ivf(&[&[], &[]]);
    let ivf_bt = ivf(&[&cat! { obu(TD); obu(SEQ) }, &[5, CLK]]);
    let ivf_fb = ivf(&[&cat! { obu(CLK); obu(CLK) }, &[5, CLK]]);
    let ivf_u = ivf(&[&ext(MSDO | 0x80, 3), &obu(TD)]);
    let raw_m = [1, TD, 5, CLK];
    let raw_fm = cat! { obu(CLK); obu(CLK); [5, CLK] };
    let (lb, lo1, lo2) = (
        ulim().with_max_input_bytes(max(1)),
        ulim().with_max_obus(max(1)),
        ulim().with_max_obus(max(2)),
    );
    let (lf, li) = (
        ulim().with_max_frames_to_decode(max(1)),
        ulim().with_max_ivf_frame_records(max(1)),
    );
    lims! {
        &raw, lb => MaxInputBytes; &raw, lo2 => MaxObus; &raw, lf => MaxFramesToDecode;
        &ivf_empty, li => MaxIvfFrameRecords; &ivf_bt, lo1 => MaxObus; &ivf_fb, lf => MaxFramesToDecode;
        &ivf_u, li => MaxIvfFrameRecords; &raw_m, lb => MaxInputBytes; &raw_m, lo1 => MaxObus;
        &raw_fm, lf => MaxFramesToDecode;
    }
}

#[test]
fn layer_scopes_msdo_and_invalid_selections() {
    #[rustfmt::skip]
    const BADS: [&[u8]; 5] = [
        &[1, MSDO | 1], &[2, MSDO | 0x80, 3], &[2, 0x88, 0], &[2, 0x90, 0x1F], &[2, 0x84, 0x1F],
    ];
    let nz = cat! { obu(TD); ext(SEQ | 0x80, 1); ext(CLK | 0x80, 1) };
    let p = plan(&nz);
    eqs! { (p.frame_candidate_count(), p.selected_layer().extended_layer_id().get()) => (1, 1); }
    for b in BADS {
        let err = plan_w(b, &DecodeOptions::default()).unwrap_err();
        ok! { matches!(err, DecodeError::UnsupportedStructure { unsupported } if unsupported.reason() == DecodeUnsupportedReason::InvalidLayerScope && unsupported.rule_id() == UNSUPPORTED_FEATURE_RULE_ID && unsupported.feature_id() == DECODE_STREAM_STATE_FEATURE_ID); }
    }
    for ok_b in [&obu(MSDO)[..], &ext(MSDO | 0x80, 0x1F)] {
        let mp = plan(ok_b);
        eqs! { (mp.obu_count(), roles(&mp)) => (1, vec![G]); }
    }
}

#[test]
fn replan_continuations_and_embedded_extended_layers() {
    #[rustfmt::skip]
    const BNDS: [&[u8]; 7] = [
        &[3, RTG | 0x80, 1, 0], &[3, RTG | 0x80, 0x20, 0], &[2, RTG | 1, 0],
        &[3, RTG | 0x80, 0x1f, 0], &[2, CLK, 0], &[2, RTG, 0x80], &[0xff],
    ];
    let key = cat! { obu(TD); obu(SEQ); obu_p(CLK, 0x80); obu(PAD); ext(PAD | 0x80, 0x1f); ext(PAD | 0x80, 0x21); obu_p(CLK, 0); obu(RSV26) };
    let inter = cat! { obu(TD); obu_p(RTG, 0x80); obu_p(RTG, 0x80); obu_p(RTG, 0) };
    let ivf_b = ivf(&[&key, &[], &inter]);
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(&ivf_b) else {
        unreachable!("IVF")
    };
    let recs: Vec<_> = parsed
        .frames
        .iter()
        .map(|f| {
            (
                SourceBytes::new(f.frame.payload, f.frame.payload_offset.get()),
                Some(ivf_frame_context(f.frame)),
            )
        })
        .collect();
    let ab = cat! { key; inter };
    for (bytes, units) in [
        (ivf_b.as_slice(), recs),
        (ab.as_slice(), vec![(ab.as_slice().into(), None)]),
    ] {
        let p = plan(bytes);
        let mut scan = CandidateScan::new(&DecodeOptions::default());
        let (mut cands, mut conts) = (Vec::new(), Vec::new());
        for &(ub, fr) in &units {
            let mut obus = crate::bitstream::byte_stream::unit_obus(ub);
            while let Some(c) = scan.next(&mut obus, fr, DecodeLimits::default()).unwrap() {
                conts.extend(tile_group_continuations(ub, &c).map(|(g, _)| g));
                cands.push(c);
            }
        }
        eqs! { (cands.len(), conts.len()) => (3, 2); }
        ok! {
            cands.iter().eq(p.frame_candidates_all());
            conts.iter().eq(p.obus().filter(|o| o.role().is_frame_continuation()));
        }
    }
    let (first, cont) = (obu_p(RTG, 0x80), obu_p(RTG, 0));
    let cand = plan(&first).obus().next().unwrap().clone();
    for bnd in BNDS {
        let b = cat! { first; bnd; cont };
        eqs! { tile_group_continuations(b.as_slice().into(), &cand).count() => 0; }
    }
    let emb = cat! { obu(TD); obu(SEQ); [3, CLK | 0x80, 0, 0x80]; [3, RTG | 0x80, 0x20, 0x80]; [3, RTG | 0x80, 0x20, 0] };
    let all_e = plan(&emb);
    let o3 = all_e.obus().nth(3).unwrap();
    let conts: Vec<_> = tile_group_continuations(emb.as_slice().into(), o3).collect();
    let base_o =
        DecodeOptions::default().with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY);
    eqs! {
        (all_e.frame_candidate_count(), conts.len(), conts[0].1.header.embedded_layer_id.get()) => (2, 1, 1);
        roles(&plan_w(&emb, &base_o).unwrap()) => [G, SL, FC, UL, UL];
    }
    let (e0, e1) = (EmbeddedLayerId::from_bits(0), EmbeddedLayerId::from_bits(1));
    let (t0, t1) = (TemporalLayerId::from_bits(0), TemporalLayerId::from_bits(1));
    let flt = LayerDependencyFilter::new(
        TemporalLayerSelection::Target(t1),
        EmbeddedLayerSelection::Target(e1),
    );
    ok! { flt.is_layer_selected(e0, t0); !flt.is_layer_output(e0, t0); flt.is_layer_output(e1, t1); }
    let mx = cat! { [1, 8]; [2, 0x84, 3]; [3, CLK | 0x80, 3, 0x80]; [2, 0x84, 7]; [3, CLK | 0x80, 7, 0x80] };
    let ax = plan(&mx);
    let xid = |i| ax.obus().nth(i).unwrap().header().extended_layer_id;
    let sel7 = ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(7));
    let o7 = plan_w(
        &mx,
        &DecodeOptions::default().with_extended_layer_selection(sel7),
    )
    .unwrap();
    eqs! {
        (ax.frame_candidate_count(), ax.selected_layer().extended_layer_id().get()) => (2, 3);
        (xid(0), xid(1).get(), xid(3).get()) => (splot_core::types::GLOBAL_XLAYER_ID, 3, 7);
        (o7.frame_candidate_count(), o7.selected_layer().extended_layer_id().get()) => (1, 7);
        (o7.obus().nth(1).unwrap().role(), o7.obus().nth(4).unwrap().role()) => (UL, FC);
    }
    for bad in [
        ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(31)),
        ExtendedLayerSelection::OutputMask(0),
        ExtendedLayerSelection::OutputMask(1u32 << 31),
    ] {
        let o = DecodeOptions::default().with_extended_layer_selection(bad);
        ok! { matches!(plan_w(&mx, &o), Err(DecodeError::InvalidExtendedSelection { .. })); }
    }
}
