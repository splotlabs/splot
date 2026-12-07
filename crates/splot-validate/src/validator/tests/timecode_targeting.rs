// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn global_timecode_group_layer_values_obu(
    xlayer_bit: u8,
    mlayer_map: u8,
    unit: &[u8],
) -> Vec<u8> {
    assert!(unit.len() < 128, "timecode unit fits a 1-byte leb128");
    assert!(
        xlayer_bit < 31,
        "muh_xlayer_map bit 31 must be 0 (§ 6.16.3)"
    );
    let payload_size = unit.len() as u8;
    let xlayer_map = 1u32 << xlayer_bit;
    let xlayer_map_bytes = xlayer_map.to_be_bytes();
    let mut payload = vec![0x00, 0x00, 0x04, 0x10, payload_size, 0x60, 0x00];
    payload.extend_from_slice(&xlayer_map_bytes);
    payload.push(mlayer_map);
    payload.extend_from_slice(unit);
    payload.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &payload)
}

pub(in crate::validator::tests) fn global_timecode_group_layer_values(
    mlayer_map: u8,
    unit: &[u8],
) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        global_timecode_group_layer_values_obu(0, mlayer_map, unit)
    ]
}

#[test]
fn timecode_targeting_batch_1() {
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
        data.extend(content_interpretation_obu(1, 0, Some(BASE_TIMING)));
        let unit = timecode_unit_bits(2, Some(0), Some(0), Some(0));
        data.extend(global_timecode_group_layer_values(0x02, &unit));
        assert_no_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(BASE_TIMING)));
        data.extend(content_interpretation_obu(1, 0, Some(low_rate)));
        let unit = timecode_unit_bits(2, Some(0), Some(0), Some(0));
        data.extend(global_timecode_group_layer_values(0x02, &unit));
        assert_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
            ),
            temporal_delimiter_obu(),
            content_interpretation_obu(0, 0, Some(low_rate)),
            open_loop_key_obu()
        ];
        assert_no_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
}

#[test]
fn metadata_timecode_n_frames_rap_resent_identical_ci_repairs() {
    let low_rate = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let mut data = temporal_delimiter_obu();
    data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
    data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
    data.extend(temporal_delimiter_obu());
    let timecode_offset = data.len() as u64 + 1;
    data.extend(annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
    ));
    data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
    data.extend(annex_b_obu(0x10, &[]));
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(timecode_offset)
        }),
        "the post-RAP re-sent CI must re-pair the RAP-temporal-unit timecode even \
         though its timing equals the pre-RAP copy's; report was: {report}"
    );
}

#[test]
fn metadata_timecode_n_frames_rap_resent_identical_ci_before_timecode_reports_once() {
    let low_rate = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(low_rate)),
        temporal_delimiter_obu(),
        content_interpretation_obu(0, 0, Some(low_rate)),
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
        ),
        annex_b_obu(0x10, &[])
    ];
    assert_err_count(
        &validate(&data),
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
}

pub(in crate::validator::tests) fn n_frames_errors_for_xlayer(
    report: &ValidationReport,
    xlayer: u8,
) -> usize {
    report
        .errors()
        .filter(|d| {
            d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.message
                    .contains(&format!("obu_xlayer_id {xlayer} / obu_mlayer_id 0"))
        })
        .count()
}

#[test]
fn metadata_timecode_n_frames_rap_eager_pairing_for_one_layer_does_not_suppress_other() {
    let low_rate = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_scan_obu_at(0, 0, 0, Some(low_rate)),
        content_interpretation_scan_obu_at(1, 0, 0, Some(low_rate)),
        temporal_delimiter_obu(),
        content_interpretation_scan_obu_at(0, 0, 0, Some(low_rate)),
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
        ),
        content_interpretation_scan_obu_at(1, 0, 0, Some(low_rate)),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 1), &[])
    ];
    let report = validate(&data);
    assert_eq!(
        n_frames_errors_for_xlayer(&report, 0),
        1,
        "extended layer 0's violation (paired eagerly before the timecode) must report \
         exactly once; report was: {report}"
    );
    assert_eq!(
        n_frames_errors_for_xlayer(&report, 1),
        1,
        "extended layer 1's violation (re-paired at the CLK after a deferred-and-dropped \
         pairing) must report exactly once — a per-observation eager flag would wrongly \
         suppress it; report was: {report}"
    );
    assert_err_count(&report, "metadata/timecode-n-frames-exceeds-rate", 2);
}

#[test]
fn metadata_timecode_n_frames_double_clk_same_layer_same_tu_repairs_once() {
    let low_rate = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(low_rate)),
        temporal_delimiter_obu(),
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
        ),
        content_interpretation_obu(0, 0, Some(low_rate)),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[])
    ];
    assert_err_count(
        &validate(&data),
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
}

#[test]
fn metadata_timecode_n_frames_olk_rap_resent_identical_ci_repairs() {
    let low_rate = CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    };
    let mut data = temporal_delimiter_obu();
    data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
    data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
    data.extend(temporal_delimiter_obu());
    let timecode_offset = data.len() as u64 + 1;
    data.extend(annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
    ));
    data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
    data.extend(open_loop_key_obu());
    let report = validate(&data);
    assert!(
        report.errors().any(|d| {
            d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(timecode_offset)
        }),
        "the post-OLK re-sent CI must re-pair the RAP-temporal-unit timecode even \
         though its timing equals the pre-RAP copy's; report was: {report}"
    );
}

