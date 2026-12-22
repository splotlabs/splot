// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::test_support::frame_candidates as scan;
use crate::{DecodeLimitThreshold, DecodeLimits};
use DecodeLimitName as L;
use DecodeSourceIssueKind as K;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};

const SPARSE_TEMPORAL: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-tlayer4-sparse-dependencies.obu"
);

const SEQ: u8 = 0x04;
const TD: u8 = 0x08;
const CLK: u8 = 0x10;
const RTG: u8 = 0x1C;
const META: u8 = 0x20;
const OPS: u8 = 0x48;
const MSDO: u8 = 0x50;
const PAD: u8 = 0x64;
const RSV26: u8 = 0x68;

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
fn offsets_w(b: &[u8], o: &DecodeOptions) -> Vec<u64> {
    let found = scan(b, o).unwrap();
    found.iter().map(|c| c.offset().get()).collect()
}
fn offsets(b: &[u8]) -> Vec<u64> {
    offsets_w(b, &DecodeOptions::default())
}
fn xlayers(b: &[u8], o: &DecodeOptions) -> Vec<u8> {
    let found = scan(b, o).unwrap();
    let id = |c: &DecodePlannedObu| c.header().extended_layer_id.get();
    found.iter().map(id).collect()
}
fn max(n: u64) -> DecodeLimitThreshold {
    DecodeLimitThreshold::Max(n)
}
fn ulim() -> DecodeLimits {
    DecodeLimits::unlimited()
}
fn chk_lim(b: &[u8], o: &DecodeOptions, exp: L) {
    let err = scan(b, o).unwrap_err();
    ok! { matches!(err, DecodeError::Limit { source } if source.name() == exp); }
}
fn chk_bad(b: &[u8], o: &DecodeOptions, exp: K, off: Option<u64>, fr: Option<usize>) {
    let err = scan(b, o).unwrap_err();
    let off = off.map(ByteOffset::new);
    ok! { matches!(err, DecodeError::MalformedSource { issue } if issue.kind() == exp && (off.is_none() || issue.offset() == off) && issue.frame_index() == fr); }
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
    let found = scan(&bytes, &DecodeOptions::default()).unwrap();
    let key = &found[0];
    eqs! {
        (found.len(), key.offset(), key.size(), key.payload_len()) => (1, ByteOffset::new(5), 1, 0);
        (key.obu_type(), key.ivf_frame()) => (ObuType::ClosedLoopKey, None);
    }
    for h in [OPS, 0x44, 0x40] {
        eqs! { offsets(&cat! { obu(TD); obu(h); ext(h | 0x80, 0x1F); obu(SEQ); obu(CLK) }) => [10]; }
    }
    ok! { offsets(&obu(META)).is_empty(); }
}

#[test]
fn non_base_temporal_filtering_limits_and_eof() {
    let bytes = cat! { obu(TD | 1); obu(CLK); obu(RTG | 1); obu(META | 1) };
    let with = |o: DecodeOptions, s| o.with_temporal_layer_selection(s);
    let base = TemporalLayerSelection::BASE_ONLY;
    let two = cat! { obu(CLK); obu(RTG | 1) };
    let lim21 = ulim()
        .with_max_obus(max(2))
        .with_max_frames_to_decode(max(1));
    eqs! {
        offsets(&bytes) => [3, 5];
        offsets_w(&bytes, &with(DecodeOptions::default(), base)) => [3];
        offsets_w(&two, &with(DecodeOptions::new(lim21), base)) => [1];
    }
    lims! { &two, lim21 => MaxFramesToDecode; &two, ulim().with_max_obus(max(1)) => MaxObus; }
    chk_bad(
        &cat! { obu(RTG | 1); [5, CLK] },
        &DecodeOptions::default(),
        K::AnnexBParseError,
        None,
        None,
    );
    let top = with(
        DecodeOptions::default(),
        TemporalLayerSelection::OutputMask(8),
    );
    let layers = scan(SPARSE_TEMPORAL, &top).unwrap();
    let layers = layers.iter().map(|c| c.header().temporal_layer_id.get());
    eqs! { layers.collect::<Vec<_>>() => [0, 2, 3, 0]; }
}

