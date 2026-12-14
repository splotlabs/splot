// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn scan_type_unit(pic_struct: u8) -> [u8; 1] {
    [pic_struct << 3]
}

pub(in crate::validator::tests) fn global_scan_type_obu(first: u8, pic_struct: u8) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &metadata_short_payload(first, 8, &scan_type_unit(pic_struct)),
    )
}

pub(in crate::validator::tests) fn content_interpretation_scan_obu_at(
    xlayer: u8,
    mlayer: u8,
    scan_type_idc: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(scan_type_idc, 2), zeros(3), bit(u8::from(timing.is_some())), f(0, 2) }
    if let Some(t) = timing {
        tbits! { b; f(t.display_tick, 32), f(t.time_scale, 32), bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            b.uvlc(t.num_ticks_minus_1);
        }
    }
    b.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, mlayer, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_scan_obu(
    scan_type_idc: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    content_interpretation_scan_obu_at(0, 0, scan_type_idc, timing)
}

pub(in crate::validator::tests) fn open_loop_key_obu() -> Vec<u8> {
    annex_b_obu(0x14, &[])
}

fn seq01() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 1))
}

#[test]
fn scan_type_cases_1() {
    let s = seq01();
    let g0 = global_scan_type_obu(0x00, 0);
    let g3 = global_scan_type_obu(0x00, 3);
    let ci1 = content_interpretation_scan_obu(1, None);
    let inc = "metadata/scan-type-pic-struct-group-inconsistent";
    check_cases(&[
        (obus![td(), &g0, &g3], inc, true),
        (obus![td(), &g0, td(), &g3], inc, true),
        (
            obus![td(), &g0, td(), &g3, annex_b_obu(0x10, &[])],
            inc,
            false,
        ),
        (
            obus![
                td(),
                &g0,
                &s,
                metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(3))
            ],
            inc,
            true,
        ),
        (
            obus![
                td(),
                &s,
                metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(0)),
                global_scan_type_obu(0x80, 3)
            ],
            inc,
            true,
        ),
        (
            obus![td(), &s, &ci1, global_scan_type_obu(0x80, 3)],
            "metadata/scan-type-ci-scan-type-mismatch",
            true,
        ),
        (
            obus![td(), &s, &ci1, global_scan_type_obu(0x80, 0)],
            "metadata/scan-type-ci-scan-type-mismatch",
            false,
        ),
    ]);
    let r = validate(&obus![td(), global_scan_type_obu(0x00, 13), &g0, &g3]);
    assert_err(&r, "metadata/scan-type-pic-struct-reserved");
    assert_err_count(&r, inc, 1);
    check_cnt(
        &obus![td(), &g3, &s, &ci1, &ci1],
        "metadata/scan-type-ci-scan-type-mismatch",
        1,
    );
}

#[test]
fn scan_type_frame_doubling_requires_equal_picture_interval() {
    let s = seq01();
    let unequal = CiTiming {
        equal_picture_interval: false,
        ..BASE_TIMING
    };
    let rule = "metadata/scan-type-equal-picture-interval-required";
    for (timing, expect) in [
        (Some(unequal), true),
        (Some(BASE_TIMING), false),
        (None, false),
    ] {
        let data = obus![
            td(),
            &s,
            content_interpretation_scan_obu(1, timing),
            global_scan_type_obu(0x80, 7)
        ];
        if expect {
            check_err(&data, rule);
        } else {
            check_ok(&data, rule);
        }
    }
}

#[test]
fn scan_type_without_ci_warns_unestablished_at_eos() {
    let r = validate(&obus![td(), global_scan_type_obu(0x00, 0)]);
    assert_warn(&r, "metadata/scan-type-ci-scan-type-unestablished");
    assert!(only_lacks_coded_layer(&r), "{r}");
    let r = validate(&obus![
        td(),
        seq01(),
        content_interpretation_scan_obu(1, None),
        global_scan_type_obu(0x80, 0)
    ]);
    assert!(
        !has_warning(&r, "metadata/scan-type-ci-scan-type-unestablished"),
        "{r}"
    );
}

