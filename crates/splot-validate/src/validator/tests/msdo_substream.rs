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
    assert!(entries.len() >= 2);
    let mut b = Bits::default();
    tbits! { b; f((entries.len() - 2) as u32, 3), f(multistream_profile_idc, 5), f(level, 5), bit(0), bit(u8::from(large_index.is_none())) }
    if let Some(idx) = large_index {
        b.f(idx, 3);
    }
    for &(x, p, l, t) in entries {
        tbits! { b; f(x, 5), f(p, 5), f(l, 5), f(t, 1) }
    }
    tbits! { b; bit(u8::from(doh_constraint_flag)), bit(1) }
    annex_b_obu(0x50, &b.into_bytes())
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
    sequence_obu(
        xlayer,
        &seq_header_payload_ptl(seq_header_id, profile_idc, level_idx, tier_high, monotonic),
    )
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
    let rest = obus![
        seq_header_obu_ptl(0, 0, seq0.0, seq0.1, seq0.2, true),
        seq_header_obu_ptl(1, 1, seq1.0, seq1.1, seq1.2, true),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ];
    if msdo_first {
        obus![td(), msdo, rest]
    } else {
        obus![td(), rest, msdo]
    }
}

pub(in crate::validator::tests) fn doh_stream(
    msdo_first: bool,
    doh_flag: bool,
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    let msdo = msdo_obu_configured(31, doh_flag, &[(0, 21, 21, 0), (1, 21, 21, 0)]);
    let rest = obus![
        seq_header_obu_ptl(0, 0, 0, 0, false, monotonic_x0),
        seq_header_obu_ptl(1, 1, 0, 0, false, monotonic_x1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ];
    if msdo_first {
        obus![td(), msdo, rest]
    } else {
        obus![td(), rest, msdo]
    }
}

pub(in crate::validator::tests) fn msdo_identity_stream(units: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let mut data = Vec::new();
    for (make_rap, msdo) in units {
        data.extend(td());
        data.extend_from_slice(msdo);
        if *make_rap {
            data.extend(annex_b_obu(0x10, &[]));
        }
    }
    data
}

#[test]
fn msdo_substream_cases_1() {
    check_sec(
        &obus![
            td(),
            msdo_obu_configured(1, true, &[(0, 0, 0, 0), (1, 3, 0, 0)])
        ],
        "msdo/profile-below-substream-max",
        "6.6",
    );
    check_ok(
        &obus![
            td(),
            msdo_obu_configured(3, true, &[(0, 3, 0, 0), (1, 2, 0, 0)])
        ],
        "msdo/profile-below-substream-max",
    );
    check_msg(
        &obus![
            td(),
            msdo_obu_configured(7, true, &[(0, 7, 0, 0), (1, 7, 0, 0)])
        ],
        "annex-a/profile-reserved",
        "multistream_profile_idc",
    );
    check_ok(
        &obus![
            td(),
            msdo_obu_configured(4, true, &[(0, 0, 0, 0), (1, 0, 0, 0)])
        ],
        "annex-a/profile-reserved",
    );
}

#[test]
fn substream_level_exceeds_max_is_flagged_msdo_first() {
    check_sec(
        &substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0)),
        "msdo/substream-level-exceeds-max",
        "6.6",
    );
}

#[test]
fn msdo_substream_cases_2() {
    check_cases(&[
        (
            substream_ptl_stream(false, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0)),
            "msdo/substream-level-exceeds-max",
            true,
        ),
        (
            substream_ptl_stream(true, (0, 0, false), (4, 0, false), (4, 21, 0), (2, 21, 0)),
            "msdo/substream-profile-exceeds-max",
            true,
        ),
        (
            substream_ptl_stream(true, (0, 8, false), (0, 8, true), (0, 21, 1), (0, 21, 0)),
            "msdo/substream-tier-exceeds-max",
            true,
        ),
    ]);
    for data in [
        substream_ptl_stream(true, (0, 4, false), (0, 4, false), (0, 4, 0), (0, 4, 0)),
        obus![
            td(),
            msdo_obu_configured(31, true, &[(0, 4, 4, 0), (1, 4, 4, 0)]),
            seq_header_obu_ptl(1, 0, 0, 4, false, true),
            seq_header_obu_ptl(1, 1, 0, 8, false, true)
        ],
    ] {
        let r = validate(&data);
        assert!(
            !r.errors().any(|d| d.rule_id.starts_with("msdo/substream-")),
            "{r}"
        );
    }
}

