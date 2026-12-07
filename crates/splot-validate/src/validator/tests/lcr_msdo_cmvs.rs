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

pub(in crate::validator::tests) fn global_lcr_obu_agreement(
    global_id: u32,
    xlayer_map: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    doh_constraint_flag: bool,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(global_id, 3), f(xlayer_map, 31) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(agg.is_some())) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(ptls.is_some())) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(10) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(doh_constraint_flag)) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(9) }
    if let Some(agg) = agg {
        crate::validator::tests::fixtures::tbits! { bits; f(agg.config_idc, 6) }
        crate::validator::tests::fixtures::tbits! { bits; f(agg.aggregate_level_idx, 5) }
        crate::validator::tests::fixtures::tbits! { bits; bit(agg.max_tier_flag) }
        crate::validator::tests::fixtures::tbits! { bits; f(agg.max_interop, 4) }
    }
    if let Some(ptls) = ptls {
        for ptl in ptls {
            crate::validator::tests::fixtures::tbits! { bits; f(ptl.seq_profile_idc, 5) }
            crate::validator::tests::fixtures::tbits! { bits; f(ptl.max_level_idx, 5) }
            crate::validator::tests::fixtures::tbits! { bits; bit(ptl.tier_flag) }
            crate::validator::tests::fixtures::tbits! { bits; f(ptl.max_mlayer_count, 3) }
            crate::validator::tests::fixtures::tbits! { bits; f(0, 2) }
        }
    }
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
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
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id), f(profile_idc, 5) }
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(level_idx, 5) }
    if level_idx > 3 {
        bits.bit(u8::from(tier_high));
    }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), f(seq_lcr_id, 3) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(3), f(max_mlayer_id, 3) }
    if max_mlayer_id > 0 {
        bits.f(max_mlayer_id, ceil_log2_u32(max_mlayer_id + 1));
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(monotonic)), f(3, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), zeros(3) }
    if max_mlayer_id > 0 {
        bits.bit(0);
    }
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn seq_header_obu_lcr_ref(
    xlayer: u8,
    seq_header_id: u32,
    profile_idc: u32,
    monotonic: bool,
    seq_lcr_id: u32,
) -> Vec<u8> {
    let payload = seq_header_payload_lcr_ref(
        seq_header_id,
        profile_idc,
        0,
        false,
        monotonic,
        seq_lcr_id,
        0,
    );
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

pub(in crate::validator::tests) fn lcr_msdo_stream(
    msdo_first: bool,
    global_id: u32,
    global_xlayer_map: u32,
    agg: Option<AggInfo>,
    ptls: Option<&[GlobalPtl]>,
    global_doh: bool,
    msdo: Vec<u8>,
) -> Vec<u8> {
    let global = global_lcr_obu_agreement(global_id, global_xlayer_map, agg, ptls, global_doh);
    let headers_and_frames = {
        let mut d = global;
        d.extend(seq_header_obu_lcr_ref(0, 0, 0, true, global_id));
        d.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        d.extend(seq_header_obu_lcr_ref(1, 1, 0, true, global_id));
        d.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1));
        d
    };
    let mut data = temporal_delimiter_obu();
    if msdo_first {
        data.extend(msdo);
        data.extend(headers_and_frames);
    } else {
        data.extend(headers_and_frames);
        data.extend(msdo);
    }
    data
}

