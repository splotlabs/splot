// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) type SubStreamEntry = (u32, u32, u32, u32);

pub(crate) fn msdo_obu_configured(prof: u32, doh: bool, entries: &[SubStreamEntry]) -> Vec<u8> {
    msdo_with_allocation(prof, doh, entries, None, 0)
}
pub(crate) fn msdo_with_allocation(
    prof: u32,
    doh: bool,
    entries: &[SubStreamEntry],
    large: Option<u32>,
    lvl: u32,
) -> Vec<u8> {
    assert!(entries.len() >= 2);
    let mut b = Bits::default();
    tbits! { b; f((entries.len() - 2) as u32, 3), f(prof, 5), f(lvl, 5), bit(0), bit(u8::from(large.is_none())) }
    if let Some(idx) = large {
        b.f(idx, 3);
    }
    for &(x, p, l, t) in entries {
        tbits! { b; f(x, 5), f(p, 5), f(l, 5), f(t, 1) }
    }
    tbits! { b; bit(u8::from(doh)), bit(1) }
    annex_b_obu(0x50, &b.into_bytes())
}
pub(crate) fn seq_header_payload_ptl(id: u32, p: u32, l: u32, tier: bool, mono: bool) -> Vec<u8> {
    seq_header_payload_lcr_ref(id, p, l, tier, mono, 0, 0)
}
pub(crate) fn seq_header_obu_ptl(
    x: u8,
    id: u32,
    p: u32,
    l: u32,
    tier: bool,
    mono: bool,
) -> Vec<u8> {
    sequence_obu(x, &seq_header_payload_ptl(id, p, l, tier, mono))
}
fn clk_x(x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, x, seq)
}
pub(crate) fn substream_ptl_stream(
    msdo_first: bool,
    s0: (u32, u32, bool),
    s1: (u32, u32, bool),
    c0: (u32, u32, u32),
    c1: (u32, u32, u32),
) -> Vec<u8> {
    let m = msdo_obu_configured(31, true, &[(0, c0.0, c0.1, c0.2), (1, c1.0, c1.1, c1.2)]);
    let rest = obus![
        seq_header_obu_ptl(0, 0, s0.0, s0.1, s0.2, true),
        seq_header_obu_ptl(1, 1, s1.0, s1.1, s1.2, true),
        clk_x(0, 0),
        clk_x(1, 1)
    ];
    if msdo_first {
        obus![td(), m, rest]
    } else {
        obus![td(), rest, m]
    }
}
pub(crate) fn doh_stream(msdo_first: bool, doh: bool, m0: bool, m1: bool) -> Vec<u8> {
    let m = msdo_obu_configured(31, doh, &[(0, 21, 21, 0), (1, 21, 21, 0)]);
    let rest = obus![
        seq_header_obu_ptl(0, 0, 0, 0, false, m0),
        seq_header_obu_ptl(1, 1, 0, 0, false, m1),
        clk_x(0, 0),
        clk_x(1, 1)
    ];
    if msdo_first {
        obus![td(), m, rest]
    } else {
        obus![td(), rest, m]
    }
}
pub(crate) fn msdo_identity_stream(units: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let mut data = Vec::new();
    for (rap, msdo) in units {
        data.extend(td());
        data.extend_from_slice(msdo);
        if *rap {
            data.extend(annex_b_obu(0x10, &[]));
        }
    }
    data
}

#[test]
fn msdo_substream_cases_1() {
    chk!(sec "msdo/profile-below-substream-max", "6.6"; td(), msdo_obu_configured(1, true, &[(0, 0, 0, 0), (1, 3, 0, 0)]));
    chk!(ok "msdo/profile-below-substream-max"; td(), msdo_obu_configured(3, true, &[(0, 3, 0, 0), (1, 2, 0, 0)]));
    chk!(msg "annex-a/profile-reserved", "multistream_profile_idc"; td(), msdo_obu_configured(7, true, &[(0, 7, 0, 0), (1, 7, 0, 0)]));
    chk!(ok "annex-a/profile-reserved"; td(), msdo_obu_configured(4, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]));
}

#[test]
fn substream_level_exceeds_max_is_flagged_msdo_first() {
    chk!(sec "msdo/substream-level-exceeds-max", "6.6"; substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0)));
}

