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
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(scan_type_idc, 2), zeros(3) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(timing.is_some())) }
    crate::validator::tests::fixtures::tbits! { bits; f(0, 2) }
    if let Some(t) = timing {
        crate::validator::tests::fixtures::tbits! { bits; f(t.display_tick, 32) }
        crate::validator::tests::fixtures::tbits! { bits; f(t.time_scale, 32) }
        crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            bits.uvlc(t.num_ticks_minus_1);
        }
    }
    bits.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, mlayer, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_scan_obu(
    scan_type_idc: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    content_interpretation_scan_obu_at(0, 0, scan_type_idc, timing)
}

#[test]
fn scan_type_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            global_scan_type_obu(0x00, 3)
        ];
        assert_err(
            &validate(&data),
            "metadata/scan-type-pic-struct-group-inconsistent",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 3)
        ];
        assert_err(
            &validate(&data),
            "metadata/scan-type-pic-struct-group-inconsistent",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 3),
            annex_b_obu(0x10, &[])
        ];
        assert_no_err(
            &validate(&data),
            "metadata/scan-type-pic-struct-group-inconsistent",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(3))
        ];
        assert_err(
            &validate(&data),
            "metadata/scan-type-pic-struct-group-inconsistent",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            metadata_short_obu_at(0, 0x00, 8, &scan_type_unit(0)),
            global_scan_type_obu(0x80, 3)
        ];
        assert_err(
            &validate(&data),
            "metadata/scan-type-pic-struct-group-inconsistent",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 13),
            global_scan_type_obu(0x00, 0),
            global_scan_type_obu(0x00, 3)
        ];
        let report = validate(&data);
        assert_err(&report, "metadata/scan-type-pic-struct-reserved");
        assert_err_count(
            &report,
            "metadata/scan-type-pic-struct-group-inconsistent",
            1,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(1, None),
            global_scan_type_obu(0x80, 3)
        ];
        assert_err(&validate(&data), "metadata/scan-type-ci-scan-type-mismatch");
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(1, None),
            global_scan_type_obu(0x80, 0)
        ];
        assert_no_err(&validate(&data), "metadata/scan-type-ci-scan-type-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 3),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(1, None),
            content_interpretation_scan_obu(1, None)
        ];
        assert_err_count(
            &validate(&data),
            "metadata/scan-type-ci-scan-type-mismatch",
            1,
        );
    }
}

#[test]
fn scan_type_frame_doubling_requires_equal_picture_interval() {
    let unequal = CiTiming {
        equal_picture_interval: false,
        ..BASE_TIMING
    };
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_scan_obu(1, Some(unequal)),
        global_scan_type_obu(0x80, 7)
    ];
    let report = validate(&data);
    assert_err(
        &report,
        "metadata/scan-type-equal-picture-interval-required",
    );
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_scan_obu(1, Some(BASE_TIMING)),
        global_scan_type_obu(0x80, 7)
    ];
    let report = validate(&data);
    assert_no_err(
        &report,
        "metadata/scan-type-equal-picture-interval-required",
    );
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_scan_obu(1, None),
        global_scan_type_obu(0x80, 7)
    ];
    assert_no_err(
        &validate(&data),
        "metadata/scan-type-equal-picture-interval-required",
    );
}

#[test]
fn scan_type_without_ci_warns_unestablished_at_eos() {
    let data = obus![temporal_delimiter_obu(), global_scan_type_obu(0x00, 0)];
    let report = validate(&data);
    assert!(
        has_warning(&report, "metadata/scan-type-ci-scan-type-unestablished"),
        "report was: {report}"
    );
    assert!(
        only_lacks_coded_layer(&report),
        "the unestablished case is a warning, not an error: {report}"
    );
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_scan_obu(1, None),
        global_scan_type_obu(0x80, 0)
    ];
    let report = validate(&data);
    assert!(
        !has_warning(&report, "metadata/scan-type-ci-scan-type-unestablished"),
        "report was: {report}"
    );
}