#[test]
fn lcr_msdo_cmvs_batch_1() {
    {
        for msdo_first in [true, false] {
            let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
            let data = lcr_msdo_stream(msdo_first, 1, 0b111, None, None, false, msdo);
            assert_err_sec(&validate(&data), "lcr/msdo-stream-count-mismatch", "6.8.2");
        }
    }
    {
        {
            let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
            let data = lcr_msdo_stream(true, 1, 0b11, None, None, false, msdo);
            assert_no_err(&validate(&data), "lcr/msdo-stream-count-mismatch");
        }
        {
            let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)]);
            let data = lcr_msdo_stream(true, 1, 0b11, None, None, false, msdo);
            assert_err_sec(&validate(&data), "lcr/msdo-sub-xlayer-not-in-lcr", "6.8.2");
        }
        {
            let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
            let data = lcr_msdo_stream(true, 1, 0b11, None, None, false, msdo);
            assert_no_err(&validate(&data), "lcr/msdo-sub-xlayer-not-in-lcr");
        }
    }
    {
        let agg = AggInfo {
            config_idc: 0,
            aggregate_level_idx: 5,
            max_tier_flag: 1,
            max_interop: 0,
        };
        let msdo = msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, Some(agg), None, false, msdo);
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "lcr/msdo-aggregate-mismatch"
                    && d.spec_section.as_deref() == Some("6.8.2")
                    && d.message.contains("multistream_level_idx")
            }),
            "an aggregate level mismatch must fire; report was: {report}"
        );
        assert_err_msg(&report, "lcr/msdo-aggregate-mismatch", "multistream_tier");
    }
    {
        let agg = AggInfo {
            config_idc: 0,
            aggregate_level_idx: 0,
            max_tier_flag: 0,
            max_interop: 0,
        };
        let msdo = msdo_obu_configured(4, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, Some(agg), None, false, msdo);
        let report = validate(&data);
        assert_err_msg(&report, "lcr/msdo-aggregate-mismatch", "lcr_config_idc");
        assert_err_msg(
            &report,
            "lcr/msdo-aggregate-mismatch",
            "interoperability point",
        );
    }
    {
        let agg = AggInfo {
            config_idc: 0,
            aggregate_level_idx: 0,
            max_tier_flag: 0,
            max_interop: 0,
        };
        let msdo = msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, Some(agg), None, false, msdo);
        assert_no_err(&validate(&data), "lcr/msdo-aggregate-mismatch");
    }
    {
        let ptls = [
            GlobalPtl {
                seq_profile_idc: 0,
                max_level_idx: 0,
                tier_flag: 0,
                max_mlayer_count: 0,
            },
            GlobalPtl {
                seq_profile_idc: 0,
                max_level_idx: 7,
                tier_flag: 0,
                max_mlayer_count: 0,
            },
        ];
        for msdo_first in [true, false] {
            let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 4, 0)]);
            let data = lcr_msdo_stream(msdo_first, 1, 0b11, None, Some(&ptls), false, msdo);
            assert_err_sec(&validate(&data), "lcr/msdo-substream-ptl-mismatch", "6.8.2");
        }
    }
    {
        let ptls = [
            GlobalPtl {
                seq_profile_idc: 0,
                max_level_idx: 0,
                tier_flag: 0,
                max_mlayer_count: 0,
            },
            GlobalPtl {
                seq_profile_idc: 0,
                max_level_idx: 4,
                tier_flag: 0,
                max_mlayer_count: 0,
            },
        ];
        let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 4, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, None, Some(&ptls), false, msdo);
        assert_no_err(&validate(&data), "lcr/msdo-substream-ptl-mismatch");
    }
}

#[test]
fn lcr_msdo_cmvs_cases_2() {
    {
        let msdo = msdo_obu_configured(31, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, None, None, false, msdo);
        let report = validate(&data);
        assert_err_sec(&report, "lcr/msdo-doh-flag-mismatch", "6.8.2");
    }
    {
        let msdo = msdo_obu_configured(31, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b11, None, None, true, msdo);
        assert_no_err(&validate(&data), "lcr/msdo-doh-flag-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b111, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        let report = validate(&data);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("lcr/msdo-")),
            "an unactivated global LCR triggers no § 6.8.2 agreement diagnostic; report: {report}"
        );
    }
}

