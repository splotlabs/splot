// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI round-trip for `--bridge-frames`: verifies `splot encode`,
//! `OBU_BRIDGE_FRAME` presence, `splot validate --strict`, `splot decode`, and
//! usage-error refusals.

#![cfg(not(coverage))]
#![expect(clippy::expect_used)]

mod common;
use common::{splot, temp_input, temp_output};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::ivf::parse_ivf_partial;
use splot_core::types::ObuType;

fn synthetic_320x200_y4m(frames: usize) -> Vec<u8> {
    let (w, h) = (320usize, 200usize);
    let mut out = format!("YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
    for f in 0..frames {
        out.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            for x in 0..w {
                out.push((((x + f * 5) * 3 + (y + f * 3) * 7) % 219 + 16) as u8);
            }
        }
        for _ in 0..2 {
            for y in 0..(h / 2) {
                for x in 0..(w / 2) {
                    out.push((((x + y + f * 2) % 160) + 48) as u8);
                }
            }
        }
    }
    out
}

#[test]
fn bridge_frames_cli_round_trip_validates_strict_and_decodes() {
    let y4m = synthetic_320x200_y4m(5);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().expect("input path"),
        ivf.to_str().expect("ivf path"),
        raw.to_str().expect("raw path"),
    );

    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--preset",
        "8",
        "--low-delay",
        "--resize-schedule",
        "8,20,24,16,8",
        "--bridge-frames",
    ]);
    assert!(encode.status.success(), "{encode:?}");

    let ivf_bytes = std::fs::read(&ivf).expect("read ivf");
    let parsed_ivf = parse_ivf_partial(&ivf_bytes);
    assert!(parsed_ivf.error.is_none(), "{:?}", parsed_ivf.error);
    let bridge_count: usize = parsed_ivf
        .frames
        .iter()
        .map(|f| {
            let p = parse_annex_b_obus_partial(f.payload);
            assert!(p.error.is_none(), "{:?}", p.error);
            p.obus
                .iter()
                .filter(|obu| obu.header.obu_type == ObuType::BridgeFrame)
                .count()
        })
        .sum();
    assert!(
        bridge_count >= 3,
        "expected chained bridge frames, got {bridge_count}"
    );

    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let stdout = String::from_utf8_lossy(&validate.stdout);
    let stderr = String::from_utf8_lossy(&validate.stderr);
    assert!(
        stdout.contains("0 error(s), 0 warning(s), 0 info")
            || stderr.contains("0 error(s), 0 warning(s), 0 info"),
        "expected clean strict validation, got stdout={stdout:?} stderr={stderr:?}"
    );

    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    let frame_bytes = |w: usize, h: usize| w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    let expected_len = frame_bytes(320, 200)
        + frame_bytes(128, 80)
        + frame_bytes(107, 67)
        + frame_bytes(160, 100)
        + frame_bytes(320, 200);
    assert_eq!(std::fs::read(&raw).expect("read raw").len(), expected_len);

    // Refused without --resize-schedule or with denominator > 32.
    for bad_args in [
        &["encode", input_s, "-o", ivf_s, "--bridge-frames"][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_s,
            "--resize-schedule",
            "8,33",
            "--bridge-frames",
        ][..],
    ] {
        let bad = splot(bad_args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }

    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}
