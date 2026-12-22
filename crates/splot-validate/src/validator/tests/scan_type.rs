// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn scan_type_unit(pic_struct: u8) -> [u8; 1] {
    [pic_struct << 3]
}
pub(crate) fn global_scan_type_obu(first: u8, ps: u8) -> Vec<u8> {
    metadata_short_obu_at(31, first, 8, &scan_type_unit(ps))
}
pub(crate) fn content_interpretation_scan_obu_at(
    x: u8,
    m: u8,
    scan: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(scan, 2), zeros(3), bit(u8::from(timing.is_some())), f(0, 2) }
    if let Some(t) = timing {
        tbits! { b; f(t.display_tick, 32), f(t.time_scale, 32), bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            b.uvlc(t.num_ticks_minus_1);
        }
    }
    b.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, m, x), &b.into_bytes())
}
pub(crate) fn content_interpretation_scan_obu(scan: u32, timing: Option<CiTiming>) -> Vec<u8> {
    content_interpretation_scan_obu_at(0, 0, scan, timing)
}
pub(crate) fn open_loop_key_obu() -> Vec<u8> {
    annex_b_obu(0x14, &[])
}
fn seq01() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 1))
}

#[test]
fn scan_type_cases_1() {
    let (s, g0, g3, ci1) = (
        seq01(),
        global_scan_type_obu(0x00, 0),
        global_scan_type_obu(0x00, 3),
        content_interpretation_scan_obu(1, None),
    );
    let inc = "metadata/scan-type-pic-struct-group-inconsistent";
    chk_cases! {
        inc =>
            [td(), &g0, &g3] => true, [td(), &g0, td(), &g3] => true, [td(), &g0, td(), &g3, annex_b_obu(0x10, &[])] => false,
            [td(), &g0, &s, metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(3))] => true,
            [td(), &s, metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(0)), global_scan_type_obu(0x80, 3)] => true;
        "metadata/scan-type-ci-scan-type-mismatch" =>
            [td(), &s, &ci1, global_scan_type_obu(0x80, 3)] => true, [td(), &s, &ci1, global_scan_type_obu(0x80, 0)] => false;
    }
    let r = validate(&obus![td(), global_scan_type_obu(0x00, 13), &g0, &g3]);
    assert_err(&r, "metadata/scan-type-pic-struct-reserved");
    assert_err_count(&r, inc, 1);
    chk!(cnt "metadata/scan-type-ci-scan-type-mismatch", 1; td(), &g3, &s, &ci1, &ci1);
}

#[test]
fn scan_type_frame_doubling_requires_equal_picture_interval() {
    let (s, unequal) = (
        seq01(),
        CiTiming {
            equal_picture_interval: false,
            ..BASE_TIMING
        },
    );
    chk_cases! {
        "metadata/scan-type-equal-picture-interval-required" =>
            [td(), &s, content_interpretation_scan_obu(1, Some(unequal)), global_scan_type_obu(0x80, 7)] => true,
            [td(), &s, content_interpretation_scan_obu(1, Some(BASE_TIMING)), global_scan_type_obu(0x80, 7)] => false,
            [td(), &s, content_interpretation_scan_obu(1, None), global_scan_type_obu(0x80, 7)] => false;
    }
}

#[test]
fn scan_type_without_ci_warns_unestablished_at_eos() {
    let r = validate(&obus![td(), global_scan_type_obu(0x00, 0)]);
    assert_warn(&r, "metadata/scan-type-ci-scan-type-unestablished");
    assert!(only_lacks_coded_layer(&r), "{r}");
    chk!(nowarn "metadata/scan-type-ci-scan-type-unestablished"; td(), seq01(), content_interpretation_scan_obu(1, None), global_scan_type_obu(0x80, 0));
}

#[test]
fn scan_type_cases_2() {
    let (s, g0, ci) = (
        seq01(),
        global_scan_type_obu(0x00, 0),
        content_interpretation_scan_obu_at,
    );
    let r = validate(&obus![td(), &g0, td(), annex_b_obu(0x10, &[])]);
    assert_eq!(
        r.warnings()
            .filter(|d| d.rule_id == "metadata/scan-type-ci-scan-type-unestablished")
            .count(),
        1
    );
    let r = validate(&obus![td(), &g0, &s, ci(0, 0, 1, None), ci(0, 1, 2, None)]);
    assert_err_count(&r, "metadata/scan-type-ci-scan-type-mismatch", 1);
    assert_no_err(&r, "content-interpretation/repeated-ci-not-identical");
    chk!(err "metadata/scan-type-ci-scan-type-mismatch"; td(), &g0, sequence_header_obu_for_xlayer(0, 0, 1), ci(0, 0, 1, None), sequence_header_obu_for_xlayer(1, 0, 1), ci(1, 0, 2, None));
    let unequal = CiTiming {
        equal_picture_interval: false,
        ..BASE_TIMING
    };
    chk!(err "metadata/scan-type-equal-picture-interval-required"; td(), global_scan_type_obu(0x00, 7), &s, ci(0, 0, 1, None), ci(0, 1, 1, Some(unequal)));
    let r = validate(&obus![td(), &g0, &s, ci(0, 0, 1, None), ci(0, 0, 2, None)]);
    assert_err(&r, "content-interpretation/repeated-ci-not-identical");
    assert_err_count(&r, "metadata/scan-type-ci-scan-type-mismatch", 1);
}