#[test]
fn scan_type_cases_2() {
    let s = seq01();
    let g0 = global_scan_type_obu(0x00, 0);
    let r = validate(&obus![td(), &g0, td(), annex_b_obu(0x10, &[])]);
    assert_eq!(
        r.warnings()
            .filter(|d| d.rule_id == "metadata/scan-type-ci-scan-type-unestablished")
            .count(),
        1
    );
    let r = validate(&obus![
        td(),
        &g0,
        &s,
        content_interpretation_scan_obu_at(0, 0, 1, None),
        content_interpretation_scan_obu_at(0, 1, 2, None)
    ]);
    assert_err_count(&r, "metadata/scan-type-ci-scan-type-mismatch", 1);
    assert_no_err(&r, "content-interpretation/repeated-ci-not-identical");
    check_err(
        &obus![
            td(),
            &g0,
            sequence_header_obu_for_xlayer(0, 0, 1),
            content_interpretation_scan_obu_at(0, 0, 1, None),
            sequence_header_obu_for_xlayer(1, 0, 1),
            content_interpretation_scan_obu_at(1, 0, 2, None)
        ],
        "metadata/scan-type-ci-scan-type-mismatch",
    );
    let unequal = CiTiming {
        equal_picture_interval: false,
        ..BASE_TIMING
    };
    check_err(
        &obus![
            td(),
            global_scan_type_obu(0x00, 7),
            &s,
            content_interpretation_scan_obu_at(0, 0, 1, None),
            content_interpretation_scan_obu_at(0, 1, 1, Some(unequal))
        ],
        "metadata/scan-type-equal-picture-interval-required",
    );
    let r = validate(&obus![
        td(),
        &g0,
        &s,
        content_interpretation_scan_obu_at(0, 0, 1, None),
        content_interpretation_scan_obu_at(0, 0, 2, None)
    ]);
    assert_err(&r, "content-interpretation/repeated-ci-not-identical");
    assert_err_count(&r, "metadata/scan-type-ci-scan-type-mismatch", 1);
}

#[test]
fn scan_type_batch_1() {
    let s = seq01();
    let ci2 = content_interpretation_scan_obu(2, None);
    check_ok(
        &obus![
            td(),
            &s,
            annex_b_obu(0x10, &[]),
            &ci2,
            td(),
            open_loop_key_obu(),
            td(),
            global_scan_type_obu(0x00, 0)
        ],
        "metadata/scan-type-ci-scan-type-mismatch",
    );
    let r = validate(&obus![
        td(),
        &s,
        annex_b_obu(0x10, &[]),
        &ci2,
        td(),
        open_loop_key_obu(),
        &ci2,
        global_scan_type_obu(0x80, 0)
    ]);
    assert_err(&r, "metadata/scan-type-ci-scan-type-mismatch");
    assert_no_err(&r, "content-interpretation/repeated-ci-not-identical");
    for ci_first in [true, false] {
        let mut data = obus![td(), global_scan_type_obu(0x00, 0), &s, td()];
        if ci_first {
            data.extend(&ci2);
            data.extend(open_loop_key_obu());
        } else {
            data.extend(open_loop_key_obu());
            data.extend(&ci2);
        }
        check_ok(&data, "metadata/scan-type-ci-scan-type-mismatch");
    }
}

#[test]
fn scan_type_cases_3() {
    let s = seq01();
    let ci2 = content_interpretation_scan_obu(2, None);
    let g0 = global_scan_type_obu(0x00, 0);
    for rap in [annex_b_obu(0x10, &[]), open_loop_key_obu()] {
        let r = validate(&obus![td(), &s, &ci2, td(), &g0, &ci2, rap]);
        assert_err(&r, "metadata/scan-type-ci-scan-type-mismatch");
        assert_no_err(&r, "content-interpretation/repeated-ci-not-identical");
    }
    check_cnt(
        &obus![td(), &s, &ci2, td(), &ci2, &g0, annex_b_obu(0x10, &[])],
        "metadata/scan-type-ci-scan-type-mismatch",
        1,
    );
    let other = CiTiming {
        time_scale: 60000,
        ..BASE_TIMING
    };
    check_cases(&[
        (
            obus![
                td(),
                &s,
                content_interpretation_scan_obu(1, None),
                td(),
                open_loop_key_obu(),
                &ci2
            ],
            "content-interpretation/repeated-ci-not-identical",
            true,
        ),
        (
            obus![
                td(),
                &s,
                content_interpretation_obu(0, 0, Some(BASE_TIMING)),
                td(),
                open_loop_key_obu(),
                content_interpretation_obu(1, 0, Some(other))
            ],
            "sequence-header/timing-time-scale-mismatch",
            true,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(0, 1, 1),
                annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]),
                annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x08, 0x04, 0x80])
            ],
            "obu-order/global-hls-after-coded-layer",
            true,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(0, 1, 1),
                annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]),
                annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x88, 0x04, 0x80])
            ],
            "obu-order/global-hls-after-coded-layer",
            false,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(0, 1, 1),
                sequence_header_obu_for_xlayer(1, 1, 1),
                annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[0x08, 0x04, 0x80])
            ],
            "obu-order/xlayer-order-not-ascending",
            true,
        ),
    ]);
}