#[test]
fn reserved_obus_and_frame_candidates_and_continuations() {
    let b = cat! { [2, 0, 0x80]; obu(TD); ext(RSV26 | 0x80, 0x20); obu(SEQ); [2, 0x7C, 0x80]; obu(CLK) };
    let six = DecodeOptions::new(ulim().with_max_obus(max(6)));
    eqs! { offsets_w(&b, &six) => [14]; }
    lims! { &b, ulim().with_max_obus(max(5)) => MaxObus; }
    for h in [
        CLK, 0x14, 0x18, RTG, 0x28, 0x2C, 0x30, 0x34, 0x38, 0x4C, 0x54,
    ] {
        eqs! { offsets(&obu(h)) => [1]; }
    }
    eqs! { offsets(&cat! { obu(TD); obu(SEQ); obu_p(CLK, 0x80); obu_p(CLK, 0) }) => [5]; }
}

#[test]
fn ivf_frame_context_malformed_input_and_error_precedence() {
    let mut tail = ivf(&[&cat! { obu(TD); obu(SEQ) }, &obu(CLK)]);
    tail.push(0xAA);
    let def = DecodeOptions::default();
    let found = scan(&tail, &def).unwrap();
    let frame = found[0].ivf_frame().unwrap();
    eqs! {
        (found.len(), found[0].offset(), found[0].ivf_frame_index()) => (1, ByteOffset::new(61), Some(1));
        (frame.frame_payload_offset(), frame.frame_payload_size()) => (ByteOffset::new(60), 2);
    }
    chk_bad(&[1, TD, 5, CLK], &def, K::AnnexBParseError, Some(3), None);
    chk_bad(b"DKIF", &def, K::IvfContainerError, None, None);
    let bad_payload = ivf(&[&[5, CLK]]);
    chk_bad(&bad_payload, &def, K::AnnexBParseError, Some(45), None);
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
    let mut other_codec = bad_payload;
    other_codec[8..12].copy_from_slice(b"AV01");
    chk_bad(&other_codec, &def, K::IvfUnsupportedCodec, Some(8), None);
    let ops = def.with_operating_point_selection(OperatingPointSelection::Global {
        ops_id: 0,
        op_index: 0,
    });
    chk_bad(&obu(OPS), &ops, K::ObuPayloadParseError, None, None);
}

#[test]
fn limits_enforced_for_annex_b_and_ivf() {
    let raw = cat! { obu(SEQ); obu(CLK); obu(CLK) };
    let raw_fm = cat! { obu(CLK); obu(CLK); [5, CLK] };
    let ivf_empty = ivf(&[&[], &[]]);
    let ivf_bt = ivf(&[&cat! { obu(TD); obu(SEQ) }, &[5, CLK]]);
    let ivf_fb = ivf(&[&cat! { obu(CLK); obu(CLK) }, &[5, CLK]]);
    let (lb, lf) = (
        ulim().with_max_input_bytes(max(1)),
        ulim().with_max_frames_to_decode(max(1)),
    );
    lims! {
        &raw, lb => MaxInputBytes; &[1, TD, 5, CLK], lb => MaxInputBytes;
        &raw, ulim().with_max_obus(max(2)) => MaxObus; &ivf_bt, ulim().with_max_obus(max(1)) => MaxObus;
        &raw, lf => MaxFramesToDecode; &raw_fm, lf => MaxFramesToDecode; &ivf_fb, lf => MaxFramesToDecode;
        &ivf_empty, ulim().with_max_ivf_frame_records(max(1)) => MaxIvfFrameRecords;
    }
}

#[test]
fn layer_scopes_msdo_and_invalid_selections() {
    #[rustfmt::skip]
    const BADS: [&[u8]; 5] = [
        &[1, MSDO | 1], &[2, MSDO | 0x80, 3], &[2, 0x88, 0], &[2, 0x90, 0x1F], &[2, 0x84, 0x1F],
    ];
    let def = DecodeOptions::default();
    let nz = cat! { obu(TD); ext(SEQ | 0x80, 1); ext(CLK | 0x80, 1) };
    eqs! { xlayers(&nz, &def) => [1]; }
    for b in BADS {
        let err = scan(b, &def).unwrap_err();
        ok! { matches!(err, DecodeError::UnsupportedStructure { unsupported } if unsupported.reason() == DecodeUnsupportedReason::InvalidLayerScope && unsupported.rule_id() == UNSUPPORTED_FEATURE_RULE_ID && unsupported.feature_id() == DECODE_STREAM_STATE_FEATURE_ID); }
    }
    for ok_b in [&obu(MSDO)[..], &ext(MSDO | 0x80, 0x1F)] {
        ok! { offsets(ok_b).is_empty(); }
    }
}

