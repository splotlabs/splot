// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn global_timecode_group_layer_values_obu(
    xlayer_bit: u8,
    mlayer_map: u8,
    unit: &[u8],
) -> Vec<u8> {
    assert!(unit.len() < 128 && xlayer_bit < 31);
    let mut p = vec![0x00, 0x00, 0x04, 0x10, unit.len() as u8, 0x60, 0x00];
    p.extend_from_slice(&(1u32 << xlayer_bit).to_be_bytes());
    p.push(mlayer_map);
    p.extend_from_slice(unit);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &p)
}

pub(in crate::validator::tests) fn global_timecode_group_layer_values(
    mlayer_map: u8,
    unit: &[u8],
) -> Vec<u8> {
    obus![
        td(),
        global_timecode_group_layer_values_obu(0, mlayer_map, unit)
    ]
}

pub(in crate::validator::tests) fn n_frames_errors_for_xlayer(
    r: &ValidationReport,
    xlayer: u8,
) -> usize {
    r.errors()
        .filter(|d| {
            d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.message
                    .contains(&format!("obu_xlayer_id {xlayer} / obu_mlayer_id 0"))
        })
        .count()
}

fn low_rate() -> CiTiming {
    CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    }
}

fn tc5_obu() -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
    )
}

fn seq01() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 1))
}

fn check_rap_resent_repairs(rap: &[u8]) {
    let ci = content_interpretation_obu(0, 0, Some(low_rate()));
    let prefix = obus![td(), seq01(), &ci, td()];
    let off = prefix.len() as u64 + 1;
    let r = validate(&obus![prefix, tc5_obu(), &ci, rap]);
    assert!(
        r.errors().any(|d| {
            d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(off)
        }),
        "{r}"
    );
}

#[test]
fn timecode_targeting_batch_1() {
    let s = seq01();
    let lr = low_rate();
    let unit = timecode_unit_bits(2, Some(0), Some(0), Some(0));
    let grp = global_timecode_group_layer_values(0x02, &unit);
    let rule = "metadata/timecode-n-frames-exceeds-rate";
    check_cases(&[
        (
            obus![
                td(),
                &s,
                content_interpretation_obu(0, 0, Some(lr)),
                content_interpretation_obu(1, 0, Some(BASE_TIMING)),
                &grp
            ],
            rule,
            false,
        ),
        (
            obus![
                td(),
                &s,
                content_interpretation_obu(0, 0, Some(BASE_TIMING)),
                content_interpretation_obu(1, 0, Some(lr)),
                &grp
            ],
            rule,
            true,
        ),
        (
            obus![
                td(),
                &s,
                tc5_obu(),
                td(),
                content_interpretation_obu(0, 0, Some(lr)),
                open_loop_key_obu()
            ],
            rule,
            false,
        ),
    ]);
}

#[test]
fn metadata_timecode_n_frames_rap_resent_identical_ci_repairs() {
    check_rap_resent_repairs(&annex_b_obu(0x10, &[]));
}

#[test]
fn metadata_timecode_n_frames_rap_resent_identical_ci_before_timecode_reports_once() {
    let ci = content_interpretation_obu(0, 0, Some(low_rate()));
    check_cnt(
        &obus![
            td(),
            seq01(),
            &ci,
            td(),
            &ci,
            tc5_obu(),
            annex_b_obu(0x10, &[])
        ],
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
}

#[test]
fn metadata_timecode_n_frames_rap_eager_pairing_for_one_layer_does_not_suppress_other() {
    let ci0 = content_interpretation_scan_obu_at(0, 0, 0, Some(low_rate()));
    let ci1 = content_interpretation_scan_obu_at(1, 0, 0, Some(low_rate()));
    let r = validate(&obus![
        td(),
        seq01(),
        &ci0,
        &ci1,
        td(),
        &ci0,
        tc5_obu(),
        &ci1,
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 1), &[])
    ]);
    assert_eq!(n_frames_errors_for_xlayer(&r, 0), 1, "{r}");
    assert_eq!(n_frames_errors_for_xlayer(&r, 1), 1, "{r}");
    assert_err_count(&r, "metadata/timecode-n-frames-exceeds-rate", 2);
}

