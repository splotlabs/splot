// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI round-trip for `--bridge-frames`.

#![cfg(not(coverage))]
#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, run_flags_ok, splot, splot_ok};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::ivf::parse_ivf_partial;
use splot_core::types::ObuType;

#[test]
fn bridge_frames_cli_round_trip_validates_strict_and_decodes() {
    let (w, h) = (320usize, 200usize);
    let mut y4m = format!("YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
    for f in 0..5 {
        y4m.extend_from_slice(b"FRAME\n");
        for y in 0..h {
            for x in 0..w {
                y4m.push((((x + f * 5) * 3 + (y + f * 3) * 7) % 219 + 16) as u8);
            }
        }
        for _ in 0..2 {
            for y in 0..(h / 2) {
                for x in 0..(w / 2) {
                    y4m.push((((x + y + f * 2) % 160) + 48) as u8);
                }
            }
        }
    }
    let (inp, ivf, raw) = (Tmp::input("y4m", &y4m), Tmp::out("ivf"), Tmp::out("yuv"));
    run_flags_ok(
        &["encode", inp.s(), "-o", ivf.s()],
        "--preset 8 --low-delay --resize-schedule 8,20,24,16,8 --bridge-frames",
    );
    let ivf_bytes = ivf.read();
    let parsed_ivf = parse_ivf_partial(&ivf_bytes);
    assert!(parsed_ivf.error.is_none(), "{:?}", parsed_ivf.error);
    let bridges: usize = parsed_ivf
        .frames
        .iter()
        .map(|f| {
            let p = parse_annex_b_obus_partial(f.payload);
            assert!(p.error.is_none(), "{:?}", p.error);
            p.obus
                .iter()
                .filter(|o| o.header.obu_type == ObuType::BridgeFrame)
                .count()
        })
        .sum();
    assert!(bridges >= 3, "got {bridges}");
    let val = splot_ok(&["validate", "--strict", ivf.s()]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&val.stdout),
        String::from_utf8_lossy(&val.stderr)
    );
    assert!(combined.contains("0 error(s), 0 warning(s), 0 info"));
    splot_ok(&[
        "decode",
        ivf.s(),
        "--output",
        raw.s(),
        "--output-format",
        "raw",
    ]);
    let fb = |w: usize, h: usize| w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    assert_eq!(
        raw.read().len(),
        fb(320, 200) * 2 + fb(128, 80) + fb(107, 67) + fb(160, 100)
    );
    for bad in [
        &["encode", inp.s(), "-o", ivf.s(), "--bridge-frames"][..],
        &[
            "encode",
            inp.s(),
            "-o",
            ivf.s(),
            "--resize-schedule",
            "8,33",
            "--bridge-frames",
        ],
    ] {
        assert_eq!(splot(bad).status.code(), Some(2), "{bad:?}");
    }
}