#[test]
fn continuations_and_embedded_extended_layers() {
    #[rustfmt::skip]
    const BNDS: [&[u8]; 7] = [
        &[3, RTG | 0x80, 1, 0], &[3, RTG | 0x80, 0x20, 0], &[2, RTG | 1, 0],
        &[3, RTG | 0x80, 0x1f, 0], &[2, CLK, 0], &[2, RTG, 0x80], &[0xff],
    ];
    let def = DecodeOptions::default();
    let key = cat! { obu(TD); obu(SEQ); obu_p(CLK, 0x80); obu(PAD); ext(PAD | 0x80, 0x1f); ext(PAD | 0x80, 0x21); obu_p(CLK, 0); obu(RSV26) };
    let inter = cat! { obu(TD); obu_p(RTG, 0x80); obu_p(RTG, 0x80); obu_p(RTG, 0) };
    for bytes in [ivf(&[&key, &[], &inter]), cat! { key; inter }] {
        let cands = scan(&bytes, &def).unwrap();
        let groups = |c| tile_group_continuations(bytes.as_slice().into(), c);
        let conts: Vec<_> = cands.iter().map(|c| groups(c).count()).collect();
        eqs! { conts => [1, 0, 1]; }
        ok! { cands.iter().flat_map(groups).all(|(obu, env)| obu.offset() == env.offset && is_tile_group_continuation(&env)); }
    }
    let (first, cont) = (obu_p(RTG, 0x80), obu_p(RTG, 0));
    let cand = &scan(&first, &def).unwrap()[0];
    for bnd in BNDS {
        let b = cat! { first; bnd; cont };
        eqs! { tile_group_continuations(b.as_slice().into(), cand).count() => 0; }
    }
    let emb = cat! { obu(TD); obu(SEQ); [3, CLK | 0x80, 0, 0x80]; [3, RTG | 0x80, 0x20, 0x80]; [3, RTG | 0x80, 0x20, 0] };
    let all_e = scan(&emb, &def).unwrap();
    let conts: Vec<_> = tile_group_continuations(emb.as_slice().into(), &all_e[1]).collect();
    let base_o = def.with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY);
    eqs! {
        (all_e.len(), conts.len(), conts[0].1.header.embedded_layer_id.get()) => (2, 1, 1);
        offsets_w(&emb, &base_o) => [all_e[0].offset().get()];
    }
    let (e0, e1) = (EmbeddedLayerId::from_bits(0), EmbeddedLayerId::from_bits(1));
    let (t0, t1) = (TemporalLayerId::from_bits(0), TemporalLayerId::from_bits(1));
    let flt = LayerDependencyFilter::new(
        TemporalLayerSelection::Target(t1),
        EmbeddedLayerSelection::Target(e1),
    );
    ok! { flt.is_layer_selected(e0, t0); !flt.is_layer_output(e0, t0); flt.is_layer_output(e1, t1); }
    let mx = cat! { [1, 8]; [2, 0x84, 3]; [3, CLK | 0x80, 3, 0x80]; [2, 0x84, 7]; [3, CLK | 0x80, 7, 0x80] };
    let sel7 = ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(7));
    eqs! {
        xlayers(&mx, &def) => [3, 7];
        xlayers(&mx, &def.with_extended_layer_selection(sel7)) => [7];
    }
    for bad in [
        ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(31)),
        ExtendedLayerSelection::OutputMask(0),
        ExtendedLayerSelection::OutputMask(1u32 << 31),
    ] {
        let o = def.with_extended_layer_selection(bad);
        ok! { matches!(o.validate_selections(), Err(DecodeError::InvalidExtendedSelection { .. })); }
    }
}