#[test]
fn metadata_timecode_n_frames_double_clk_same_layer_same_tu_repairs_once() {
    let ci = content_interpretation_obu(0, 0, Some(low_rate()));
    let clk = annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]);
    check_cnt(
        &obus![td(), seq01(), &ci, td(), tc5_obu(), &ci, &clk, &clk],
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
}

#[test]
fn metadata_timecode_n_frames_olk_rap_resent_identical_ci_repairs() {
    check_rap_resent_repairs(&open_loop_key_obu());
}

#[test]
fn timecode_targeting_batch_2() {
    let s = seq01();
    let lr = low_rate();
    let ci = content_interpretation_obu(0, 0, Some(lr));
    let changed = CiTiming {
        display_tick: 1000,
        time_scale: 3000,
        equal_picture_interval: true,
        num_ticks_minus_1: 1,
    };
    check_cnt(
        &obus![
            td(),
            &s,
            &ci,
            td(),
            tc5_obu(),
            content_interpretation_obu(0, 0, Some(changed)),
            annex_b_obu(0x10, &[])
        ],
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
    check_cnt(
        &obus![td(), &s, &ci, tc5_obu(), td(), &ci],
        "metadata/timecode-n-frames-exceeds-rate",
        1,
    );
    let ci2 = content_interpretation_scan_obu(2, None);
    check_cnt(
        &obus![td(), &s, &ci2, global_scan_type_obu(0x00, 0), td(), &ci2],
        "metadata/scan-type-ci-scan-type-mismatch",
        1,
    );
    let u5 = timecode_unit_bits(5, Some(0), Some(0), Some(0));
    check_err(
        &obus![
            td(),
            &s,
            global_timecode_group_layer_values_obu(1, 0x01, &u5),
            td(),
            annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]),
            content_interpretation_scan_obu_at(1, 0, 0, Some(lr))
        ],
        "metadata/timecode-n-frames-exceeds-rate",
    );

    let seed = global_timecode_group_layer_values_obu(
        1,
        0x01,
        &timecode_unit_bits(0, Some(0), Some(0), Some(0)),
    );
    let omit =
        global_timecode_group_layer_values_obu(1, 0x01, &timecode_unit_bits(0, None, None, None));
    for same_tu in [true, false] {
        for clk_x in [0u8, 1] {
            let clk = annex_b_obu_with_header(&layer_obu_header(4, 0, 0, clk_x), &[]);
            let data = if same_tu {
                obus![td(), &s, &seed, td(), &omit, clk]
            } else {
                obus![td(), &s, &seed, td(), clk, td(), &omit]
            };
            if clk_x == 0 {
                check_ok(&data, "metadata/timecode-inferred-without-previous");
            } else {
                check_msg(
                    &data,
                    "metadata/timecode-inferred-without-previous",
                    "seconds_value",
                );
            }
        }
    }

    let mut b0 = Bits::default();
    tbits! { b0; f(0, 5), bit(1), zeros(33), align() }
    check_msg(
        &obus![
            td(),
            &s,
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 0),
                &metadata_short_payload(0x20, 4, &b0.into_bytes())
            ),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 1, 0),
                &metadata_short_payload(0x20, 4, &timecode_unit_bits(0, None, None, None))
            )
        ],
        "metadata/timecode-inferred-without-previous",
        "seconds_value",
    );

    let mut b1 = Bits::default();
    tbits! { b1; f(0, 5), bit(1), zeros(2), f(5, 9), zeros(22), align() }
    check_ok(
        &obus![
            td(),
            &s,
            &ci,
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x00, 4, &b1.into_bytes())
            )
        ],
        "metadata/timecode-n-frames-exceeds-rate",
    );

    for (ct, want_warn) in [(7, true), (6, false)] {
        let mut b = Bits::default();
        tbits! { b; f(ct, 5), bit(1), zeros(33), align() }
        let r = validate(&global_metadata_short_stream(&metadata_short_payload(
            0x00,
            4,
            &b.into_bytes(),
        )));
        assert_eq!(
            has_warning(&r, "metadata/timecode-counting-type-reserved"),
            want_warn,
            "{r}"
        );
        if want_warn {
            assert!(only_lacks_coded_layer(&r), "{r}");
        }
    }
}
