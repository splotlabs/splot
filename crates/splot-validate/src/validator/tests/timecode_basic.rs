// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) const TIMECODE_SHORT_LAYER_GLOBAL: u8 = 0x10;

pub(crate) fn timecode_short_payload(s: u32, m: u32, h: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 5), bit(1), zeros(11), f(s, 6), f(m, 6), f(h, 5), f(0, 5), align() }
    metadata_short_payload(TIMECODE_SHORT_LAYER_GLOBAL, 4, &b.into_bytes())
}
pub(crate) fn timecode_flagged_payload(
    nf: u32,
    s: Option<u32>,
    m: Option<u32>,
    h: Option<u32>,
) -> Vec<u8> {
    metadata_short_payload(
        TIMECODE_SHORT_LAYER_GLOBAL,
        4,
        &timecode_unit_bits(nf, s, m, h),
    )
}
pub(crate) fn timecode_unit_bits(
    nf: u32,
    s: Option<u32>,
    m: Option<u32>,
    h: Option<u32>,
) -> Vec<u8> {
    assert!(!(m.is_some() && s.is_none() || h.is_some() && m.is_none()));
    let mut b = Bits::default();
    tbits! { b; zeros(8), f(nf, 9), bit(u8::from(s.is_some())) }
    if let Some(sv) = s {
        tbits! { b; f(sv, 6), bit(u8::from(m.is_some())) }
        if let Some(mv) = m {
            tbits! { b; f(mv, 6), bit(u8::from(h.is_some())) }
            if let Some(hv) = h {
                b.f(hv, 5);
            }
        }
    }
    tbits! { b; f(0, 5), align() }
    b.into_bytes()
}
pub(crate) fn global_metadata_short_obu(payload: &[u8]) -> Vec<u8> {
    annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload)
}

#[test]
fn metadata_timecode_inferred_seconds_without_previous_is_flagged() {
    let mut b = Bits::default();
    tbits! { b; f(0, 5), bit(1), zeros(11), f(60, 6), zeros(16), align() }
    chk!(err "metadata/timecode-seconds-out-of-range"; global_metadata_short_stream(&metadata_short_payload(0x00, 4, &b.into_bytes())));
    chk!(err "metadata/timecode-minutes-out-of-range"; global_metadata_short_stream(&timecode_short_payload(0, 60, 0)));
    chk!(err "metadata/timecode-hours-out-of-range"; global_metadata_short_stream(&timecode_short_payload(0, 0, 24)));
    let r = validate(&global_metadata_short_stream(&timecode_short_payload(
        59, 59, 23,
    )));
    assert!(
        !r.errors()
            .any(|d| d.rule_id.starts_with("metadata/timecode-")),
        "{r}"
    );
    chk!(msg "metadata/timecode-inferred-without-previous", "seconds_value"; global_metadata_short_stream(&timecode_flagged_payload(0, None, None, None)));
}

#[test]
fn timecode_basic_batch_1() {
    let (rule, omit) = (
        "metadata/timecode-inferred-without-previous",
        global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None)),
    );
    chk_cases! {
        rule =>
            [td(), global_metadata_short_obu(&timecode_short_payload(12, 34, 5)), &omit] => false,
            [global_metadata_short_stream(&timecode_short_payload(0, 0, 0))] => false,
            [global_metadata_short_stream(&timecode_short_payload(0, 0, 0)), td(), annex_b_obu(0x10, &[]), &omit] => true;
    }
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
    assert!(
        msgs.len() == 2
            && msgs.iter().any(|m| m.contains("minutes_value"))
            && msgs.iter().any(|m| m.contains("hours_value"))
            && !msgs.iter().any(|m| m.contains("seconds_value")),
        "{r}"
    );
}

#[test]
fn timecode_basic_batch_2() {
    let (s, ci) = (
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(BASE_TIMING)),
    );
    let ci_u = content_interpretation_obu(
        0,
        0,
        Some(CiTiming {
            equal_picture_interval: false,
            ..BASE_TIMING
        }),
    );
    let (rate, inf) = (
        "metadata/timecode-n-frames-exceeds-rate",
        "metadata/timecode-inferred-without-previous",
    );
    let tc = |n| global_metadata_short_obu(&timecode_flagged_payload(n, Some(0), Some(0), Some(0)));
    let omit = global_metadata_short_obu(&timecode_flagged_payload(0, None, None, None));
    chk_cases! {
        rate =>
            [td(), &s, &ci, tc(15)] => true, [td(), &s, &ci, tc(14)] => false,
            [global_metadata_short_stream(&timecode_flagged_payload(400, Some(0), Some(0), Some(0)))] => false,
            [td(), &s, &ci_u, tc(30)] => true, [td(), &s, &ci_u, tc(29)] => false;
    }
    chk!(cnt rate, 1; td(), tc(15), &s, &ci, &ci);
    chk!(msg inf, "seconds_value"; td(), global_metadata_short_obu(&timecode_short_payload(12, 34, 5)), &omit, &omit);
    chk!(msg inf, "seconds_value"; global_metadata_short_stream(&timecode_short_payload(0, 0, 0)), td(), &omit, annex_b_obu(0x10, &[]));
    let t = td();
    let tc_off = t.len() as u64 + 1;
    let r = validate(&obus![t, tc(15), &s, ci]);
    assert!(
        r.errors().any(|d| d.rule_id == rate
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(tc_off)),
        "{r}"
    );
}