#[test]
fn scan_type_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x10, &[])
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .warnings()
                .filter(|d| d.rule_id == "metadata/scan-type-ci-scan-type-unestablished")
                .count(),
            1,
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu_at(0, 0, 1, None),
            content_interpretation_scan_obu_at(0, 1, 2, None)
        ];
        let report = validate(&data);
        assert_err_count(&report, "metadata/scan-type-ci-scan-type-mismatch", 1);
        assert_no_err(&report, "content-interpretation/repeated-ci-not-identical");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            sequence_header_obu_for_xlayer(0, 0, 1),
            content_interpretation_scan_obu_at(0, 0, 1, None),
            sequence_header_obu_for_xlayer(1, 0, 1),
            content_interpretation_scan_obu_at(1, 0, 2, None)
        ];
        assert_err(&validate(&data), "metadata/scan-type-ci-scan-type-mismatch");
    }
    {
        let unequal = CiTiming {
            equal_picture_interval: false,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 7),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu_at(0, 0, 1, None),
            content_interpretation_scan_obu_at(0, 1, 1, Some(unequal))
        ];
        assert_err(
            &validate(&data),
            "metadata/scan-type-equal-picture-interval-required",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu_at(0, 0, 1, None),
            content_interpretation_scan_obu_at(0, 0, 2, None)
        ];
        let report = validate(&data);
        assert_err(&report, "content-interpretation/repeated-ci-not-identical");
        assert_err_count(&report, "metadata/scan-type-ci-scan-type-mismatch", 1);
    }
}

pub(in crate::validator::tests) fn open_loop_key_obu() -> Vec<u8> {
    annex_b_obu(0x14, &[])
}

#[test]
fn scan_type_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            annex_b_obu(0x10, &[]),
            content_interpretation_scan_obu(2, None),
            temporal_delimiter_obu(),
            open_loop_key_obu(),
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0)
        ];
        assert_no_err(&validate(&data), "metadata/scan-type-ci-scan-type-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            annex_b_obu(0x10, &[]),
            content_interpretation_scan_obu(2, None),
            temporal_delimiter_obu(),
            open_loop_key_obu(),
            content_interpretation_scan_obu(2, None),
            global_scan_type_obu(0x80, 0)
        ];
        let report = validate(&data);
        assert_err(&report, "metadata/scan-type-ci-scan-type-mismatch");
        assert_no_err(&report, "content-interpretation/repeated-ci-not-identical");
    }
    {
        for ci_before_olk in [true, false] {
            let mut data = temporal_delimiter_obu();
            data.extend(global_scan_type_obu(0x00, 0));
            data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
            data.extend(temporal_delimiter_obu());
            if ci_before_olk {
                data.extend(content_interpretation_scan_obu(2, None));
                data.extend(open_loop_key_obu());
            } else {
                data.extend(open_loop_key_obu());
                data.extend(content_interpretation_scan_obu(2, None));
            }
            assert_no_err(&validate(&data), "metadata/scan-type-ci-scan-type-mismatch");
        }
    }
}

#[test]
fn scan_type_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(2, None),
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            content_interpretation_scan_obu(2, None),
            annex_b_obu(0x10, &[])
        ];
        let report = validate(&data);
        assert_err(&report, "metadata/scan-type-ci-scan-type-mismatch");
        assert_no_err(&report, "content-interpretation/repeated-ci-not-identical");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(2, None),
            temporal_delimiter_obu(),
            content_interpretation_scan_obu(2, None),
            global_scan_type_obu(0x00, 0),
            annex_b_obu(0x10, &[])
        ];
        assert_err_count(
            &validate(&data),
            "metadata/scan-type-ci-scan-type-mismatch",
            1,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(2, None),
            temporal_delimiter_obu(),
            global_scan_type_obu(0x00, 0),
            content_interpretation_scan_obu(2, None),
            open_loop_key_obu()
        ];
        let report = validate(&data);
        assert_err(&report, "metadata/scan-type-ci-scan-type-mismatch");
        assert_no_err(&report, "content-interpretation/repeated-ci-not-identical");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(1, None),
            temporal_delimiter_obu(),
            open_loop_key_obu(),
            content_interpretation_scan_obu(2, None)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let other = CiTiming {
            time_scale: 60000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            temporal_delimiter_obu(),
            open_loop_key_obu(),
            content_interpretation_obu(1, 0, Some(other))
        ];
        assert_err(
            &validate(&data),
            "sequence-header/timing-time-scale-mismatch",
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(sequence_header_obu_for_xlayer(0, 1, 1));
        data.extend(annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &[0x08, 0x04, 0x80],
        ));
        assert_err(&validate(&data), "obu-order/global-hls-after-coded-layer");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(sequence_header_obu_for_xlayer(0, 1, 1));
        data.extend(annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &[0x88, 0x04, 0x80],
        ));
        assert_no_err(&validate(&data), "obu-order/global-hls-after-coded-layer");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            sequence_header_obu_for_xlayer(0, 1, 1),
            sequence_header_obu_for_xlayer(1, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 0), &[0x08, 0x04, 0x80],)
        ];
        assert_err(&validate(&data), "obu-order/xlayer-order-not-ascending");
    }
}
