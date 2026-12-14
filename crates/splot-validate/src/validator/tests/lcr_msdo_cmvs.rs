// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct AggInfo {
    pub(in crate::validator::tests) config_idc: u32,
    pub(in crate::validator::tests) aggregate_level_idx: u32,
    pub(in crate::validator::tests) max_tier_flag: u8,
    pub(in crate::validator::tests) max_interop: u32,
}

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct GlobalPtl {
    pub(in crate::validator::tests) seq_profile_idc: u32,
    pub(in crate::validator::tests) max_level_idx: u32,
    pub(in crate::validator::tests) tier_flag: u8,
    pub(in crate::validator::tests) max_mlayer_count: u32,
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

pub(in crate::validator::tests) fn global_lcr_obu_agreement(
    global_id: u32,
    xlayer_map: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    doh_constraint_flag: bool,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(global_id, 3), f(xlayer_map, 31), bit(u8::from(agg.is_some())), bit(u8::from(ptls.is_some())), zeros(10), bit(u8::from(doh_constraint_flag)), zeros(9) }
    if let Some(a) = agg {
        tbits! { b; f(a.config_idc, 6), f(a.aggregate_level_idx, 5), bit(a.max_tier_flag), f(a.max_interop, 4) }
    }
    if let Some(ptls) = ptls {
        for p in ptls {
            tbits! { b; f(p.seq_profile_idc, 5), f(p.max_level_idx, 5), bit(p.tier_flag), f(p.max_mlayer_count, 3), f(0, 2) }
        }
    }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn seq_header_payload_lcr_ref(
    seq_header_id: u32,
    profile_idc: u32,
    level_idx: u32,
    tier_high: bool,
    monotonic: bool,
    seq_lcr_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), f(profile_idc, 5), bit(0), f(level_idx, 5) }
    if level_idx > 3 {
        b.bit(u8::from(tier_high));
    }
    tbits! { b; uvlc(0), uvlc(0), f(seq_lcr_id, 3), zeros(3), f(max_mlayer_id, 3) }
    if max_mlayer_id > 0 {
        b.f(max_mlayer_id, ceil_log2_u32(max_mlayer_id + 1));
    }
    tbits! { b; bit(u8::from(monotonic)), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(3) }
    if max_mlayer_id > 0 {
        b.bit(0);
    }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

pub(in crate::validator::tests) fn seq_header_obu_lcr_ref(
    xlayer: u8,
    seq_header_id: u32,
    profile_idc: u32,
    monotonic: bool,
    seq_lcr_id: u32,
) -> Vec<u8> {
    sequence_obu(
        xlayer,
        &seq_header_payload_lcr_ref(
            seq_header_id,
            profile_idc,
            0,
            false,
            monotonic,
            seq_lcr_id,
            0,
        ),
    )
}

fn clk_x(x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, x, seq)
}

pub(in crate::validator::tests) fn lcr_msdo_stream(
    msdo_first: bool,
    global_id: u32,
    global_xlayer_map: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    global_doh: bool,
    msdo: impl AsRef<[u8]>,
) -> Vec<u8> {
    let body = obus![
        global_lcr_obu_agreement(global_id, global_xlayer_map, agg, ptls, global_doh),
        seq_header_obu_lcr_ref(0, 0, 0, true, global_id),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, global_id),
        clk_x(1, 1)
    ];
    if msdo_first {
        obus![td(), msdo, body]
    } else {
        obus![td(), body, msdo]
    }
}

const SUB01: &[(u32, u32, u32, u32)] = &[(0, 0, 0, 0), (1, 0, 0, 0)];