#[test]
fn lcr_msdo_cmvs_batch_2() {
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, false, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_err_sec(&validate(&data), "lcr/doh-constraint-required", "6.8.2");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, true);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, false, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_no_err(&validate(&data), "lcr/doh-constraint-required");
    }
    {
        let msdo = msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = lcr_msdo_stream(true, 1, 0b111, None, None, false, msdo);
        let options = ext_hls_seq(0);
        let report = validate_opts(&data, &options);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("lcr/msdo-")),
            "external HLS suppresses the § 6.8.2 agreement; report was: {report}"
        );
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0), (2, 0, 0, 0)],),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
            temporal_delimiter_obu()
        ];
        let report = validate(&data);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("lcr/msdo-")),
            "a global LCR absent from this CMVS must not be evaluated against its MSDO; \
         report was: {report}"
        );
    }
}

#[test]
fn lcr_msdo_agreement_uses_association_time_global_lcr_snapshot() {
    let global_a = global_lcr_obu_agreement(1, 0b11, None, None, true);
    let global_b = global_lcr_obu_agreement(1, 0b11, None, None, false);
    let data = obus![
        temporal_delimiter_obu(),
        msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
        global_a,
        seq_header_obu_lcr_ref(0, 0, 0, true, 1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
        global_b,
        temporal_delimiter_obu()
    ];
    let report = validate(&data);
    assert_no_err(&report, "lcr/msdo-doh-flag-mismatch");
    let global_a = global_lcr_obu_agreement(1, 0b11, None, None, true);
    let global_b = global_lcr_obu_agreement(1, 0b11, None, None, false);
    let data = obus![
        temporal_delimiter_obu(),
        msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
        global_a,
        seq_header_obu_lcr_ref(0, 0, 0, true, 1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
        global_b,
        temporal_delimiter_obu()
    ];
    assert_err_msg(
        &validate(&data),
        "lcr/msdo-doh-flag-mismatch",
        "lcr_doh_constraint_flag (1)",
    );
}

#[test]
fn lcr_msdo_cmvs_batch_3() {
    {
        let global = global_lcr_obu_agreement(1, 0b1, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, false, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_err_sec(&validate(&data), "lcr/doh-constraint-required", "6.8.2");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(seq_header_obu_lcr_ref(1, 5, 0, false, 0));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 5));
        data.extend(temporal_delimiter_obu());
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        data.extend(global);
        data.extend(msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]));
        data.extend(seq_header_obu_lcr_ref(0, 0, 0, true, 1));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        data.extend(temporal_delimiter_obu());
        assert_no_err(&validate(&data), "lcr/doh-constraint-required");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(1, 5, 0, false, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 5),
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "msdo/doh-constraint-required");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            &global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            global,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_err_sec(&validate(&data), "cmvs/boundary-set-mismatch", "7.3.2");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            &global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            global,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "cmvs/boundary-set-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            global,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "cmvs/boundary-set-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            &global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            global,
            seq_header_obu_lcr_ref(1, 1, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "cmvs/boundary-set-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(1, 1, 0, false, 1),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1),
            temporal_delimiter_obu()
        ];
        assert_err_sec(&validate(&data), "lcr/doh-constraint-required", "6.8.2");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (2, 0, 0, 0)],),
            seq_header_obu_lcr_ref(0, 0, 0, true, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 0, 0, 0), (1, 0, 0, 0)],),
            global,
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
            temporal_delimiter_obu()
        ];
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "lcr/msdo-sub-xlayer-not-in-lcr"
                    && d.spec_section.as_deref() == Some("6.8.2")
                    && d.message.contains("sub_xlayer_id 2")
            }),
            "every MSDO in the CMVS must be evaluated, so the earlier non-conforming MSDO-A \
         (sub_xlayer_id 2 ∉ LcrXLayerID[]) must fire even though the later conforming MSDO-B \
         overwrote the live MSDO record; report was: {report}"
        );
    }
    {
        let mut data = Vec::new();
        for id in [1, 2] {
            data.extend(temporal_delimiter_obu());
            data.extend(global_lcr_obu_agreement(id, 0b1001, None, None, false));
            for xlayer in [0, 3] {
                data.extend(seq_header_obu_lcr_ref(xlayer, 0, 2, true, id));
                data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, xlayer, 0));
            }
        }
        assert_no_err(&validate(&data), "lcr/global-reference-mismatch");
    }
}

