// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) type SubStreamEntry = (u32, u32, u32, u32);

pub(in crate::validator::tests) fn msdo_obu_configured(
    multistream_profile_idc: u32,
    doh_constraint_flag: bool,
    entries: &[SubStreamEntry],
) -> Vec<u8> {
    msdo_with_allocation(
        multistream_profile_idc,
        doh_constraint_flag,
        entries,
        None,
        0,
    )
}

pub(in crate::validator::tests) fn msdo_with_allocation(
    multistream_profile_idc: u32,
    doh_constraint_flag: bool,
    entries: &[SubStreamEntry],
    large_index: Option<u32>,
    level: u32,
) -> Vec<u8> {
    assert!(entries.len() >= 2, "an MSDO has at least 2 sub-streams");
    let num_streams_minus_2 = (entries.len() - 2) as u32;
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(num_streams_minus_2, 3) }
    crate::validator::tests::fixtures::tbits! { bits; f(multistream_profile_idc, 5) }
    crate::validator::tests::fixtures::tbits! { bits; f(level, 5), bit(0) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(large_index.is_none())) }
    if let Some(index) = large_index {
        bits.f(index, 3);
    }
    for &(sub_xlayer_id, max_profile, max_level, max_tier) in entries {
        crate::validator::tests::fixtures::tbits! { bits; f(sub_xlayer_id, 5) }
        crate::validator::tests::fixtures::tbits! { bits; f(max_profile, 5), f(max_level, 5) }
        crate::validator::tests::fixtures::tbits! { bits; f(max_tier, 1) }
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(doh_constraint_flag)) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1) }
    annex_b_obu(0x50, &bits.into_bytes())
}

pub(in crate::validator::tests) fn seq_header_payload_ptl(
    seq_header_id: u32,
    profile_idc: u32,
    level_idx: u32,
    tier_high: bool,
    monotonic: bool,
) -> Vec<u8> {
    seq_header_payload_lcr_ref(
        seq_header_id,
        profile_idc,
        level_idx,
        tier_high,
        monotonic,
        0,
        0,
    )
}

pub(in crate::validator::tests) fn seq_header_obu_ptl(
    xlayer: u8,
    seq_header_id: u32,
    profile_idc: u32,
    level_idx: u32,
    tier_high: bool,
    monotonic: bool,
) -> Vec<u8> {
    let payload =
        seq_header_payload_ptl(seq_header_id, profile_idc, level_idx, tier_high, monotonic);
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

#[test]
fn msdo_substream_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(1, true, &[(0, 0, 0, 0), (1, 3, 0, 0)])
        ];
        let report = validate(&data);
        assert_err_sec(&report, "msdo/profile-below-substream-max", "6.6");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(3, true, &[(0, 3, 0, 0), (1, 2, 0, 0)])
        ];
        assert_no_err(&validate(&data), "msdo/profile-below-substream-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(7, true, &[(0, 7, 0, 0), (1, 7, 0, 0)])
        ];
        assert_err_msg(
            &validate(&data),
            "annex-a/profile-reserved",
            "multistream_profile_idc",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(4, true, &[(0, 0, 0, 0), (1, 0, 0, 0)])
        ];
        assert_no_err(&validate(&data), "annex-a/profile-reserved");
    }
}

pub(in crate::validator::tests) fn substream_ptl_stream(
    msdo_first: bool,
    seq0: (u32, u32, bool),
    seq1: (u32, u32, bool),
    ceil0: (u32, u32, u32),
    ceil1: (u32, u32, u32),
) -> Vec<u8> {
    let msdo = msdo_obu_configured(
        31,
        true,
        &[
            (0, ceil0.0, ceil0.1, ceil0.2),
            (1, ceil1.0, ceil1.1, ceil1.2),
        ],
    );
    let headers_and_frames = {
        obus![
            seq_header_obu_ptl(0, 0, seq0.0, seq0.1, seq0.2, true),
            seq_header_obu_ptl(1, 1, seq1.0, seq1.1, seq1.2, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ]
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
fn substream_level_exceeds_max_is_flagged_msdo_first() {
    let data = substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0));
    assert_err_sec(&validate(&data), "msdo/substream-level-exceeds-max", "6.6");
}

#[test]
fn msdo_substream_cases_2() {
    {
        let data = substream_ptl_stream(false, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0));
        assert_err(&validate(&data), "msdo/substream-level-exceeds-max");
    }
    {
        let data = substream_ptl_stream(true, (0, 4, false), (0, 4, false), (0, 4, 0), (0, 4, 0));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("msdo/substream-")),
            "equality must pass; report was: {report}"
        );
    }
    {
        let data = substream_ptl_stream(true, (0, 0, false), (4, 0, false), (4, 21, 0), (2, 21, 0));
        assert_err(&validate(&data), "msdo/substream-profile-exceeds-max");
    }
    {
        let data = substream_ptl_stream(true, (0, 8, false), (0, 8, true), (0, 21, 1), (0, 21, 0));
        assert_err(&validate(&data), "msdo/substream-tier-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, true, &[(0, 4, 4, 0), (1, 4, 4, 0)]),
            seq_header_obu_ptl(1, 0, 0, 4, false, true),
            seq_header_obu_ptl(1, 1, 0, 8, false, true)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("msdo/substream-")),
            "an unconfirmed staged header must not be checked; report was: {report}"
        );
    }
}

