// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;
use splot_core::{
    annexb::parse_annex_b_obus,
    types::ObuType,
    write::{BitWriter, write_annexb_obu},
};

#[derive(Clone, Copy)]
pub(crate) struct AggInfo {
    pub(crate) config_idc: u32,
    pub(crate) aggregate_level_idx: u32,
    pub(crate) max_tier_flag: u8,
    pub(crate) max_interop: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct GlobalPtl {
    pub(crate) seq_profile_idc: u32,
    pub(crate) max_level_idx: u32,
    pub(crate) tier_flag: u8,
    pub(crate) max_mlayer_count: u32,
}

fn agg(c: u32, l: u32, t: u8, i: u32) -> AggInfo {
    AggInfo {
        config_idc: c,
        aggregate_level_idx: l,
        max_tier_flag: t,
        max_interop: i,
    }
}
fn gptl(p: u32, l: u32, t: u8, m: u32) -> GlobalPtl {
    GlobalPtl {
        seq_profile_idc: p,
        max_level_idx: l,
        tier_flag: t,
        max_mlayer_count: m,
    }
}

pub(crate) fn global_lcr_obu_agreement(
    id: u32,
    xmap: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    doh: bool,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(id, 3), f(xmap, 31), bit(u8::from(agg.is_some())), bit(u8::from(ptls.is_some())), zeros(10), bit(u8::from(doh)), zeros(9) }
    if let Some(a) = agg {
        tbits! { b; f(a.config_idc, 6), f(a.aggregate_level_idx, 5), bit(a.max_tier_flag), f(a.max_interop, 4) }
    }
    if let Some(ps) = ptls {
        for p in ps {
            tbits! { b; f(p.seq_profile_idc, 5), f(p.max_level_idx, 5), bit(p.tier_flag), f(p.max_mlayer_count, 3), f(0, 2) }
        }
    }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(crate) fn seq_header_payload_lcr_ref(
    id: u32,
    prof: u32,
    lvl: u32,
    tier: bool,
    mono: bool,
    lcr: u32,
    max_m: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(id), f(prof, 5), bit(0), f(lvl, 5) }
    if lvl > 3 {
        b.bit(u8::from(tier));
    }
    tbits! { b; uvlc(0), uvlc(0), f(lcr, 3), zeros(3), f(max_m, 3) }
    if max_m > 0 {
        b.f(max_m, ceil_log2_u32(max_m + 1));
    }
    tbits! { b; bit(u8::from(mono)), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(3) }
    if max_m > 0 {
        b.bit(0);
    }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

pub(crate) fn seq_header_obu_lcr_ref(x: u8, id: u32, prof: u32, mono: bool, lcr: u32) -> Vec<u8> {
    sequence_obu(
        x,
        &seq_header_payload_lcr_ref(id, prof, 0, false, mono, lcr, 0),
    )
}
fn clk_x(x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, x, seq)
}
fn sq(x: u8, id: u32, mono: bool, lcr: u32) -> Vec<u8> {
    seq_header_obu_lcr_ref(x, id, 0, mono, lcr)
}
fn glcr(id: u32, xmap: u32, doh: bool) -> Vec<u8> {
    global_lcr_obu_agreement(id, xmap, None, None, doh)
}

pub(crate) fn lcr_msdo_stream(
    msdo_first: bool,
    id: u32,
    xmap: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    doh: bool,
    msdo: impl AsRef<[u8]>,
) -> Vec<u8> {
    let body = obus![
        global_lcr_obu_agreement(id, xmap, agg, ptls, doh),
        sq(0, 0, true, id),
        clk_x(0, 0),
        sq(1, 1, true, id),
        clk_x(1, 1)
    ];
    if msdo_first {
        obus![td(), msdo, body]
    } else {
        obus![td(), body, msdo]
    }
}
const SUB01: &[(u32, u32, u32, u32)] = &[(0, 0, 0, 0), (1, 0, 0, 0)];

macro_rules! msdo_chk {
    (sec $id:expr; $f:expr, $xm:expr, $a:expr, $p:expr, $d:expr, $m:expr) => { check_sec(&lcr_msdo_stream($f, 1, $xm, $a, $p, $d, $m), $id, "6.8.2") };
    (ok $id:expr; $f:expr, $xm:expr, $a:expr, $p:expr, $d:expr, $m:expr) => { check_ok(&lcr_msdo_stream($f, 1, $xm, $a, $p, $d, $m), $id) };
    (no_msdo; $($p:expr),+) => { assert!(!validate(&obus![$($p),+]).errors().any(|e| e.rule_id.starts_with("lcr/msdo-"))) };
}