#[test]
fn lcr_msdo_cmvs_batch_1() {
    for msdo_first in [true, false] {
        let d = lcr_msdo_stream(
            msdo_first,
            1,
            0b111,
            None,
            None,
            false,
            msdo_obu_configured(31, false, SUB01),
        );
        check_sec(&d, "lcr/msdo-stream-count-mismatch", "6.8.2");
    }
    let ok01 = lcr_msdo_stream(
        true,
        1,
        0b11,
        None,
        None,
        false,
        msdo_obu_configured(31, false, SUB01),
    );
    assert_no_errs(
        &validate(&ok01),
        &[
            "lcr/msdo-stream-count-mismatch",
            "lcr/msdo-sub-xlayer-not-in-lcr",
        ],
    );
    check_sec(
        &lcr_msdo_stream(
            true,
            1,
            0b11,
            None,
            None,
            false,
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)]),
        ),
        "lcr/msdo-sub-xlayer-not-in-lcr",
        "6.8.2",
    );
    let r = validate(&lcr_msdo_stream(
        true,
        1,
        0b11,
        Some(agg(0, 5, 1, 0)),
        None,
        false,
        msdo_obu_configured(0, false, SUB01),
    ));
    assert_err_sec(&r, "lcr/msdo-aggregate-mismatch", "6.8.2");
    assert_err_msg(&r, "lcr/msdo-aggregate-mismatch", "multistream_level_idx");
    assert_err_msg(&r, "lcr/msdo-aggregate-mismatch", "multistream_tier");

    let r2 = validate(&lcr_msdo_stream(
        true,
        1,
        0b11,
        Some(agg(0, 0, 0, 0)),
        None,
        false,
        msdo_obu_configured(4, false, SUB01),
    ));
    assert_err_msg(&r2, "lcr/msdo-aggregate-mismatch", "lcr_config_idc");
    assert_err_msg(&r2, "lcr/msdo-aggregate-mismatch", "interoperability point");

    check_ok(
        &lcr_msdo_stream(
            true,
            1,
            0b11,
            Some(agg(0, 0, 0, 0)),
            None,
            false,
            msdo_obu_configured(0, false, SUB01),
        ),
        "lcr/msdo-aggregate-mismatch",
    );

    let sub_l4 = &[(0, 0, 0, 0), (1, 0, 4, 0)];
    let bad_ptls = [gptl(0, 0, 0, 0), gptl(0, 7, 0, 0)];
    for msdo_first in [true, false] {
        check_sec(
            &lcr_msdo_stream(
                msdo_first,
                1,
                0b11,
                None,
                Some(&bad_ptls),
                false,
                msdo_obu_configured(31, false, sub_l4),
            ),
            "lcr/msdo-substream-ptl-mismatch",
            "6.8.2",
        );
    }
    let ok_ptls = [gptl(0, 0, 0, 0), gptl(0, 4, 0, 0)];
    check_ok(
        &lcr_msdo_stream(
            true,
            1,
            0b11,
            None,
            Some(&ok_ptls),
            false,
            msdo_obu_configured(31, false, sub_l4),
        ),
        "lcr/msdo-substream-ptl-mismatch",
    );
}

#[test]
fn lcr_msdo_cmvs_cases_2() {
    check_sec(
        &lcr_msdo_stream(
            true,
            1,
            0b11,
            None,
            None,
            false,
            msdo_obu_configured(31, true, SUB01),
        ),
        "lcr/msdo-doh-flag-mismatch",
        "6.8.2",
    );
    check_ok(
        &lcr_msdo_stream(
            true,
            1,
            0b11,
            None,
            None,
            true,
            msdo_obu_configured(31, true, SUB01),
        ),
        "lcr/msdo-doh-flag-mismatch",
    );
    let data = obus![
        td(),
        msdo_obu_configured(31, true, SUB01),
        global_lcr_obu_agreement(1, 0b111, None, None, false),
        seq_header_obu_lcr_ref(0, 0, 0, true, 0),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, 0),
        clk_x(1, 1)
    ];
    assert!(
        !validate(&data)
            .errors()
            .any(|d| d.rule_id.starts_with("lcr/msdo-"))
    );
}

#[test]
fn lcr_msdo_cmvs_batch_2() {
    for doh in [false, true] {
        let data = obus![
            td(),
            msdo_obu_configured(31, doh, SUB01),
            global_lcr_obu_agreement(1, 0b11, None, None, doh),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, false, 1),
            clk_x(1, 1)
        ];
        if doh {
            check_ok(&data, "lcr/doh-constraint-required");
        } else {
            check_sec(&data, "lcr/doh-constraint-required", "6.8.2");
        }
    }
    let ext_d = lcr_msdo_stream(
        true,
        1,
        0b111,
        None,
        None,
        false,
        msdo_obu_configured(31, false, SUB01),
    );
    assert!(
        !validate_opts(&ext_d, &ext_hls_seq(0))
            .errors()
            .any(|d| d.rule_id.starts_with("lcr/msdo-"))
    );

    let data = obus![
        td(),
        msdo_obu_configured(0, false, SUB01),
        global_lcr_obu_agreement(1, 0b11, None, None, false),
        seq_header_obu_lcr_ref(0, 0, 0, true, 1),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        clk_x(1, 1),
        td(),
        msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0), (2, 0, 0, 0)]),
        seq_header_obu_lcr_ref(0, 0, 0, true, 1),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        clk_x(1, 1),
        td()
    ];
    assert!(
        !validate(&data)
            .errors()
            .any(|d| d.rule_id.starts_with("lcr/msdo-"))
    );
}

