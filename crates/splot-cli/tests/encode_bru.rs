// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI round-trip for `--low-delay --bru`: verifies `splot encode`,
//! `splot validate --strict`, and `splot decode` with both whole-frame inactive
//! copies and partial active/support/inactive multi-tile frames.

#![cfg(not(coverage))]
#![expect(clippy::expect_used)]

mod common;
use common::{splot, temp_input, temp_output};

#[test]
fn bru_low_delay_cli_round_trip_validates_strict_and_decodes() {
    let (w, h) = (256usize, 192usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut y0 = vec![0u8; w * h];
    let mut u0 = vec![0u8; cw * ch];
    let mut v0 = vec![0u8; cw * ch];
    for y in 0..h {
        for x in 0..w {
            y0[y * w + x] = ((x * 3 + y * 5) % 210 + 20) as u8;
        }
    }
    for y in 0..ch {
        for x in 0..cw {
            u0[y * cw + x] = ((x * 2 + y * 3) % 160 + 48) as u8;
            v0[y * cw + x] = ((x * 3 + y * 2) % 160 + 48) as u8;
        }
    }
    let mut y2 = y0.clone();
    let mut u2 = u0.clone();
    let mut v2 = v0.clone();
    for y in 4..48 {
        for x in 4..48 {
            y2[y * w + x] = y2[y * w + x].wrapping_add(95);
        }
    }
    for y in 2..24 {
        for x in 2..24 {
            u2[y * cw + x] = u2[y * cw + x].wrapping_add(45);
            v2[y * cw + x] = v2[y * cw + x].wrapping_add(45);
        }
    }
    let mut y4m = format!("YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
    for (y, u, v) in [
        (&y0, &u0, &v0),
        (&y0, &u0, &v0),
        (&y2, &u2, &v2),
        (&y2, &u2, &v2),
    ] {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend_from_slice(y);
        y4m.extend_from_slice(u);
        y4m.extend_from_slice(v);
    }

    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );

    let bad = splot(&["encode", input_s, "-o", ivf_s, "--bru"]);
    assert!(
        !bad.status.success(),
        "expected --bru without --low-delay to fail"
    );

    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--low-delay",
        "--bru",
        "--preset",
        "8",
        "--qp",
        "120",
        "--tiles",
        "2x2",
        "--preset-set",
        "max_block_log2=6",
    ]);
    assert!(encode.status.success(), "{encode:?}");

    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");

    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    let bytes = std::fs::read(&raw).unwrap();
    let frame_bytes = w * h + 2 * cw * ch;
    assert_eq!(bytes.len(), 4 * frame_bytes);
    assert_eq!(&bytes[frame_bytes..2 * frame_bytes], &bytes[..frame_bytes]);
    assert_ne!(
        &bytes[2 * frame_bytes..2 * frame_bytes + 48 * w],
        &bytes[..48 * w],
        "partial active frame 2 must differ from frame 0 in its patched region"
    );
    assert_eq!(
        &bytes[2 * frame_bytes + 128 * w..2 * frame_bytes + h * w],
        &bytes[128 * w..h * w],
        "inactive bottom rows of frame 2 must copy frame 0"
    );
    assert_eq!(
        &bytes[3 * frame_bytes..4 * frame_bytes],
        &bytes[2 * frame_bytes..3 * frame_bytes]
    );

    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}