#[test]
fn lcr_msdo_cmvs_batch_1() {
    let m01 = |lvl| msdo_obu_configured(lvl, false, SUB01);
    for first in [true, false] {
        msdo_chk!(sec "lcr/msdo-stream-count-mismatch"; first, 0b111, None, None, false, m01(31));
    }
    chk!(noerrs &["lcr/msdo-stream-count-mismatch", "lcr/msdo-sub-xlayer-not-in-lcr"]; lcr_msdo_stream(true, 1, 0b11, None, None, false, m01(31)));
    msdo_chk!(sec "lcr/msdo-sub-xlayer-not-in-lcr"; true, 0b11, None, None, false, msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)]));
    let r = validate(&lcr_msdo_stream(
        true,
        1,
        0b11,
        Some(agg(0, 5, 1, 0)),
        None,
        false,
        m01(0),
    ));
    assert_err_sec(&r, "lcr/msdo-aggregate-mismatch", "6.8.2");
    for msg in ["multistream_level_idx", "multistream_tier"] {
        assert_err_msg(&r, "lcr/msdo-aggregate-mismatch", msg);
    }
    let r2 = validate(&lcr_msdo_stream(
        true,
        1,
        0b11,
        Some(agg(0, 0, 0, 0)),
        None,
        false,
        m01(4),
    ));
    for msg in ["lcr_config_idc", "interoperability point"] {
        assert_err_msg(&r2, "lcr/msdo-aggregate-mismatch", msg);
    }
    msdo_chk!(ok "lcr/msdo-aggregate-mismatch"; true, 0b11, Some(agg(0, 0, 0, 0)), None, false, m01(0));
    let (sub_l4, bad_ptls) = (
        msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 4, 0)]),
        [gptl(0, 0, 0, 0), gptl(0, 7, 0, 0)],
    );
    for first in [true, false] {
        msdo_chk!(sec "lcr/msdo-substream-ptl-mismatch"; first, 0b11, None, Some(&bad_ptls), false, &sub_l4);
    }
    msdo_chk!(ok "lcr/msdo-substream-ptl-mismatch"; true, 0b11, None, Some(&[gptl(0, 0, 0, 0), gptl(0, 4, 0, 0)]), false, &sub_l4);
}

#[test]
fn lcr_msdo_cmvs_cases_2() {
    let mdoh = msdo_obu_configured(31, true, SUB01);
    msdo_chk!(sec "lcr/msdo-doh-flag-mismatch"; true, 0b11, None, None, false, &mdoh);
    msdo_chk!(ok "lcr/msdo-doh-flag-mismatch"; true, 0b11, None, None, true, &mdoh);
    msdo_chk!(no_msdo; td(), &mdoh, glcr(1, 0b111, false), sq(0, 0, true, 0), clk_x(0, 0), sq(1, 1, true, 0), clk_x(1, 1));
    for doh in [false, true] {
        let d = obus![
            td(),
            msdo_obu_configured(31, doh, SUB01),
            glcr(1, 0b11, doh),
            sq(0, 0, true, 1),
            clk_x(0, 0),
            sq(1, 1, false, 1),
            clk_x(1, 1)
        ];
        if doh {
            check_ok(&d, "lcr/doh-constraint-required");
        } else {
            check_sec(&d, "lcr/doh-constraint-required", "6.8.2");
        }
    }
    assert!(
        !validate_opts(
            &lcr_msdo_stream(
                true,
                1,
                0b111,
                None,
                None,
                false,
                msdo_obu_configured(31, false, SUB01)
            ),
            &ext_hls_seq(0)
        )
        .errors()
        .any(|e| e.rule_id.starts_with("lcr/msdo-"))
    );
    msdo_chk!(no_msdo; td(), msdo_obu_configured(0, false, SUB01), glcr(1, 0b11, false), sq(0, 0, true, 1), clk_x(0, 0), sq(1, 1, true, 1), clk_x(1, 1), td(), msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0), (2, 0, 0, 0)]), sq(0, 0, true, 1), clk_x(0, 0), sq(1, 1, true, 1), clk_x(1, 1), td());
    let mk = |md| {
        obus![
            td(),
            msdo_obu_configured(0, md, SUB01),
            glcr(1, 0b11, true),
            sq(0, 0, true, 1),
            clk_x(0, 0),
            sq(1, 1, true, 1),
            clk_x(1, 1),
            glcr(1, 0b11, false),
            td()
        ]
    };
    check_ok(&mk(true), "lcr/msdo-doh-flag-mismatch");
    check_msg(
        &mk(false),
        "lcr/msdo-doh-flag-mismatch",
        "lcr_doh_constraint_flag (1)",
    );
}