#[test]
fn substream_max_suppressed_under_external_hls() {
    let data = substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0));
    let r = validate_opts(&data, &ext_hls_seqs(&[0, 1]));
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("msdo/substream-")),
        "{r}"
    );
}

#[test]
fn msdo_substream_batch_1() {
    let rule = "msdo/doh-constraint-required";
    check_sec(&doh_stream(true, false, true, false), rule, "6.6");
    check_cases(&[
        (doh_stream(false, false, true, false), rule, true),
        (doh_stream(true, true, true, false), rule, false),
        (doh_stream(true, false, true, true), rule, false),
        (
            obus![
                td(),
                seq_header_obu_ptl(0, 0, 0, 0, false, false),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
            ],
            rule,
            false,
        ),
        (
            obus![
                td(),
                msdo_obu_configured(31, false, &[(0, 21, 21, 0), (1, 21, 21, 0)]),
                seq_header_obu_ptl(0, 0, 0, 0, false, true),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
                td(),
                seq_header_obu_ptl(0, 1, 0, 0, false, false),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1),
                annex_b_obu(0x10, &[]),
                td()
            ],
            rule,
            false,
        ),
    ]);
    check_sec(
        &obus![
            td(),
            seq_header_obu_ptl(0, 0, 0, 0, false, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            td(),
            msdo_obu_configured(31, false, &[(0, 21, 21, 0), (1, 21, 21, 0)]),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ],
        rule,
        "6.6",
    );
    for (first, second) in [
        ((1, 21, 8, 0), (1, 21, 4, 0)),
        ((1, 21, 4, 0), (1, 21, 8, 0)),
    ] {
        check_sec(
            &obus![
                td(),
                msdo_obu_configured(31, true, &[(0, 21, 21, 0), first, second]),
                seq_header_obu_ptl(0, 0, 0, 0, false, true),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
                seq_header_obu_ptl(1, 1, 0, 6, false, true),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
            ],
            "msdo/substream-level-exceeds-max",
            "6.6",
        );
    }
}

#[test]
fn non_rap_changed_msdo_is_flagged() {
    let a = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    let b = msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    check_sec(
        &obus![msdo_identity_stream(&[(true, a), (false, b)]), td()],
        "msdo/non-rap-not-identical",
        "7.3.8.2",
    );
}

#[test]
fn msdo_substream_cases_4() {
    let a = msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    let b = msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]);
    let rule = "msdo/non-rap-not-identical";
    check_cases(&[
        (
            msdo_identity_stream(&[(true, a.clone()), (false, a.clone())]),
            rule,
            false,
        ),
        (
            msdo_identity_stream(&[(true, a.clone()), (true, b.clone())]),
            rule,
            false,
        ),
        (msdo_identity_stream(&[(true, a), (false, b)]), rule, true),
    ]);
    for level in [21, 22, 30, 31] {
        let r = validate(&msdo_with_allocation(
            0,
            true,
            &[(0, 0, 4, 0), (1, 0, 4, 0)],
            None,
            level,
        ));
        let err = r.errors().find(|d| d.rule_id == "annex-a/level-reserved");
        if (22..=30).contains(&level) {
            assert_eq!(
                err.and_then(|d| d.byte_offset)
                    .map(splot_core::span::ByteOffset::get),
                Some(1),
                "{r}"
            );
        } else {
            assert!(err.is_none(), "{r}");
        }
    }
}
