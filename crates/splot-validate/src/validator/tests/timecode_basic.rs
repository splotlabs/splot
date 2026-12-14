// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) const TIMECODE_SHORT_LAYER_GLOBAL: u8 = 0x10;

pub(in crate::validator::tests) fn timecode_short_payload(
    seconds: u32,
    minutes: u32,
    hours: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 5), bit(1), zeros(11), f(seconds, 6), f(minutes, 6), f(hours, 5), f(0, 5), align() }
    metadata_short_payload(TIMECODE_SHORT_LAYER_GLOBAL, 4, &b.into_bytes())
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
    assert!(!(minutes.is_some() && seconds.is_none() || hours.is_some() && minutes.is_none()));
    let mut b = Bits::default();
    tbits! { b; zeros(8), f(n_frames, 9), bit(u8::from(seconds.is_some())) }
    if let Some(s) = seconds {
        tbits! { b; f(s, 6), bit(u8::from(minutes.is_some())) }
        if let Some(m) = minutes {
            tbits! { b; f(m, 6), bit(u8::from(hours.is_some())) }
            if let Some(h) = hours {
                b.f(h, 5);
            }
        }
    }
    tbits! { b; f(0, 5), align() }
    b.into_bytes()
}

pub(in crate::validator::tests) fn global_metadata_short_obu(payload: &[u8]) -> Vec<u8> {
    annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload)
}

#[test]
fn metadata_timecode_seconds_out_of_range_is_flagged() {
    let mut b = Bits::default();
    tbits! { b; f(0, 5), bit(1), zeros(11), f(60, 6), zeros(16), align() }
    check_err(
        &global_metadata_short_stream(&metadata_short_payload(0x00, 4, &b.into_bytes())),
        "metadata/timecode-seconds-out-of-range",
    );
}

#[test]
fn timecode_basic_cases_1() {
    check_err(
        &global_metadata_short_stream(&timecode_short_payload(0, 60, 0)),
        "metadata/timecode-minutes-out-of-range",
    );
    check_err(
        &global_metadata_short_stream(&timecode_short_payload(0, 0, 24)),
        "metadata/timecode-hours-out-of-range",
    );
    let r = validate(&global_metadata_short_stream(&timecode_short_payload(
        59, 59, 23,
    )));
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("metadata/timecode-")),
        "{r}"
    );
}

#[test]
fn metadata_timecode_inferred_seconds_without_previous_is_flagged() {
    check_msg(
        &global_metadata_short_stream(&timecode_flagged_payload(0, None, None, None)),
        "metadata/timecode-inferred-without-previous",
        "seconds_value",
    );
}

#[test]
fn timecode_basic_batch_1() {
    let rule = "metadata/timecode-inferred-without-previous";
    let omit = global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None));
    check_cases(&[
        (
            obus![
                td(),
                global_metadata_short_obu(&timecode_short_payload(12, 34, 5)),
                &omit
            ],
            rule,
            false,
        ),
        (
            global_metadata_short_stream(&timecode_short_payload(0, 0, 0)),
            rule,
            false,
        ),
        (
            obus![
                global_metadata_short_stream(&timecode_short_payload(0, 0, 0)),
                td(),
                annex_b_obu(0x10, &[]),
                &omit
            ],
            rule,
            true,
        ),
    ]);
    let r = validate(&global_metadata_short_stream(&timecode_flagged_payload(
        0,
        Some(30),
        None,
        None,
    )));
    let msgs: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == rule)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(msgs.len(), 2, "{r}");
    assert!(
        msgs.iter().any(|m| m.contains("minutes_value"))
            && msgs.iter().any(|m| m.contains("hours_value"))
            && !msgs.iter().any(|m| m.contains("seconds_value")),
        "{r}"
    );
}

#[test]
fn timecode_basic_cases_2() {
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 1));
    let ci = content_interpretation_obu(0, 0, Some(BASE_TIMING));
    let rate = "metadata/timecode-n-frames-exceeds-rate";
    let tc = |n| global_metadata_short_obu(&timecode_flagged_payload(n, Some(0), Some(0), Some(0)));
    check_cases(&[
        (obus![td(), &s, &ci, tc(15)], rate, true),
        (obus![td(), &s, &ci, tc(14)], rate, false),
        (
            global_metadata_short_stream(&timecode_flagged_payload(400, Some(0), Some(0), Some(0))),
            rate,
            false,
        ),
    ]);
    check_cnt(&obus![td(), tc(15), &s, &ci, &ci], rate, 1);
}

#[test]
fn timecode_basic_batch_2() {
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 1));
    let unequal = CiTiming {
        equal_picture_interval: false,
        ..BASE_TIMING
    };
    let ci_u = content_interpretation_obu(0, 0, Some(unequal));
    let rate = "metadata/timecode-n-frames-exceeds-rate";
    let inf = "metadata/timecode-inferred-without-previous";
    let tc = |n| global_metadata_short_obu(&timecode_flagged_payload(n, Some(0), Some(0), Some(0)));
    let omit = global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None));

    check_cases(&[
        (obus![td(), &s, &ci_u, tc(30)], rate, true),
        (obus![td(), &s, &ci_u, tc(29)], rate, false),
    ]);
    check_msg(
        &obus![
            td(),
            global_metadata_short_obu(&timecode_short_payload(12, 34, 5)),
            &omit,
            &omit
        ],
        inf,
        "seconds_value",
    );
    check_msg(
        &obus![
            global_metadata_short_stream(&timecode_short_payload(0, 0, 0)),
            td(),
            &omit,
            annex_b_obu(0x10, &[])
        ],
        inf,
        "seconds_value",
    );

    let t = td();
    let tc_off = t.len() as u64 + 1;
    let r = validate(&obus![
        t,
        tc(15),
        &s,
        content_interpretation_obu(0, 0, Some(BASE_TIMING))
    ]);
    assert!(
        r.errors().any(|d| d.rule_id == rate
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(tc_off)),
        "{r}"
    );
}