#[test]
fn lcr_msdo_cmvs_batch_3() {
    let (g, m01) = (
        || glcr(1, 0b11, false),
        || msdo_obu_configured(31, false, SUB01),
    );
    chk!(sec "lcr/doh-constraint-required", "6.8.2"; td(), glcr(1, 0b1, false), sq(0, 0, false, 1), clk_x(0, 0), td());
    chk!(ok "lcr/doh-constraint-required"; td(), sq(1, 5, false, 0), clk_x(1, 5), td(), g(), msdo_obu_configured(0, false, SUB01), sq(0, 0, true, 1), clk_x(0, 0), td());
    chk!(ok "msdo/doh-constraint-required"; td(), sq(1, 5, false, 0), clk_x(1, 5), td(), msdo_obu_configured(0, false, SUB01), sq(0, 0, true, 0), clk_x(0, 0), td());
    chk!(sec "cmvs/boundary-set-mismatch", "7.3.2"; td(), m01(), g(), sq(0, 0, true, 1), clk_x(0, 0), td(), g(), clk_x(0, 0), td());
    chk_cases! {
        "cmvs/boundary-set-mismatch" =>
            [td(), m01(), g(), sq(0, 0, true, 1), clk_x(0, 0), td(), m01(), g(), clk_x(0, 0), td()] => false,
            [td(), m01(), sq(0, 0, true, 0), clk_x(0, 0), td(), g(), clk_x(0, 0), td()] => false,
            [td(), m01(), g(), sq(0, 0, true, 1), clk_x(0, 0), td(), g(), sq(1, 1, true, 0), clk_x(1, 1), td()] => false;
    }
    chk!(sec "lcr/doh-constraint-required", "6.8.2"; td(), g(), sq(0, 0, true, 1), clk_x(0, 0), td(), sq(1, 1, false, 1), frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1), td());
    let r = validate(&obus![
        td(),
        msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)]),
        sq(0, 0, true, 0),
        clk_x(0, 0),
        td(),
        m01(),
        g(),
        sq(1, 1, true, 1),
        clk_x(1, 1),
        td()
    ]);
    assert_err_sec(&r, "lcr/msdo-sub-xlayer-not-in-lcr", "6.8.2");
    assert_err_msg(&r, "lcr/msdo-sub-xlayer-not-in-lcr", "sub_xlayer_id 2");
    let mut data = Vec::new();
    for id in [1, 2] {
        data.extend(obus![td(), glcr(id, 0b1001, false)]);
        for x in [0, 3] {
            data.extend(obus![
                seq_header_obu_lcr_ref(x, 0, 2, true, id),
                clk_x(x, 0)
            ]);
        }
    }
    check_ok(&data, "lcr/global-reference-mismatch");
}

#[test]
fn lcr_global_group_checks_direct_and_local_references() {
    let sp = |x, id, lcr| seq_header_obu_lcr_ref(x, id, 2, true, lcr);
    for (local_p, peer_ref, want) in [
        (None, 2, true),
        (None, 0, true),
        (Some(0), 1, true),
        (Some(2), 1, true),
        (Some(1), 1, false),
    ] {
        let mut d = obus![
            td(),
            glcr(1, 0b1001, false),
            glcr(2, 0b1001, false),
            sp(0, 0, 1),
            clk_x(0, 0)
        ];
        if let Some(p) = local_p {
            d.extend(super::lcr_atlas::local_lcr_obu(3, p, 1, None));
        }
        d.extend(obus![sp(3, 1, peer_ref), clk_x(3, 1)]);
        if want {
            check_sec(&d, "lcr/global-reference-mismatch", "6.8.2");
        } else {
            check_ok(&d, "lcr/global-reference-mismatch");
        }
    }
    chk!(ok "lcr/global-reference-mismatch"; td(), glcr(1, 0b1001, false), sp(0, 0, 1), clk_x(0, 0), sp(3, 0, 1), clk_x(3, 0), td(), sp(7, 1, 0), clk_x(7, 1), td(), clk_x(7, 1));
    chk!(msg "lcr/global-reference-mismatch", "Extended layer 3"; td(), glcr(1, 0b1001, false), sp(0, 0, 1), clk_x(0, 0), sp(3, 0, 1), clk_x(3, 0), td(), glcr(2, 0b1001, false), sp(0, 0, 2), clk_x(0, 0));
    let fixture = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-xlayer3-7-9-shared-global-parent.obu"
    );
    let (mut data, mut x7_seq, mut tu, mut inserted) = (Vec::new(), None, 0, false);
    for env in parse_annex_b_obus(fixture).unwrap() {
        let h = env.header;
        tu += usize::from(h.obu_type == ObuType::TemporalDelimiter);
        if h.extended_layer_id.get() == 7 {
            if tu == 1 && h.obu_type == ObuType::SequenceHeader {
                x7_seq = Some(env);
            }
            if tu == 2 && h.obu_type == ObuType::RegularTileGroup && !inserted {
                data.extend(super::lcr_atlas::local_lcr_obu(7, 0, 1, None));
                let s = x7_seq.unwrap();
                let mut w = BitWriter::new();
                write_annexb_obu(&mut w, &s.header, s.payload).unwrap();
                data.extend(w.into_bytes());
                inserted = true;
            }
        }
        let mut w = BitWriter::new();
        write_annexb_obu(&mut w, &h, env.payload).unwrap();
        data.extend(w.into_bytes());
    }
    assert!(inserted && Validator::new(true).validate_bytes(&data).errors().count() == 0);
}