#[test]
fn lcr_msdo_agreement_uses_association_time_global_lcr_snapshot() {
    let mk = |msdo_doh| {
        obus![
            td(),
            msdo_obu_configured(0, msdo_doh, SUB01),
            global_lcr_obu_agreement(1, 0b11, None, None, true),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            clk_x(1, 1),
            global_lcr_obu_agreement(1, 0b11, None, None, false),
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
    let g = || global_lcr_obu_agreement(1, 0b11, None, None, false);
    let m01 = || msdo_obu_configured(31, false, SUB01);
    check_sec(
        &obus![
            td(),
            global_lcr_obu_agreement(1, 0b1, None, None, false),
            seq_header_obu_lcr_ref(0, 0, 0, false, 1),
            clk_x(0, 0),
            td()
        ],
        "lcr/doh-constraint-required",
        "6.8.2",
    );
    check_ok(
        &obus![
            td(),
            seq_header_obu_lcr_ref(1, 5, 0, false, 0),
            clk_x(1, 5),
            td(),
            g(),
            msdo_obu_configured(0, false, SUB01),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            td()
        ],
        "lcr/doh-constraint-required",
    );
    check_ok(
        &obus![
            td(),
            seq_header_obu_lcr_ref(1, 5, 0, false, 0),
            clk_x(1, 5),
            td(),
            msdo_obu_configured(0, false, SUB01),
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            clk_x(0, 0),
            td()
        ],
        "msdo/doh-constraint-required",
    );

    check_sec(
        &obus![
            td(),
            m01(),
            g(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            td(),
            g(),
            clk_x(0, 0),
            td()
        ],
        "cmvs/boundary-set-mismatch",
        "7.3.2",
    );
    for d in [
        obus![
            td(),
            m01(),
            g(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            td(),
            m01(),
            g(),
            clk_x(0, 0),
            td()
        ],
        obus![
            td(),
            m01(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            clk_x(0, 0),
            td(),
            g(),
            clk_x(0, 0),
            td()
        ],
        obus![
            td(),
            m01(),
            g(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            td(),
            g(),
            seq_header_obu_lcr_ref(1, 1, 0, true, 0),
            clk_x(1, 1),
            td()
        ],
    ] {
        check_ok(&d, "cmvs/boundary-set-mismatch");
    }
    check_sec(
        &obus![
            td(),
            g(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            clk_x(0, 0),
            td(),
            seq_header_obu_lcr_ref(1, 1, 0, false, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1),
            td()
        ],
        "lcr/doh-constraint-required",
        "6.8.2",
    );

    let r = validate(&obus![
        td(),
        msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)]),
        seq_header_obu_lcr_ref(0, 0, 0, true, 0),
        clk_x(0, 0),
        td(),
        m01(),
        g(),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        clk_x(1, 1),
        td()
    ]);
    assert_err_sec(&r, "lcr/msdo-sub-xlayer-not-in-lcr", "6.8.2");
    assert_err_msg(&r, "lcr/msdo-sub-xlayer-not-in-lcr", "sub_xlayer_id 2");

    let mut data = Vec::new();
    for id in [1, 2] {
        data.extend(obus![
            td(),
            global_lcr_obu_agreement(id, 0b1001, None, None, false)
        ]);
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
    for (local_parent, peer_ref, expect) in [
        (None, 2, true),
        (None, 0, true),
        (Some(0), 1, true),
        (Some(2), 1, true),
        (Some(1), 1, false),
    ] {
        let mut d = obus![
            td(),
            global_lcr_obu_agreement(1, 0b1001, None, None, false),
            global_lcr_obu_agreement(2, 0b1001, None, None, false),
            seq_header_obu_lcr_ref(0, 0, 2, true, 1),
            clk_x(0, 0)
        ];
        if let Some(p) = local_parent {
            d.extend(super::lcr_atlas::local_lcr_obu(3, p, 1, None));
        }
        d.extend(obus![
            seq_header_obu_lcr_ref(3, 1, 2, true, peer_ref),
            clk_x(3, 1)
        ]);
        if expect {
            check_sec(&d, "lcr/global-reference-mismatch", "6.8.2");
        } else {
            check_ok(&d, "lcr/global-reference-mismatch");
        }
    }
}

#[test]
fn lcr_global_group_excludes_retired_layers() {
    let data = obus![
        td(),
        global_lcr_obu_agreement(1, 0b1001, None, None, false),
        seq_header_obu_lcr_ref(0, 0, 2, true, 1),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(3, 0, 2, true, 1),
        clk_x(3, 0),
        td(),
        seq_header_obu_lcr_ref(7, 1, 2, true, 0),
        clk_x(7, 1),
        td(),
        clk_x(7, 1)
    ];
    check_ok(&data, "lcr/global-reference-mismatch");
}

#[test]
fn lcr_global_group_keeps_the_key_binding_across_inter_frames() {
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::types::ObuType;
    use splot_core::write::{BitWriter, write_annexb_obu};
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

#[test]
fn lcr_global_group_checks_a_peer_that_did_not_switch() {
    let data = obus![
        td(),
        global_lcr_obu_agreement(1, 0b1001, None, None, false),
        seq_header_obu_lcr_ref(0, 0, 2, true, 1),
        clk_x(0, 0),
        seq_header_obu_lcr_ref(3, 0, 2, true, 1),
        clk_x(3, 0),
        td(),
        global_lcr_obu_agreement(2, 0b1001, None, None, false),
        seq_header_obu_lcr_ref(0, 0, 2, true, 2),
        clk_x(0, 0)
    ];
    check_msg(&data, "lcr/global-reference-mismatch", "Extended layer 3");
}
