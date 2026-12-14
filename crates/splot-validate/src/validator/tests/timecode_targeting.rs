// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn grp_tc(xbit: u8, mmap: u8, unit: &[u8]) -> Vec<u8> {
    assert!(unit.len() < 128 && xbit < 31);
    let mut p = vec![0x00, 0x00, 0x04, 0x10, unit.len() as u8, 0x60, 0x00];
    p.extend_from_slice(&(1u32 << xbit).to_be_bytes());
    p.push(mmap);
    p.extend_from_slice(unit);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &p)
}
fn low_rate() -> CiTiming {
    CiTiming {
        time_scale: 1000,
        ..BASE_TIMING
    }
}
fn tc5() -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, 31),
        &timecode_flagged_payload(5, Some(0), Some(0), Some(0)),
    )
}
fn seq01() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 1))
}
fn check_rap_repairs(rap: &[u8]) {
    let ci = content_interpretation_obu(0, 0, Some(low_rate()));
    let prefix = obus![td(), seq01(), &ci, td()];
    let off = prefix.len() as u64 + 1;
    let r = validate(&obus![prefix, tc5(), &ci, rap]);
    assert!(
        r.errors()
            .any(|d| d.rule_id == "metadata/timecode-n-frames-exceeds-rate"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(off)),
        "{r}"
    );
}

#[test]
fn metadata_timecode_n_frames_rap_resent_identical_ci_repairs() {
    check_rap_repairs(&annex_b_obu(0x10, &[]));
}

#[test]
fn metadata_timecode_n_frames_olk_rap_resent_identical_ci_repairs() {
    check_rap_repairs(&open_loop_key_obu());
}

#[test]
fn timecode_targeting_batch_1() {
    let (s, lr) = (seq01(), low_rate());
    let ci = content_interpretation_obu(0, 0, Some(lr));
    let grp = obus![
        td(),
        grp_tc(0, 0x02, &timecode_unit_bits(2, Some(0), Some(0), Some(0)))
    ];
    let rule = "metadata/timecode-n-frames-exceeds-rate";
    chk_cases! {
        rule =>
            [td(), &s, &ci, content_interpretation_obu(1, 0, Some(BASE_TIMING)), &grp] => false,
            [td(), &s, content_interpretation_obu(0, 0, Some(BASE_TIMING)), content_interpretation_obu(1, 0, Some(lr)), &grp] => true,
            [td(), &s, tc5(), td(), &ci, open_loop_key_obu()] => false;
    }
    let clk0 = annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 0), &[]);
    chk!(cnt rule, 1; td(), &s, &ci, td(), &ci, tc5(), annex_b_obu(0x10, &[]));
    chk!(cnt rule, 1; td(), &s, &ci, td(), tc5(), &ci, &clk0, &clk0);
    let (ci0, ci1) = (
        content_interpretation_scan_obu_at(0, 0, 0, Some(lr)),
        content_interpretation_scan_obu_at(1, 0, 0, Some(lr)),
    );
    let r = validate(&obus![
        td(),
        &s,
        &ci0,
        &ci1,
        td(),
        &ci0,
        tc5(),
        &ci1,
        &clk0,
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 1), &[])
    ]);
    for x in [0, 1] {
        assert_eq!(
            r.errors()
                .filter(|d| d.rule_id == rule
                    && d.message
                        .contains(&format!("obu_xlayer_id {x} / obu_mlayer_id 0")))
                .count(),
            1,
            "{r}"
        );
    }
    assert_err_count(&r, rule, 2);
    let changed = CiTiming {
        time_scale: 3000,
        ..BASE_TIMING
    };
    chk!(cnt rule, 1; td(), &s, &ci, td(), tc5(), content_interpretation_obu(0, 0, Some(changed)), annex_b_obu(0x10, &[]));
    chk!(cnt rule, 1; td(), &s, &ci, tc5(), td(), &ci);
    let ci2 = content_interpretation_scan_obu(2, None);
    chk!(cnt "metadata/scan-type-ci-scan-type-mismatch", 1; td(), &s, &ci2, global_scan_type_obu(0x00, 0), td(), &ci2);
    chk!(err rule; td(), &s, grp_tc(1, 0x01, &timecode_unit_bits(5, Some(0), Some(0), Some(0))), td(), &clk0, content_interpretation_scan_obu_at(1, 0, 0, Some(lr)));

    let (seed, omit) = (
        grp_tc(1, 0x01, &timecode_unit_bits(0, Some(0), Some(0), Some(0))),
        grp_tc(1, 0x01, &timecode_unit_bits(0, None, None, None)),
    );
    for same_tu in [true, false] {
        for x in [0u8, 1] {
            let clk = annex_b_obu_with_header(&layer_obu_header(4, 0, 0, x), &[]);
            let d = if same_tu {
                obus![td(), &s, &seed, td(), &omit, clk]
            } else {
                obus![td(), &s, &seed, td(), clk, td(), &omit]
            };
            if x == 0 {
                check_ok(&d, "metadata/timecode-inferred-without-previous");
            } else {
                check_msg(
                    &d,
                    "metadata/timecode-inferred-without-previous",
                    "seconds_value",
                );
            }
        }
    }
    let (mut b0, mut b1) = (Bits::default(), Bits::default());
    tbits! { b0; f(0, 5), bit(1), zeros(33), align() }
    chk!(msg "metadata/timecode-inferred-without-previous", "seconds_value"; td(), &s, metadata_short_obu_at(0, 0x20, 4, &b0.into_bytes()), annex_b_obu_with_header(&layer_obu_header(8, 0, 1, 0), &metadata_short_payload(0x20, 4, &timecode_unit_bits(0, None, None, None))));
    tbits! { b1; f(0, 5), bit(1), zeros(2), f(5, 9), zeros(22), align() }
    chk!(ok rule; td(), &s, &ci, metadata_short_obu_at(31, 0x00, 4, &b1.into_bytes()));
    for (ct, want) in [(7, true), (6, false)] {
        let mut b = Bits::default();
        tbits! { b; f(ct, 5), bit(1), zeros(33), align() }
        let r = validate(&global_metadata_short_stream(&metadata_short_payload(
            0x00,
            4,
            &b.into_bytes(),
        )));
        assert_eq!(
            has_warning(&r, "metadata/timecode-counting-type-reserved"),
            want,
            "{r}"
        );
        if want {
            assert!(only_lacks_coded_layer(&r), "{r}");
        }
    }
}
