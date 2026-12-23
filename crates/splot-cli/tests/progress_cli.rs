// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `--progress` of `splot encode` and `splot decode`.

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, assert_contains_all, conformance_vector, run_flags, run_flags_ok};

fn clip(frames: u8) -> Tmp {
    let mut y4m = b"YUV4MPEG2 W64 H64 F30:1 Ip A1:1 C420jpeg\n".to_vec();
    for frame in 0..frames {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend((0..64 * 64 * 3 / 2).map(|at| (at % 64) as u8 * 3 + frame * 8));
    }
    Tmp::input("y4m", &y4m)
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8(out.stderr.clone()).expect("stderr is UTF-8")
}

#[test]
fn encode_reports_each_pass_and_keeps_its_output() {
    let input = clip(6);
    let encode = |flags: &str| {
        let output = Tmp::out("ivf");
        let run = run_flags_ok(&["encode", input.s(), "-o", output.s()], flags);
        (output.read(), stderr(&run))
    };
    let settings = "--preset 10 --threads 2 --bitrate 200 --two-pass --limit 5";
    let (bytes, quiet) = encode(settings);
    assert_eq!(quiet, "");
    assert_eq!(
        encode(&format!("{settings} --progress off")),
        (bytes.clone(), String::new())
    );
    let (shown_bytes, shown) = encode(&format!("{settings} --progress on"));
    assert_eq!(shown_bytes, bytes);
    assert!(!shown.contains(['\r', '\x1b']), "{shown}");
    let lines: Vec<&str> = shown.lines().collect();
    assert_eq!(lines.len(), 3, "{shown}");
    assert_contains_all(
        lines[0],
        &["64x64 yuv420 8-bit 30.00 fps", "preset 10", "2 threads"],
    );
    assert_contains_all(lines[1], &["pass 1/2", "frame 5/5", " fps", "x"]);
    assert_contains_all(
        lines[2],
        &["pass 2/2", "frame 5/5", " fps", "b/s", "B", "PSNR-Y"],
    );
    let (_, whole) = encode("--preset 10 --threads 2 --progress on");
    assert_contains_all(&whole, &["encode  ", "frame 6/6"]);
}

#[test]
fn decode_reports_pictures_and_keeps_standard_output() {
    let input = conformance_vector("syn-3frame-multiref-64x64.ivf");
    let input = input.to_str().expect("UTF-8 path");
    for format in ["--output-format hash", "-o -"] {
        let decode = |flags: &str| {
            let run = run_flags_ok(&["decode", input], &format!("{format} {flags}"));
            (run.stdout.clone(), stderr(&run))
        };
        let (samples, quiet) = decode("");
        assert_eq!(quiet, "");
        assert_eq!(decode("--progress off"), (samples.clone(), String::new()));
        let (shown_samples, shown) = decode("--progress on");
        assert_eq!(shown_samples, samples);
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(lines.len(), 2, "{shown}");
        assert_contains_all(lines[0], &["64x64 yuv420 8-bit, ", " threads, "]);
        assert_contains_all(lines[1], &["decode  ", "frame 3", " fps", "b/s"]);
    }
}

#[test]
fn a_failed_decode_tells_how_far_it_came() {
    let stream = std::fs::read(conformance_vector("syn-3frame-multiref-64x64.ivf"))
        .expect("read the vector");
    let input = Tmp::input("ivf", &stream[..stream.len() - 1]);
    let decode = |input: &Tmp| {
        let run = run_flags(
            &["decode", input.s()],
            "--output-format null --threads 1 --progress on",
        );
        assert_eq!(run.status.code(), Some(1));
        stderr(&run)
    };
    let shown = decode(&input);
    let (status, diagnostic) = shown.split_once("rule_id: ").expect("a diagnostic");
    assert_contains_all(status, &["%", "frame 2"]);
    assert!(diagnostic.starts_with("decode/malformed-source"), "{shown}");
    let shown = decode(&Tmp::input("ivf", &stream[..40]));
    assert!(shown.starts_with("rule_id: "), "{shown}");
}

/// The bitrate that a decode of `input` shows at its end.
fn shown_bitrate(input: &Tmp, flags: &str) -> String {
    let flags = format!("--output-format null --progress on {flags}");
    let shown = stderr(&run_flags_ok(&["decode", input.s()], &flags));
    let end = shown.find("b/s").expect("a bitrate");
    let start = shown[..end].rfind("  ").expect("a separator");
    shown[start..end].to_owned()
}

#[test]
fn decode_bitrate_ignores_the_timestamp_unit_and_the_layer_count() {
    let vector = |name| std::fs::read(conformance_vector(name)).expect("read the vector");
    let mut stream = vector("syn-3frame-multiref-64x64.ivf");
    let expected = shown_bitrate(&Tmp::input("ivf", &stream), "");
    let units_per_second = 3000u32;
    stream[16..20].copy_from_slice(&units_per_second.to_le_bytes());
    let mut at = 32;
    for pts in [0u64, 100, 200] {
        stream[at + 4..at + 12].copy_from_slice(&pts.to_le_bytes());
        let size: [u8; 4] = stream[at..at + 4].try_into().expect("four bytes");
        at += 12 + u32::from_le_bytes(size) as usize;
    }
    assert_eq!(shown_bitrate(&Tmp::input("ivf", &stream), ""), expected);

    let input = clip(4);
    let output = Tmp::out("ivf");
    let settings = "--preset 10 --threads 2 --embedded-layers 2 --progress on";
    let shown = stderr(&run_flags_ok(
        &["encode", input.s(), "-o", output.s()],
        settings,
    ));
    let bitrate = shown_bitrate(&output, "");
    let number = |text: &str| -> f64 {
        let text = text.split_whitespace().next().expect("a number");
        text.parse().expect("a number")
    };
    let end = shown.find("b/s").expect("a bitrate");
    let start = shown[..end].rfind("  ").expect("a separator");
    let ratio = number(&bitrate) / number(&shown[start..end]);
    assert!((0.9..1.3).contains(&ratio), "{bitrate}: {shown}");
}

#[test]
fn an_exactly_coded_frame_keeps_the_mean_psnr_finite() {
    let mut y4m = b"YUV4MPEG2 W64 H64 F30:1 Ip A1:1 C420jpeg\n".to_vec();
    y4m.extend_from_slice(b"FRAME\n");
    y4m.extend([128; 64 * 64 * 3 / 2]);
    y4m.extend_from_slice(b"FRAME\n");
    y4m.extend((0..64 * 64 * 3 / 2).map(|at: u32| (at * at / 7) as u8));
    let (input, output) = (Tmp::input("y4m", &y4m), Tmp::out("ivf"));
    let settings = "--preset 10 --threads 2 --qp 200 --stats --progress on";
    let run = run_flags_ok(&["encode", input.s(), "-o", output.s()], settings);
    let shown = stderr(&run);
    let stats = String::from_utf8(run.stdout).expect("UTF-8");
    assert!(stats.contains("inf"), "{stats}");
    assert!(
        shown.contains("PSNR-Y ") && !shown.contains("inf"),
        "{shown}"
    );
}