#[test]
fn msdo_substream_cases_2() {
    chk_cases! {
        "msdo/substream-level-exceeds-max" => [substream_ptl_stream(false, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0))] => true;
        "msdo/substream-profile-exceeds-max" => [substream_ptl_stream(true, (0, 0, false), (4, 0, false), (4, 21, 0), (2, 21, 0))] => true;
        "msdo/substream-tier-exceeds-max" => [substream_ptl_stream(true, (0, 8, false), (0, 8, true), (0, 21, 1), (0, 21, 0))] => true;
    }
    let no_sub = |r: ValidationReport| {
        assert!(
            !r.errors().any(|d| d.rule_id.starts_with("msdo/substream-")),
            "{r}"
        );
    };
    no_sub(validate(&substream_ptl_stream(
        true,
        (0, 4, false),
        (0, 4, false),
        (0, 4, 0),
        (0, 4, 0),
    )));
    no_sub(validate(&obus![
        td(),
        msdo_obu_configured(31, true, &[(0, 4, 4, 0), (1, 4, 4, 0)]),
        seq_header_obu_ptl(1, 0, 0, 4, false, true),
        seq_header_obu_ptl(1, 1, 0, 8, false, true)
    ]));
    no_sub(validate_opts(
        &substream_ptl_stream(true, (0, 4, false), (0, 8, false), (0, 21, 0), (0, 4, 0)),
        &ext_hls_seqs(&[0, 1]),
    ));
}

#[test]
fn msdo_substream_batch_1() {
    let (rule, m21) = ("msdo/doh-constraint-required", |doh| {
        msdo_obu_configured(31, doh, &[(0, 21, 21, 0), (1, 21, 21, 0)])
    });
    chk!(sec rule, "6.6"; doh_stream(true, false, true, false));
    chk_cases! {
        rule =>
            [doh_stream(false, false, true, false)] => true,
            [doh_stream(true, true, true, false)] => false,
            [doh_stream(true, false, true, true)] => false,
            [td(), seq_header_obu_ptl(0, 0, 0, 0, false, false), clk_x(0, 0)] => false,
            [td(), m21(false), seq_header_obu_ptl(0, 0, 0, 0, false, true), clk_x(0, 0), td(), seq_header_obu_ptl(0, 1, 0, 0, false, false), frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1), annex_b_obu(0x10, &[]), td()] => false;
    }
    chk!(sec rule, "6.6"; td(), seq_header_obu_ptl(0, 0, 0, 0, false, false), frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0), td(), m21(false), clk_x(0, 0));
    for (a, b) in [
        ((1, 21, 8, 0), (1, 21, 4, 0)),
        ((1, 21, 4, 0), (1, 21, 8, 0)),
    ] {
        chk!(sec "msdo/substream-level-exceeds-max", "6.6"; td(), msdo_obu_configured(31, true, &[(0, 21, 21, 0), a, b]), seq_header_obu_ptl(0, 0, 0, 0, false, true), clk_x(0, 0), seq_header_obu_ptl(1, 1, 0, 6, false, true), clk_x(1, 1));
    }
}

#[test]
fn non_rap_changed_msdo_is_flagged() {
    let (a, b) = (
        msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
        msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
    );
    chk!(sec "msdo/non-rap-not-identical", "7.3.8.2"; msdo_identity_stream(&[(true, a), (false, b)]), td());
}

#[test]
fn msdo_substream_cases_4() {
    let (a, b) = (
        msdo_obu_configured(2, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
        msdo_obu_configured(3, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
    );
    chk_cases! {
        "msdo/non-rap-not-identical" =>
            [msdo_identity_stream(&[(true, a.clone()), (false, a.clone())])] => false,
            [msdo_identity_stream(&[(true, a.clone()), (true, b.clone())])] => false,
            [msdo_identity_stream(&[(true, a), (false, b)])] => true;
    }
    for lvl in [21, 22, 30, 31] {
        let r = validate(&msdo_with_allocation(
            0,
            true,
            &[(0, 0, 4, 0), (1, 0, 4, 0)],
            None,
            lvl,
        ));
        let off = r
            .errors()
            .find(|d| d.rule_id == "annex-a/level-reserved")
            .and_then(|d| d.byte_offset)
            .map(splot_core::span::ByteOffset::get);
        assert_eq!(off, (22..=30).contains(&lvl).then_some(1), "{r}");
    }
}