#[test]
fn conflicts_with_many_observations_are_summarized() {
    let low = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let timecode = annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
    );
    let ci = |i: u32| content_interpretation_scan_obu(2 + i % 2, None);
    let many = |n: u32| (0..n).flat_map(ci).collect::<Vec<_>>();
    let (scan, scan_rule) = (
        global_scan_type_obu(0x00, 0),
        "metadata/scan-type-ci-scan-type-mismatch",
    );
    let rate_rule = "metadata/timecode-n-frames-exceeds-rate";
    for (rule, observation, next_tu, cis, findings, last_omitted) in [
        (scan_rule, &scan, false, many(4), 4, 1023),
        (scan_rule, &scan, true, many(2000), 1025, 999_423),
        (
            rate_rule,
            &timecode,
            false,
            content_interpretation_obu(0, 0, Some(low)),
            1,
            1023,
        ),
    ] {
        let boundary = if next_tu { td() } else { Vec::new() };
        let r = validate(&obus![
            td(),
            seq01(),
            observation.repeat(1024),
            boundary,
            cis
        ]);
        assert_err_count(&r, rule, findings);
        let last = r.errors().filter(|d| d.rule_id == rule).last().unwrap();
        let summary = format!("(and {last_omitted} more violations of this rule)");
        assert!(last.message.ends_with(&summary), "{}", last.message);
    }
}

#[test]
fn scan_type_batch_1() {
    let (s, ci2) = (seq01(), content_interpretation_scan_obu(2, None));
    chk!(ok "metadata/scan-type-ci-scan-type-mismatch"; td(), &s, annex_b_obu(0x10, &[]), &ci2, td(), open_loop_key_obu(), td(), global_scan_type_obu(0x00, 0));
    chk!(both "metadata/scan-type-ci-scan-type-mismatch", "content-interpretation/repeated-ci-not-identical"; td(), &s, annex_b_obu(0x10, &[]), &ci2, td(), open_loop_key_obu(), &ci2, global_scan_type_obu(0x80, 0));
    chk_cases! {
        "metadata/scan-type-ci-scan-type-mismatch" =>
            [td(), global_scan_type_obu(0x00, 0), &s, td(), &ci2, open_loop_key_obu()] => false,
            [td(), global_scan_type_obu(0x00, 0), &s, td(), open_loop_key_obu(), &ci2] => false;
    }
}

#[test]
fn scan_type_cases_3() {
    let (s, ci2, g0) = (
        seq01(),
        content_interpretation_scan_obu(2, None),
        global_scan_type_obu(0x00, 0),
    );
    for rap in [annex_b_obu(0x10, &[]), open_loop_key_obu()] {
        chk!(both "metadata/scan-type-ci-scan-type-mismatch", "content-interpretation/repeated-ci-not-identical"; td(), &s, &ci2, td(), &g0, &ci2, rap);
    }
    chk!(cnt "metadata/scan-type-ci-scan-type-mismatch", 1; td(), &s, &ci2, td(), &ci2, &g0, annex_b_obu(0x10, &[]));
    let other = CiTiming {
        time_scale: 60000,
        ..BASE_TIMING
    };
    chk_cases! {
        "content-interpretation/repeated-ci-not-identical" => [td(), &s, content_interpretation_scan_obu(1, None), td(), open_loop_key_obu(), &ci2] => true;
        "sequence-header/timing-time-scale-mismatch" => [td(), &s, content_interpretation_obu(0, 0, Some(BASE_TIMING)), td(), open_loop_key_obu(), content_interpretation_obu(1, 0, Some(other))] => true;
        "obu-order/global-hls-after-coded-layer" =>
            [td(), sequence_header_obu_for_xlayer(0, 1, 1), annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]), annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x08, 0x04, 0x80])] => true,
            [td(), sequence_header_obu_for_xlayer(0, 1, 1), annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]), annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x88, 0x04, 0x80])] => false;
        "obu-order/xlayer-order-not-ascending" => [td(), sequence_header_obu_for_xlayer(0, 1, 1), sequence_header_obu_for_xlayer(1, 1, 1), annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[0x08, 0x04, 0x80])] => true;
    }
}