#[test]
fn substream_max_suppressed_under_external_hls() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let data = substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0));
    let options = ValidationOptions {
        external_hls: ExternalHlsMode::Provided(
            ExternalHlsSet::new()
                .with_sequence_header_id(0)
                .with_sequence_header_id(1),
        ),
    };
    let report = validate_opts(&data, &options);
    assert!(
        !report
            .errors()
            .any(|d| d.rule_id.starts_with("msdo/substream-")),
        "external HLS suppresses the substream-max agreement; report was: {report}"
    );
}

pub(in crate::validator::tests) fn doh_stream(
    msdo_first: bool,
    doh_flag: bool,
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    let msdo = msdo_obu_configured(31, doh_flag, &[(0, 21, 21, 0), (1, 21, 21, 0)]);
    let headers_and_frames = {
        obus![
            seq_header_obu_ptl(0, 0, 0, 0, false, monotonic_x0),
            seq_header_obu_ptl(1, 1, 0, 0, false, monotonic_x1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ]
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
fn msdo_substream_batch_1() {
    {
        {
            let data = doh_stream(true, false, true, false);
            assert_err_sec(&validate(&data), "msdo/doh-constraint-required", "6.6");
        }
        {
            let data = doh_stream(false, false, true, false);
            assert_err(&validate(&data), "msdo/doh-constraint-required");
        }
        {
            let data = doh_stream(true, true, true, false);
            assert_no_err(&validate(&data), "msdo/doh-constraint-required");
        }
        {
            let data = doh_stream(true, false, true, true);
            assert_no_err(&validate(&data), "msdo/doh-constraint-required");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                seq_header_obu_ptl(0, 0, 0, 0, false, false),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
            ];
            assert_no_err(&validate(&data), "msdo/doh-constraint-required");
        }
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 21, 21, 0), (1, 21, 21, 0)],),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 1, 0, 0, false, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1),
            annex_b_obu(0x10, &[]),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "msdo/doh-constraint-required");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            msdo_obu_configured(31, false, &[(0, 21, 21, 0), (1, 21, 21, 0)],),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_err_sec(&validate(&data), "msdo/doh-constraint-required", "6.6");
    }
    {
        for (first, second) in [
            ((1, 21, 8, 0), (1, 21, 4, 0)),
            ((1, 21, 4, 0), (1, 21, 8, 0)),
        ] {
            let data = obus![
                temporal_delimiter_obu(),
                msdo_obu_configured(31, true, &[(0, 21, 21, 0), first, second],),
                seq_header_obu_ptl(0, 0, 0, 0, false, true),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
                seq_header_obu_ptl(1, 1, 0, 6, false, true),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
            ];
            assert_err_sec(&validate(&data), "msdo/substream-level-exceeds-max", "6.6");
        }
    }
}

pub(in crate::validator::tests) fn msdo_identity_stream(units: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let mut data = Vec::new();
    for (make_rap, msdo) in units {
        data.extend(temporal_delimiter_obu());
        data.extend_from_slice(msdo);
        if *make_rap {
            data.extend(annex_b_obu(0x10, &[]));
        }
    }
    data
}

#[test]
fn non_rap_changed_msdo_is_flagged() {
    let msdo_a = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    let msdo_b = msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    let data = obus![
        msdo_identity_stream(&[(true, msdo_a), (false, msdo_b),]),
        temporal_delimiter_obu()
    ];
    assert_err_sec(&validate(&data), "msdo/non-rap-not-identical", "7.3.8.2");
}

#[test]
fn msdo_substream_cases_4() {
    {
        let msdo = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = msdo_identity_stream(&[(true, msdo.clone()), (false, msdo)]);
        assert_no_err(&validate(&data), "msdo/non-rap-not-identical");
    }
    {
        let msdo_a = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let msdo_b = msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = msdo_identity_stream(&[(true, msdo_a), (true, msdo_b)]);
        assert_no_err(&validate(&data), "msdo/non-rap-not-identical");
    }
    {
        let msdo_a = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let msdo_b = msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
        let data = msdo_identity_stream(&[(true, msdo_a), (false, msdo_b)]);
        assert_err(&validate(&data), "msdo/non-rap-not-identical");
    }
    {
        for level in [21, 22, 30, 31] {
            let data = msdo_with_allocation(0, true, &[(0, 0, 4, 0), (1, 0, 4, 0)], None, level);
            let report = validate(&data);
            let err = report
                .errors()
                .find(|d| d.rule_id == "annex-a/level-reserved");
            if (22..=30).contains(&level) {
                assert_eq!(
                    err.and_then(|d| d.byte_offset)
                        .map(splot_core::span::ByteOffset::get),
                    Some(1),
                    "{report}"
                );
            } else {
                assert!(err.is_none(), "{report}");
            }
        }
    }
}