#[test]
fn lcr_global_group_checks_direct_and_local_references() {
    for (local_parent, peer_reference, expect_error) in [
        (None, 2, true),
        (None, 0, true),
        (Some(0), 1, true),
        (Some(2), 1, true),
        (Some(1), 1, false),
    ] {
        let mut data = temporal_delimiter_obu();
        for id in [1, 2] {
            data.extend(global_lcr_obu_agreement(id, 0b1001, None, None, false));
        }
        data.extend(seq_header_obu_lcr_ref(0, 0, 2, true, 1));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        if let Some(parent) = local_parent {
            data.extend(super::lcr_atlas::local_lcr_obu(3, parent, 1, None));
        }
        data.extend(seq_header_obu_lcr_ref(3, 1, 2, true, peer_reference));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 1));
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .any(|d| d.rule_id == "lcr/global-reference-mismatch"
                    && d.spec_section.as_deref() == Some("6.8.2")),
            expect_error,
            "{report}"
        );
    }
}

#[test]
fn lcr_global_group_excludes_retired_layers() {
    let mut data = temporal_delimiter_obu();
    data.extend(global_lcr_obu_agreement(1, 0b1001, None, None, false));
    for xlayer in [0, 3] {
        data.extend(seq_header_obu_lcr_ref(xlayer, 0, 2, true, 1));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, xlayer, 0));
    }
    data.extend(temporal_delimiter_obu());
    data.extend(seq_header_obu_lcr_ref(7, 1, 2, true, 0));
    data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 7, 1));
    data.extend(temporal_delimiter_obu());
    data.extend(frame_obu_direct_seq_ref_layer(7, 0, 0, 7, 1));
    assert_no_err(&validate(&data), "lcr/global-reference-mismatch");
}

#[test]
fn lcr_global_group_keeps_the_key_binding_across_inter_frames() {
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::types::ObuType;
    use splot_core::write::{BitWriter, write_annexb_obu};
    let fixture = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-xlayer3-7-9-shared-global-parent.obu"
    );
    let mut data = Vec::new();
    let mut x7_sequence = None;
    let mut tu = 0;
    let mut inserted = false;
    for envelope in parse_annex_b_obus(fixture).unwrap() {
        let header = envelope.header;
        if header.obu_type == ObuType::TemporalDelimiter {
            tu += 1;
        }
        if header.extended_layer_id.get() == 7 {
            if tu == 1 && header.obu_type == ObuType::SequenceHeader {
                x7_sequence = Some(envelope);
            }
            if tu == 2 && header.obu_type == ObuType::RegularTileGroup && !inserted {
                data.extend(super::lcr_atlas::local_lcr_obu(7, 0, 1, None));
                let sequence = x7_sequence.unwrap();
                let mut writer = BitWriter::new();
                write_annexb_obu(&mut writer, &sequence.header, sequence.payload).unwrap();
                data.extend(writer.into_bytes());
                inserted = true;
            }
        }
        let mut writer = BitWriter::new();
        write_annexb_obu(&mut writer, &header, envelope.payload).unwrap();
        data.extend(writer.into_bytes());
    }
    assert!(inserted);
    let report = Validator::new(true).validate_bytes(&data);
    assert_eq!(report.errors().count(), 0, "{report}");
}

#[test]
fn lcr_global_group_checks_a_peer_that_did_not_switch() {
    let mut data = temporal_delimiter_obu();
    data.extend(global_lcr_obu_agreement(1, 0b1001, None, None, false));
    for xlayer in [0, 3] {
        data.extend(seq_header_obu_lcr_ref(xlayer, 0, 2, true, 1));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, xlayer, 0));
    }
    data.extend(temporal_delimiter_obu());
    data.extend(global_lcr_obu_agreement(2, 0b1001, None, None, false));
    data.extend(seq_header_obu_lcr_ref(0, 0, 2, true, 2));
    data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
    assert_err_msg(
        &validate(&data),
        "lcr/global-reference-mismatch",
        "Extended layer 3",
    );
}