#[test]
fn timecode_targeting_batch_2() {
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let changed_rate = CiTiming {
            display_tick: 1000,
            time_scale: 3000,
            equal_picture_interval: true,
            num_ticks_minus_1: 1,
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(low_rate)),
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
            ),
            content_interpretation_obu(0, 0, Some(changed_rate)),
            annex_b_obu(0x10, &[])
        ];
        assert_err_count(
            &validate(&data),
            "metadata/timecode-n-frames-exceeds-rate",
            1,
        );
    }
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(low_rate)),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
            ),
            temporal_delimiter_obu(),
            content_interpretation_obu(0, 0, Some(low_rate))
        ];
        assert_err_count(
            &validate(&data),
            "metadata/timecode-n-frames-exceeds-rate",
            1,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_scan_obu(2, None),
            global_scan_type_obu(0x00, 0),
            temporal_delimiter_obu(),
            content_interpretation_scan_obu(2, None)
        ];
        assert_err_count(
            &validate(&data),
            "metadata/scan-type-ci-scan-type-mismatch",
            1,
        );
    }
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        let unit = timecode_unit_bits(5, Some(0), Some(0), Some(0));
        data.extend(global_timecode_group_layer_values_obu(1, 0x01, &unit));
        data.extend(temporal_delimiter_obu());
        data.extend(annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]));
        data.extend(content_interpretation_scan_obu_at(1, 0, 0, Some(low_rate)));
        assert_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let build = |clk_xlayer: u8| {
            let mut data = temporal_delimiter_obu();
            data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
            let seed = timecode_unit_bits(0, Some(0), Some(0), Some(0));
            data.extend(global_timecode_group_layer_values_obu(1, 0x01, &seed));
            data.extend(temporal_delimiter_obu());
            let omitting = timecode_unit_bits(0, None, None, None);
            data.extend(global_timecode_group_layer_values_obu(1, 0x01, &omitting));
            data.extend(annex_b_obu_with_header(
                &layer_obu_header(4, 0, 0, clk_xlayer),
                &[],
            ));
            data
        };
        let report = validate(&build(0));
        assert_no_err(&report, "metadata/timecode-inferred-without-previous");
        assert_err_msg(
            &validate(&build(1)),
            "metadata/timecode-inferred-without-previous",
            "seconds_value",
        );
    }
    {
        let build = |clk_xlayer: u8| {
            let mut data = temporal_delimiter_obu();
            data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
            let seed = timecode_unit_bits(0, Some(0), Some(0), Some(0));
            data.extend(global_timecode_group_layer_values_obu(1, 0x01, &seed));
            data.extend(temporal_delimiter_obu());
            data.extend(annex_b_obu_with_header(
                &layer_obu_header(4, 0, 0, clk_xlayer),
                &[],
            ));
            data.extend(temporal_delimiter_obu());
            let omitting = timecode_unit_bits(0, None, None, None);
            data.extend(global_timecode_group_layer_values_obu(1, 0x01, &omitting));
            data
        };
        let report = validate(&build(0));
        assert_no_err(&report, "metadata/timecode-inferred-without-previous");
        assert_err_msg(
            &validate(&build(1)),
            "metadata/timecode-inferred-without-previous",
            "seconds_value",
        );
    }
    {
        const LAYER_CURRENT_FIRST: u8 = 0x20;
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 0),
                &metadata_short_payload(LAYER_CURRENT_FIRST, 4, &{
                    let mut bits = Bits::default();
                    crate::validator::tests::fixtures::tbits! { bits; f(0, 5), bit(1) }
                    crate::validator::tests::fixtures::tbits! { bits; zeros(33), align() }
                    bits.into_bytes()
                }),
            ),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 1, 0),
                &metadata_short_payload(
                    LAYER_CURRENT_FIRST,
                    4,
                    &timecode_unit_bits(0, None, None, None),
                ),
            )
        ];
        assert_err_msg(
            &validate(&data),
            "metadata/timecode-inferred-without-previous",
            "seconds_value",
        );
    }
    {
        let low_rate = CiTiming {
            time_scale: 1000,
            ..BASE_TIMING
        };
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(low_rate)));
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(0, 5), bit(1), zeros(2), f(5, 9) }
        crate::validator::tests::fixtures::tbits! { bits; zeros(22), align() }
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &metadata_short_payload(0x00, 4, &bits.into_bytes()),
        ));
        assert_no_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(7, 5), bit(1), zeros(33), align() }
        let payload = metadata_short_payload(0x00, 4, &bits.into_bytes());
        let report = validate(&global_metadata_short_stream(&payload));
        assert!(
            has_warning(&report, "metadata/timecode-counting-type-reserved"),
            "report was: {report}"
        );
        assert!(
            only_lacks_coded_layer(&report),
            "a reserved counting_type is decoder-ignored, not a violation; \
         report was: {report}"
        );
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(6, 5), bit(1), zeros(33), align() }
        let payload = metadata_short_payload(0x00, 4, &bits.into_bytes());
        let report = validate(&global_metadata_short_stream(&payload));
        assert!(
            !has_warning(&report, "metadata/timecode-counting-type-reserved"),
            "counting_type 6 is defined; report was: {report}"
        );
    }
}
