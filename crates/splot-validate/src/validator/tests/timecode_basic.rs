// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn metadata_timecode_seconds_out_of_range_is_flagged() {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 5), bit(1), zeros(11), f(60, 6) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(16), align() }
    let payload = metadata_short_payload(0x00, 4, &bits.into_bytes());
    assert_err(
        &validate(&global_metadata_short_stream(&payload)),
        "metadata/timecode-seconds-out-of-range",
    );
}

pub(in crate::validator::tests) const TIMECODE_SHORT_LAYER_GLOBAL: u8 = 0x10;

pub(in crate::validator::tests) fn timecode_short_payload(
    seconds: u32,
    minutes: u32,
    hours: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 5), bit(1), zeros(11) }
    crate::validator::tests::fixtures::tbits! { bits; f(seconds, 6), f(minutes, 6) }
    crate::validator::tests::fixtures::tbits! { bits; f(hours, 5), f(0, 5), align() }
    metadata_short_payload(TIMECODE_SHORT_LAYER_GLOBAL, 4, &bits.into_bytes())
}

#[test]
fn timecode_basic_cases_1() {
    {
        let payload = timecode_short_payload(0, 60, 0);
        assert_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/timecode-minutes-out-of-range",
        );
    }
    {
        let payload = timecode_short_payload(0, 0, 24);
        assert_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/timecode-hours-out-of-range",
        );
    }
    {
        let payload = timecode_short_payload(59, 59, 23);
        let report = validate(&global_metadata_short_stream(&payload));
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("metadata/timecode-")),
            "report was: {report}"
        );
    }
}

pub(in crate::validator::tests) fn timecode_flagged_payload(
    n_frames: u32,
    seconds: Option<u32>,
    minutes: Option<u32>,
    hours: Option<u32>,
) -> Vec<u8> {
    metadata_short_payload(
        TIMECODE_SHORT_LAYER_GLOBAL,
        4,
        &timecode_unit_bits(n_frames, seconds, minutes, hours),
    )
}

pub(in crate::validator::tests) fn timecode_unit_bits(
    n_frames: u32,
    seconds: Option<u32>,
    minutes: Option<u32>,
    hours: Option<u32>,
) -> Vec<u8> {
    assert!(
        !(minutes.is_some() && seconds.is_none()),
        "minutes_value requires seconds_value present (§ 5.17.7)"
    );
    assert!(
        !(hours.is_some() && minutes.is_none()),
        "hours_value requires minutes_value present (§ 5.17.7)"
    );
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(8), f(n_frames, 9) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(seconds.is_some())) }
    if let Some(s) = seconds {
        crate::validator::tests::fixtures::tbits! { bits; f(s, 6) }
        crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(minutes.is_some())) }
        if let Some(m) = minutes {
            crate::validator::tests::fixtures::tbits! { bits; f(m, 6) }
            crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(hours.is_some())) }
            if let Some(h) = hours {
                bits.f(h, 5);
            }
        }
    }
    crate::validator::tests::fixtures::tbits! { bits; f(0, 5), align() }
    bits.into_bytes()
}

#[test]
fn metadata_timecode_inferred_seconds_without_previous_is_flagged() {
    let payload = timecode_flagged_payload(0, None, None, None);
    assert_err_msg(
        &validate(&global_metadata_short_stream(&payload)),
        "metadata/timecode-inferred-without-previous",
        "seconds_value",
    );
}

pub(in crate::validator::tests) fn global_metadata_short_obu(payload: &[u8]) -> Vec<u8> {
    annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload)
}

#[test]
fn timecode_basic_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_metadata_short_obu(&timecode_short_payload(12, 34, 5,)),
            global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None,))
        ];
        assert_no_err(
            &validate(&data),
            "metadata/timecode-inferred-without-previous",
        );
    }
    {
        let payload = timecode_short_payload(0, 0, 0);
        assert_no_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/timecode-inferred-without-previous",
        );
    }
    {
        let payload = timecode_flagged_payload(0, Some(30), None, None);
        let report = validate(&global_metadata_short_stream(&payload));
        let inferred: Vec<&str> = report
            .errors()
            .filter(|d| d.rule_id == "metadata/timecode-inferred-without-previous")
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(inferred.len(), 2, "report was: {report}");
        assert!(
            inferred.iter().any(|m| m.contains("minutes_value"))
                && inferred.iter().any(|m| m.contains("hours_value"))
                && !inferred.iter().any(|m| m.contains("seconds_value")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            global_metadata_short_stream(&timecode_short_payload(0, 0, 0)),
            temporal_delimiter_obu(),
            annex_b_obu(0x10, &[]),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(0, None, None, None),
            )
        ];
        assert_err(
            &validate(&data),
            "metadata/timecode-inferred-without-previous",
        );
    }
}

#[test]
fn timecode_basic_cases_2() {
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(BASE_TIMING)));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(15, Some(0), Some(0), Some(0)),
        ));
        assert_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(BASE_TIMING)));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(14, Some(0), Some(0), Some(0)),
        ));
        assert_no_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let payload = timecode_flagged_payload(400, Some(0), Some(0), Some(0));
        assert_no_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/timecode-n-frames-exceeds-rate",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(15, Some(0), Some(0), Some(0)),
            ),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING))
        ];
        assert_err_count(
            &validate(&data),
            "metadata/timecode-n-frames-exceeds-rate",
            1,
        );
    }
}

#[test]
fn timecode_basic_batch_2() {
    {
        let unequal = CiTiming {
            equal_picture_interval: false,
            ..BASE_TIMING
        };
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(unequal)));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(30, Some(0), Some(0), Some(0)),
        ));
        assert_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(unequal)),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &timecode_flagged_payload(29, Some(0), Some(0), Some(0)),
            )
        ];
        assert_no_err(&validate(&data), "metadata/timecode-n-frames-exceeds-rate");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_metadata_short_obu(&timecode_short_payload(12, 34, 5,)),
            global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None,)),
            global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None,))
        ];
        assert_err_msg(
            &validate(&data),
            "metadata/timecode-inferred-without-previous",
            "seconds_value",
        );
    }
    {
        let data = obus![
            global_metadata_short_stream(&timecode_short_payload(0, 0, 0)),
            temporal_delimiter_obu(),
            global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None,)),
            annex_b_obu(0x10, &[])
        ];
        assert_err_msg(
            &validate(&data),
            "metadata/timecode-inferred-without-previous",
            "seconds_value",
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        let timecode_offset = data.len() as u64 + 1;
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &timecode_flagged_payload(15, Some(0), Some(0), Some(0)),
        ));
        let ci_offset = data.len() as u64 + 1;
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        data.extend(content_interpretation_obu(0, 0, Some(BASE_TIMING)));
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                    && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(timecode_offset)
            }),
            "the diagnostic must anchor at the timecode metadata OBU (byte \
         {timecode_offset}), not the CI OBU (byte {ci_offset}); report was: {report}"
        );
    }
}
