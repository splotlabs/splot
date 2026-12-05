// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end encoder oracle: `splot encode` codes a 4:2:0, 4:2:2 or 4:4:4
//! Y4M clip as key frames and a mini-GOP with a hidden frame, `splot validate`
//! finds the stream conformant, and `splot decode` returns the frames in input
//! order with the PSNR against the source that the encoder reported. The IVF
//! bytes do not depend on `--threads`. Coverage builds skip it: other tests
//! reach the gated lines, and instrumented encoding takes minutes.

#![cfg(not(coverage))]
#![expect(clippy::unwrap_used, clippy::expect_used)]

mod common;
use common::{splot, temp_input, temp_output};

const WIDTH: usize = 72;
const HEIGHT: usize = 24;
const FRAMES: usize = 6;

/// Chroma subsampling `(x, y)` of 4:2:0, 4:2:2 and 4:4:4.
const YUV420: (usize, usize) = (1, 1);
const YUV422: (usize, usize) = (1, 0);
const YUV444: (usize, usize) = (0, 0);

/// The planes of a frame with chroma subsampling `(sub_x, sub_y)`.
fn plane_sizes((sub_x, sub_y): (usize, usize)) -> [(usize, usize); 3] {
    let chroma = (WIDTH >> sub_x, HEIGHT >> sub_y);
    [(WIDTH, HEIGHT), chroma, chroma]
}

/// A Y4M clip of `count` frames with moving gradients and texture at `bits`
/// per sample and chroma subsampling `subsampling`.
fn synthetic_y4m(bits: u32, subsampling: (usize, usize), count: usize) -> (Vec<u8>, Vec<Vec<u16>>) {
    let layout = ["444", "422", "420"][subsampling.0 + subsampling.1];
    let tag = match (bits, layout) {
        (8, "420") => "C420jpeg".to_owned(),
        (8, _) => format!("C{layout}"),
        _ => format!("C{layout}p10"),
    };
    let mut y4m = format!("YUV4MPEG2 W{WIDTH} H{HEIGHT} F30:1 Ip A1:1 {tag}\n").into_bytes();
    let max = (1u32 << bits) - 1;
    let mut frames = Vec::new();
    for frame in 0..count {
        y4m.extend_from_slice(b"FRAME\n");
        let mut samples = Vec::new();
        for (plane, (w, h)) in plane_sizes(subsampling).into_iter().enumerate() {
            for y in 0..h {
                for x in 0..w {
                    let texture = ((x * 7 + y * 13 + frame * 5 + plane * 3) % 23) as u32;
                    let ramp = ((x + y * 2 + frame * 4) as u32 * max) / 200;
                    let sample = ((ramp + texture * max / 64) % (max + 1)) as u16;
                    samples.push(sample);
                    if bits == 8 {
                        y4m.push(sample as u8);
                    } else {
                        y4m.extend_from_slice(&sample.to_le_bytes());
                    }
                }
            }
        }
        frames.push(samples);
    }
    (y4m, frames)
}

fn psnr(source: &[u16], decoded: &[u16], bits: u32) -> f64 {
    let sse: f64 = source
        .iter()
        .zip(decoded)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    if sse == 0.0 {
        return f64::INFINITY;
    }
    let peak = f64::from((1u32 << bits) - 1);
    10.0 * (peak * peak * source.len() as f64 / sse).log10()
}

fn round_trip(bits: u32, subsampling: (usize, usize), rate_control: &[&str]) {
    let (y4m, source) = synthetic_y4m(bits, subsampling, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );

    let mut args = vec!["encode", input_s, "-o", ivf_s, "--keyint", "4", "--stats"];
    args.extend(rate_control);
    let encode = splot(&args);
    assert!(encode.status.success(), "{encode:?}");
    let stats = String::from_utf8(encode.stdout).unwrap();
    let mut reported = [[f64::NAN; 3]; FRAMES];
    for line in stats.lines().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        reported[fields[1].parse::<usize>().unwrap()] =
            core::array::from_fn(|plane| fields[4 + plane].parse().unwrap());
    }
    assert_eq!(stats.lines().count(), FRAMES + 1, "{stats}");

    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");

    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    let bytes = std::fs::read(&raw).unwrap();
    let decoded: Vec<u16> = if bits == 8 {
        bytes.iter().map(|&b| u16::from(b)).collect()
    } else {
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    };
    let sizes = plane_sizes(subsampling);
    let frame_len: usize = sizes.iter().map(|(w, h)| w * h).sum();
    assert_eq!(decoded.len(), FRAMES * frame_len);
    for (index, (frame, coded)) in source.iter().zip(decoded.chunks(frame_len)).enumerate() {
        let mut start = 0;
        for (plane, (w, h)) in sizes.into_iter().enumerate() {
            let span = start..start + w * h;
            start = span.end;
            let measured = psnr(&frame[span.clone()], &coded[span.clone()], bits);
            let expected = reported[index][plane];
            if rate_control.contains(&"--lossless") {
                assert_eq!(
                    frame[span.clone()],
                    coded[span.clone()],
                    "frame {index} plane {plane}"
                );
            }
            assert!(
                (measured.is_infinite() && expected.is_infinite())
                    || (measured - expected).abs() < 1e-3,
                "frame {index} plane {plane}: decoded psnr {measured} != encoder psnr {expected}"
            );
            assert!(
                measured > 15.0,
                "frame {index} plane {plane}: psnr {measured}"
            );
        }
    }
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn eight_bit_clip_encodes_validates_and_decodes_to_the_encoder_stats() {
    round_trip(8, YUV420, &["--qp", "90"]);
}

#[test]
fn ten_bit_clip_encodes_validates_and_decodes_to_the_encoder_stats() {
    round_trip(10, YUV420, &["--qp", "90"]);
}

#[test]
fn chroma_422_and_444_clips_encode_validate_and_decode_to_the_encoder_stats() {
    for bits in [8, 10] {
        round_trip(bits, YUV422, &["--qp", "90"]);
        round_trip(bits, YUV444, &["--qp", "90"]);
    }
}

/// `--profile 2` on 4:2:0 and `--profile 31` on 4:4:4 give streams that
/// validate with `--strict` and decode to the encoder stats; a reserved
/// profile, or one that does not allow the chroma format, is refused.
#[test]
fn requested_profiles_validate_and_decode() {
    round_trip(8, YUV420, &["--qp", "90", "--profile", "2"]);
    round_trip(10, YUV444, &["--qp", "90", "--profile", "31"]);
    let (y4m, _) = synthetic_y4m(8, YUV444, 1);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let (input_s, ivf_s) = (input.to_str().unwrap(), ivf.to_str().unwrap());
    for bad in ["3", "5", "32"] {
        let bad = splot(&["encode", input_s, "-o", ivf_s, "--profile", bad]);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--level auto` and `--level 4.0 --tier high` give streams that validate
/// with `--strict` and decode to the encoder stats; an unknown level, a
/// reserved one, the high tier below 4.0 and a level that the clip breaks
/// are refused.
#[test]
fn requested_levels_validate_and_decode() {
    round_trip(8, YUV420, &["--qp", "90", "--level", "auto"]);
    round_trip(
        10,
        YUV444,
        &["--qp", "90", "--level", "4.0", "--tier", "high"],
    );
    let (y4m, _) = synthetic_y4m(8, YUV420, 1);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let (input_s, ivf_s) = (input.to_str().unwrap(), ivf.to_str().unwrap());
    for bad in [
        &["--level", "9.0"][..],
        &["--level", "3.1", "--tier", "high"],
        &["--level", "2.0", "--rc", "cbr", "--bitrate", "2000"],
    ] {
        let mut args = vec!["encode", input_s, "-o", ivf_s];
        args.extend(bad);
        let bad = splot(&args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--decoder-model` streams in CBR validate with no finding and decode to
/// the encoder recon; the encoder refuses the decoder model without a
/// decoder buffer and at level `max`.
#[test]
fn decoder_model_streams_validate_and_decode() {
    let model = [
        "--rc",
        "cbr",
        "--bitrate",
        "300",
        "--timing-info",
        "--decoder-model",
    ];
    round_trip(8, YUV420, &[&model[..], &["--level", "auto"]].concat());
    round_trip(
        10,
        YUV444,
        &[&model[..], &["--level", "4.0", "--tier", "high"]].concat(),
    );
    let (y4m, _) = synthetic_y4m(8, YUV420, 1);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let (input_s, ivf_s) = (input.to_str().unwrap(), ivf.to_str().unwrap());
    for bad in [
        &[
            "--qp",
            "90",
            "--level",
            "2.0",
            "--timing-info",
            "--decoder-model",
        ][..],
        &[&model[..], &["--level", "max"]].concat(),
    ] {
        let mut args = vec!["encode", input_s, "-o", ivf_s];
        args.extend(bad);
        let bad = splot(&args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--still` codes the first input frame as a single picture: it validates
/// with no finding and decodes to that one frame.
#[test]
fn still_pictures_validate_and_decode() {
    for (bits, subsampling) in [(8, YUV420), (10, YUV444)] {
        let (y4m, _) = synthetic_y4m(bits, subsampling, FRAMES);
        let input = temp_input("y4m", &y4m);
        let ivf = temp_output("ivf");
        let raw = temp_output("yuv");
        let (input_s, ivf_s, raw_s) = (
            input.to_str().unwrap(),
            ivf.to_str().unwrap(),
            raw.to_str().unwrap(),
        );
        let encode = splot(&["encode", input_s, "-o", ivf_s, "--qp", "90", "--still"]);
        assert!(encode.status.success(), "{encode:?}");
        let validate = splot(&["validate", "--strict", ivf_s]);
        assert!(validate.status.success(), "{validate:?}");
        let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
        assert!(decode.status.success(), "{decode:?}");
        let samples: usize = plane_sizes(subsampling).iter().map(|(w, h)| w * h).sum();
        let bytes_per_sample = if bits == 8 { 1 } else { 2 };
        assert_eq!(
            std::fs::read(&raw).unwrap().len(),
            samples * bytes_per_sample
        );
        for path in [input, ivf, raw] {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `--low-delay` is the `mini_gop_size=1`, `bitrate_mini_gop_size=1` and
/// `lookahead_frames=1` overrides: every frame is coded and shown in input order.
/// With `implicit_output` the IVF holds one frame per input frame, in coding
/// order with non-monotonic pts, and `splot decode` returns every frame in
/// input order.
#[test]
fn implicit_output_clips_decode_in_input_order() {
    let flags = ["--qp", "90", "--preset-set", "implicit_output=true"];
    round_trip(8, YUV420, &flags);
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let mut args = vec![
        "encode",
        input.to_str().unwrap(),
        "-o",
        ivf.to_str().unwrap(),
    ];
    args.extend(["--keyint", "4"]);
    args.extend(flags);
    assert!(splot(&args).status.success());
    let bytes = std::fs::read(&ivf).unwrap();
    let (mut at, mut pts) = (32, Vec::new());
    while at + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        pts.push(u64::from_le_bytes(
            bytes[at + 4..at + 12].try_into().unwrap(),
        ));
        at += 12 + size;
    }
    assert!(!pts.is_sorted(), "{pts:?}");
    pts.sort_unstable();
    assert_eq!(pts, (0..FRAMES as u64).collect::<Vec<_>>());
    for path in [input, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--multi-frame-header` streams validate with `--strict` and decode to
/// the reported frames.
#[test]
fn multi_frame_header_clips_validate_and_decode() {
    round_trip(8, YUV420, &["--qp", "90", "--multi-frame-header"]);
}

/// `--output-format annexb` writes the IVF frame payloads back to back with
/// no container header; the raw stream validates with `--strict` and decodes
/// to the frames of the IVF stream.
/// AVM reads the raw Annex B file (it detects the format; no option) and
/// decodes it to the frames of the IVF file.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_annexb_output_like_the_ivf_output() {
    let avmdec = std::env::var_os("SPLOT_AVM_DECODER").expect("set SPLOT_AVM_DECODER");
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let streams = [temp_output("ivf"), temp_output("obu")];
    let raws = [temp_output("yuv"), temp_output("yuv")];
    for (stream, format) in streams.iter().zip(["ivf", "annexb"]) {
        let (input, stream) = (input.to_str().unwrap(), stream.to_str().unwrap());
        let args = [
            "encode",
            input,
            "-o",
            stream,
            "--qp",
            "90",
            "--output-format",
            format,
        ];
        let encode = splot(&args);
        assert!(encode.status.success(), "{encode:?}");
    }
    for (stream, raw) in streams.iter().zip(&raws) {
        let status = std::process::Command::new(&avmdec)
            .arg("--rawvideo")
            .arg("-o")
            .arg(raw)
            .arg(stream)
            .status()
            .unwrap();
        assert!(status.success(), "avmdec {}", stream.display());
    }
    let frames = std::fs::read(&raws[0]).unwrap();
    assert_eq!(frames.len(), FRAMES * (72 * 24 + 2 * 36 * 12));
    assert_eq!(std::fs::read(&raws[1]).unwrap(), frames);
    for path in [&input].into_iter().chain(&streams).chain(&raws) {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn annexb_output_is_the_ivf_payloads_without_the_container() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let (ivf, obu, raw_ivf, raw_obu) = (
        temp_output("ivf"),
        temp_output("obu"),
        temp_output("yuv"),
        temp_output("yuv"),
    );
    let paths = [&input, &ivf, &obu, &raw_ivf, &raw_obu].map(|path| path.to_str().unwrap());
    let [input_s, ivf_s, obu_s, raw_ivf_s, raw_obu_s] = paths;
    let encode = splot(&["encode", input_s, "-o", ivf_s, "--qp", "90"]);
    assert!(encode.status.success(), "{encode:?}");
    let annexb = ["--qp", "90", "--output-format", "annexb"];
    let encode = splot(&[&["encode", input_s, "-o", obu_s][..], &annexb].concat());
    assert!(encode.status.success(), "{encode:?}");
    let (ivf_bytes, obu_bytes) = (std::fs::read(&ivf).unwrap(), std::fs::read(&obu).unwrap());
    let mut payloads = Vec::new();
    let mut at = 32;
    while at < ivf_bytes.len() {
        let size = u32::from_le_bytes(ivf_bytes[at..at + 4].try_into().unwrap()) as usize;
        payloads.extend_from_slice(&ivf_bytes[at + 12..at + 12 + size]);
        at += 12 + size;
    }
    assert_eq!(obu_bytes, payloads);
    let validate = splot(&["validate", "--strict", obu_s]);
    assert!(validate.status.success(), "{validate:?}");
    for (stream, raw) in [(ivf_s, raw_ivf_s), (obu_s, raw_obu_s)] {
        let decode = splot(&["decode", stream, "--output", raw, "--output-format", "raw"]);
        assert!(decode.status.success(), "{decode:?}");
    }
    assert_eq!(
        std::fs::read(&raw_obu).unwrap(),
        std::fs::read(&raw_ivf).unwrap()
    );
    for path in [input, ivf, obu, raw_ivf, raw_obu] {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn low_delay_clips_code_every_frame_in_input_order() {
    round_trip(8, YUV420, &["--qp", "90", "--low-delay"]);
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let encode = |flags: &[&str]| {
        let ivf = temp_output("ivf");
        let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
        args.push(ivf.to_str().unwrap());
        args.extend(["--keyint", "16", "--stats"]);
        args.extend(flags);
        let out = splot(&args);
        assert!(out.status.success(), "{out:?}");
        let bytes = std::fs::read(&ivf).unwrap();
        let _ = std::fs::remove_file(ivf);
        (String::from_utf8(out.stdout).unwrap(), bytes)
    };
    let (stats, low_delay) = encode(&["--low-delay"]);
    let pts: Vec<&str> = stats
        .lines()
        .skip(1)
        .map(|line| line.split(',').nth(1).unwrap())
        .collect();
    assert_eq!(pts, ["0", "1", "2", "3", "4", "5"]);
    let overrides = [
        "--preset-set",
        "mini_gop_size=1",
        "--preset-set",
        "bitrate_mini_gop_size=1",
        "--preset-set",
        "lookahead_frames=1",
    ];
    assert_eq!(encode(&overrides).1, low_delay);
    assert_ne!(encode(&[]).1, low_delay);
    let _ = std::fs::remove_file(input);
}

/// Without a rate-control flag `splot encode` codes `--crf 20`, not the flat
/// `--qp 80`, and `--max-bitrate` alone caps that CRF.
#[test]
fn the_default_rate_control_is_crf_20() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let encode = |flags: &[&str]| {
        let ivf = temp_output("ivf");
        let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
        args.push(ivf.to_str().unwrap());
        args.extend(flags);
        let out = splot(&args);
        assert!(out.status.success(), "{out:?}");
        let bytes = std::fs::read(&ivf).unwrap();
        let _ = std::fs::remove_file(ivf);
        bytes
    };
    let default = encode(&[]);
    assert_eq!(default, encode(&["--crf", "20"]));
    assert_ne!(default, encode(&["--qp", "80"]));
    let capped = encode(&["--max-bitrate", "50", "--buffer", "500"]);
    assert_eq!(
        capped,
        encode(&["--crf", "20", "--max-bitrate", "50", "--buffer", "500"])
    );
    assert_ne!(capped, default, "the cap does not bind");
    let _ = std::fs::remove_file(input);
}

/// `--resize-denominator 16` codes the 72x24 clip at 36x12: the IVF header,
/// the validated stream and its decode have the coded size.
#[test]
fn resized_clips_code_and_decode_at_the_scaled_size() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let encode = splot(&["encode", input_s, "-o", ivf_s, "--resize-denominator", "16"]);
    assert!(encode.status.success(), "{encode:?}");
    let header = std::fs::read(&ivf).unwrap();
    assert_eq!(header[12..16], [36, 0, 12, 0]);
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(
        std::fs::read(&raw).unwrap().len(),
        FRAMES * (36 * 12 + 2 * 18 * 6)
    );
    let bad = splot(&["encode", input_s, "-o", ivf_s, "--resize-denominator", "8"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn resize_schedule_clips_validate_and_decode_at_scheduled_sizes() {
    let (y4m, _) = synthetic_y4m(8, YUV420, 5);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--resize-schedule",
        "8,12,16,12,8",
    ]);
    assert!(encode.status.success(), "{encode:?}");
    // IVF header keeps sequence max dimensions (72x24).
    let header = std::fs::read(&ivf).unwrap();
    assert_eq!(header[12..16], [72, 0, 24, 0]);
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    // 72x24 (D=8), 48x16 (D=12), 36x12 (D=16), 48x16 (D=12), 72x24 (D=8) in 4:2:0 8-bit.
    let frame_bytes = |w: usize, h: usize| w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    let expected_len = frame_bytes(72, 24)
        + frame_bytes(48, 16)
        + frame_bytes(36, 12)
        + frame_bytes(48, 16)
        + frame_bytes(72, 24);
    assert_eq!(std::fs::read(&raw).unwrap().len(), expected_len);

    // Invalid schedule denominators or combining with --resize-denominator fail cleanly.
    for bad_args in [
        &["encode", input_s, "-o", ivf_s, "--resize-schedule", "7"][..],
        &["encode", input_s, "-o", ivf_s, "--resize-schedule", "8,17"][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_s,
            "--resize-schedule",
            "8,12",
            "--resize-denominator",
            "12",
        ][..],
    ] {
        let bad = splot(bad_args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--crop 2,5,2,4` codes the 72x24 clip with a cropping window: the IVF
/// header keeps the coded size, the validated stream decodes to the 65x18
/// window, and a window larger than the frame or an odd 4:2:0 left offset
/// is a usage error.
#[test]
fn cropped_clips_decode_to_the_window() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let encode = splot(&["encode", input_s, "-o", ivf_s, "--crop", "2,5,2,4"]);
    assert!(encode.status.success(), "{encode:?}");
    let header = std::fs::read(&ivf).unwrap();
    assert_eq!(header[12..16], [72, 0, 24, 0]);
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(
        std::fs::read(&raw).unwrap().len(),
        FRAMES * (65 * 18 + 2 * 33 * 9)
    );
    for bad in ["40,40,0,0", "1,2,2,4", "1,2,3"] {
        let bad = splot(&["encode", input_s, "-o", ivf_s, "--crop", bad]);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--cbr-padding` with `--rc cbr` gives a stream that validates with
/// `--strict` and decodes to every frame; without CBR it is a usage error.
#[test]
fn cbr_padding_clips_validate_and_decode() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let cbr = ["--bitrate", "500", "--rc", "cbr", "--cbr-padding"];
    let encode = splot(&[&["encode", input_s, "-o", ivf_s][..], &cbr].concat());
    assert!(encode.status.success(), "{encode:?}");
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(
        std::fs::read(&raw).unwrap().len(),
        FRAMES * (72 * 24 + 2 * 36 * 12)
    );
    let bad = splot(&["encode", input_s, "-o", ivf_s, "--cbr-padding"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--film-grain-block-size 32` and `--film-grain-overlap` with
/// `--matrix-coefficients 0` validate under `--strict`, report the coded
/// flags in `inspect --json`, and decode; without `--film-grain` they fail
/// as usage errors.
#[test]
fn film_grain_modes_validate_and_decode() {
    let mut y4m = b"YUV4MPEG2 W72 H40 F30:1 Ip C444\n".to_vec();
    let mut state = 0x51a7_29c3u32;
    for _ in 0..FRAMES {
        y4m.extend_from_slice(b"FRAME\n");
        for _ in 0..3 * 72 * 40 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let delta = (state % 15) as i32 - 7;
            y4m.push((128 + delta) as u8);
        }
    }
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--film-grain",
        "--film-grain-block-size",
        "32",
        "--film-grain-overlap",
        "--matrix-coefficients",
        "0",
    ]);
    assert!(encode.status.success(), "{encode:?}");
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let inspect = splot(&["inspect", "--json", ivf_s]);
    assert!(inspect.status.success(), "{inspect:?}");
    let json = String::from_utf8(inspect.stdout).unwrap();
    assert!(json.contains("\"overlap_flag\": true"), "{json}");
    assert!(
        json.contains("\"clip_to_restricted_range\": true"),
        "{json}"
    );
    assert!(json.contains("\"film_grain_block_size\": true"), "{json}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(std::fs::read(&raw).unwrap().len(), FRAMES * 3 * 72 * 40);
    for bad_args in [
        &["encode", input_s, "-o", ivf_s, "--film-grain-overlap"][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_s,
            "--film-grain-block-size",
            "16",
        ][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_s,
            "--film-grain-block-size",
            "32",
        ][..],
    ] {
        let bad = splot(bad_args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--film-grain-update` populates multiple `fgm_id` slots on a clip with
/// changing noise, validates under `--strict` (including with temporal layers),
/// and decodes cleanly; without `--film-grain` or with `--still` it fails as a
/// usage error.
#[test]
fn film_grain_update_validates_and_decodes() {
    let mut y4m = b"YUV4MPEG2 W128 H96 F30:1 Ip C420jpeg\n".to_vec();
    let mut state = 0x91e1_0da5u32;
    let amps = [4i32, 4, 18, 18, 4, 18];
    let frame_samples = 128 * 96 + 2 * 64 * 48;
    for amp in amps {
        y4m.extend_from_slice(b"FRAME\n");
        let span = (2 * amp + 1) as u32;
        for _ in 0..frame_samples {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let delta = (state % span) as i32 - amp;
            y4m.push((128 + delta).clamp(0, 255) as u8);
        }
    }
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let ivf_tl = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, ivf_tl_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        ivf_tl.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--preset",
        "8",
        "--film-grain",
        "--film-grain-update",
    ]);
    assert!(encode.status.success(), "{encode:?}");
    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");
    let inspect = splot(&["inspect", "--json", ivf_s]);
    assert!(inspect.status.success(), "{inspect:?}");
    let json = String::from_utf8(inspect.stdout).unwrap();
    assert!(json.contains("\"slot\": 0"), "{json}");
    assert!(json.contains("\"slot\": 1"), "{json}");
    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(
        std::fs::read(&raw).unwrap().len(),
        amps.len() * frame_samples
    );

    let encode_tl = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_tl_s,
        "--preset",
        "6",
        "--film-grain",
        "--film-grain-update",
        "--preset-set",
        "max_tlayer_id=2",
        "--preset-set",
        "implicit_output=true",
    ]);
    assert!(encode_tl.status.success(), "{encode_tl:?}");
    let validate_tl = splot(&["validate", "--strict", ivf_tl_s]);
    assert!(validate_tl.status.success(), "{validate_tl:?}");

    for bad_args in [
        &["encode", input_s, "-o", ivf_s, "--film-grain-update"][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_s,
            "--film-grain",
            "--film-grain-update",
            "--still",
        ][..],
    ] {
        let bad = splot(bad_args);
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    }
    for path in [input, ivf, ivf_tl, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--denoise-noise-level` denoises input frames, enables film grain synthesis
/// standalone (including with `--film-grain-update`, `--film-grain-overlap`,
/// and `--film-grain-block-size 32`), reduces coded size versus `--film-grain`
/// alone, validates under `--strict`, decodes cleanly, and rejects invalid
/// levels or lossless combinations.
#[test]
fn denoise_noise_level_validates_and_decodes() {
    let mut y4m = b"YUV4MPEG2 W128 H96 F30:1 Ip C420jpeg\n".to_vec();
    let mut state = 0x4c11_db71u32;
    let frame_samples = 128 * 96 + 2 * 64 * 48;
    for frame in 0..FRAMES {
        y4m.extend_from_slice(b"FRAME\n");
        let amp = if frame < 3 { 8i32 } else { 15i32 };
        let span = (2 * amp + 1) as u32;
        for _ in 0..frame_samples {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let delta = (state % span) as i32 - amp;
            y4m.push((128 + delta).clamp(0, 255) as u8);
        }
    }
    let input = temp_input("y4m", &y4m);
    let ivf_fg = temp_output("ivf");
    let ivf_dn = temp_output("ivf");
    let ivf_upd = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_fg_s, ivf_dn_s, ivf_upd_s, raw_s) = (
        input.to_str().unwrap(),
        ivf_fg.to_str().unwrap(),
        ivf_dn.to_str().unwrap(),
        ivf_upd.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let enc_fg = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_fg_s,
        "--preset",
        "8",
        "--crf",
        "32",
        "--film-grain",
    ]);
    assert!(enc_fg.status.success(), "{enc_fg:?}");
    let enc_dn = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_dn_s,
        "--preset",
        "8",
        "--crf",
        "32",
        "--denoise-noise-level",
        "20",
    ]);
    assert!(enc_dn.status.success(), "{enc_dn:?}");
    assert!(
        std::fs::metadata(&ivf_dn).unwrap().len() < std::fs::metadata(&ivf_fg).unwrap().len(),
        "denoised IVF should be smaller than non-denoised --film-grain"
    );
    let validate = splot(&["validate", "--strict", ivf_dn_s]);
    assert!(validate.status.success(), "{validate:?}");
    let inspect = splot(&["inspect", "--json", ivf_dn_s]);
    assert!(inspect.status.success(), "{inspect:?}");
    let json = String::from_utf8(inspect.stdout).unwrap();
    assert!(json.contains("\"slot\": 0"), "{json}");
    let decode = splot(&[
        "decode",
        ivf_dn_s,
        "--output",
        raw_s,
        "--output-format",
        "raw",
    ]);
    assert!(decode.status.success(), "{decode:?}");
    assert_eq!(std::fs::read(&raw).unwrap().len(), FRAMES * frame_samples);

    let enc_upd = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_upd_s,
        "--preset",
        "8",
        "--crf",
        "32",
        "--denoise-noise-level",
        "20",
        "--film-grain-update",
        "--film-grain-overlap",
        "--film-grain-block-size",
        "32",
    ]);
    assert!(enc_upd.status.success(), "{enc_upd:?}");
    assert!(splot(&["validate", "--strict", ivf_upd_s]).status.success());

    let bad_level = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_dn_s,
        "--denoise-noise-level",
        "51",
    ]);
    assert!(!bad_level.status.success());
    let bad_lossless = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_dn_s,
        "--denoise-noise-level",
        "20",
        "--lossless",
    ]);
    assert!(!bad_lossless.status.success(), "{bad_lossless:?}");
    let ok_lossless_zero = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_dn_s,
        "--limit",
        "1",
        "--denoise-noise-level",
        "0",
        "--lossless",
    ]);
    assert!(ok_lossless_zero.status.success(), "{ok_lossless_zero:?}");
    let ok_fg_zero = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_dn_s,
        "--limit",
        "1",
        "--preset",
        "8",
        "--film-grain",
        "--denoise-noise-level",
        "0",
    ]);
    assert!(ok_fg_zero.status.success(), "{ok_fg_zero:?}");
    for bad_zero in [
        &[
            "encode",
            input_s,
            "-o",
            ivf_dn_s,
            "--denoise-noise-level",
            "0",
            "--film-grain-overlap",
        ][..],
        &[
            "encode",
            input_s,
            "-o",
            ivf_dn_s,
            "--denoise-noise-level",
            "0",
            "--film-grain-block-size",
            "16",
        ][..],
    ] {
        let bad = splot(bad_zero);
        assert!(!bad.status.success(), "{bad:?}");
    }

    for path in [input, ivf_fg, ivf_dn, ivf_upd, raw] {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn crf_and_bitrate_clips_encode_validate_and_decode_to_the_encoder_stats() {
    round_trip(8, YUV420, &["--crf", "25"]);
    round_trip(10, YUV420, &["--bitrate", "200", "--rc", "cbr"]);
    let small = ["--buffer", "250", "--initial-buffer", "50"];
    round_trip(
        8,
        YUV420,
        &[&["--bitrate", "200", "--rc", "cbr"][..], &small].concat(),
    );
    round_trip(8, YUV420, &["--bitrate", "200", "--two-pass"]);
    round_trip(
        8,
        YUV420,
        &["--crf", "20", "--max-bitrate", "100", "--buffer", "500"],
    );
}

/// Ten frames at presets 6 and 7 code a key frame, two mini-GOPs of 4 with
/// waves of leaf frames, and a short one; one tile and two tiles (preset 7
/// codes 64x64 superblocks) give the same IVF on one thread and on more
/// threads than tiles or leaf frames per wave.
#[test]
fn encode_420_output_is_byte_identical_across_thread_counts() {
    byte_identical_across_thread_counts(YUV420);
}

#[test]
fn encode_422_output_is_byte_identical_across_thread_counts() {
    byte_identical_across_thread_counts(YUV422);
}

#[test]
fn encode_444_output_is_byte_identical_across_thread_counts() {
    byte_identical_across_thread_counts(YUV444);
}

fn byte_identical_across_thread_counts(subsampling: (usize, usize)) {
    let (y4m, _) = synthetic_y4m(8, subsampling, 10);
    let input = temp_input("y4m", &y4m);
    let input_s = input.to_str().unwrap();
    for (tiles, preset) in [("1x1", "6"), ("2x1", "7")] {
        let mut streams = Vec::new();
        for threads in ["1", "3"] {
            let ivf = temp_output("ivf");
            let ivf_s = ivf.to_str().unwrap();
            let encode = splot(&[
                "encode",
                input_s,
                "-o",
                ivf_s,
                "--keyint",
                "16",
                "--preset",
                preset,
                "--qp",
                "90",
                "--tiles",
                tiles,
                "--threads",
                threads,
            ]);
            assert!(encode.status.success(), "{encode:?}");
            streams.push((threads, std::fs::read(&ivf).unwrap()));
            let _ = std::fs::remove_file(ivf);
        }
        for (threads, bytes) in &streams[1..] {
            assert!(
                *bytes == streams[0].1,
                "{subsampling:?} --tiles {tiles} --threads {threads} changed the IVF"
            );
        }
    }
    let _ = std::fs::remove_file(input);
}

#[test]
fn two_tile_clip_encodes_validates_and_decodes_to_the_encoder_stats() {
    round_trip(
        8,
        YUV420,
        &[
            "--qp",
            "90",
            "--preset",
            "10",
            "--tiles",
            "2x1",
            "--threads",
            "2",
        ],
    );
}

/// `--tile-groups 2` codes each frame of a 2-tile clip in two tile group
/// OBUs that validate with `--strict`; `--tile-groups 0` is a usage error.
#[test]
fn tile_group_clips_validate_and_decode() {
    round_trip(
        8,
        YUV420,
        &[
            "--qp",
            "90",
            "--preset",
            "10",
            "--tiles",
            "2x1",
            "--tile-groups",
            "2",
        ],
    );
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let (input_s, ivf_s) = (input.to_str().unwrap(), ivf.to_str().unwrap());
    let bad = splot(&["encode", input_s, "-o", ivf_s, "--tile-groups", "0"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let _ = std::fs::remove_file(input);
}

/// `--tile-widths 1` codes a non-uniform 2-tile layout in 2 tile groups
/// that validates with `--strict` and decodes; with `--tiles 2x1` it is
/// refused.
#[test]
fn explicit_tile_clips_validate_and_decode() {
    round_trip(
        8,
        YUV420,
        &[
            "--qp",
            "90",
            "--preset",
            "10",
            "--tile-widths",
            "1",
            "--tile-groups",
            "2",
        ],
    );
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let (input_s, ivf_s) = (input.to_str().unwrap(), ivf.to_str().unwrap());
    let args = ["encode", input_s, "-o", ivf_s, "--tiles", "2x1"];
    let bad = splot(&[&args[..], &["--tile-widths", "1"]].concat());
    assert!(!bad.status.success(), "{bad:?}");
    let _ = std::fs::remove_file(input);
}

/// The content flags and the Y4M `A` tag reach the stream: every key frame
/// has a content interpretation OBU and the two HDR metadata OBUs, and the
/// clip still validates and decodes. `splot inspect` may name a metadata
/// type more than once per OBU.
#[test]
fn content_flags_write_a_content_interpretation_obu() {
    let content = [
        ["--color-primaries", "9"],
        ["--transfer-characteristics", "16"],
        ["--matrix-coefficients", "9"],
        ["--color-range", "full"],
        ["--chroma-sample-position", "left"],
        ["--sar", "4:3"],
        [
            "--mastering-display",
            "G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,1)",
        ],
        ["--content-light", "1000,400"],
    ];
    let mut flags = vec!["--qp", "90", "--timing-info"];
    flags.extend(content.as_flattened());
    round_trip(8, YUV420, &flags);

    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
    args.extend([ivf.to_str().unwrap(), "--keyint", "4"]);
    args.extend(flags);
    assert!(splot(&args).status.success());
    let inspect = splot(&["inspect", "--json", ivf.to_str().unwrap()]);
    assert!(inspect.status.success(), "{inspect:?}");
    let json = String::from_utf8(inspect.stdout).unwrap();
    let described = json.matches("\"color_description_present\": true").count();
    assert_eq!(described, FRAMES.div_ceil(4), "{json}");
    for field in ["chroma_sample_position", "aspect_ratio_info", "timing_info"] {
        let present = format!("\"{field}_present\": true");
        assert_eq!(json.matches(&present).count(), described, "{field}");
    }
    for name in ["METADATA_TYPE_HDR_MDCV", "METADATA_TYPE_HDR_CLL"] {
        let named = json.matches(name).count();
        assert!(named > 0 && named % described == 0, "{name}: {named}");
    }

    for bad in [
        ["--sar", "4:0"],
        ["--mastering-display", "G(1,2)B(3,4)R(5,6)WP(7,8)"],
        ["--content-light", "1000"],
    ] {
        let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
        args.push(ivf.to_str().unwrap());
        args.extend(bad);
        assert!(!splot(&args).status.success(), "{bad:?}");
    }
    for path in [input, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--lossless` decodes to the source samples at presets 0, 6 and 10 without
/// `--preset-set`, and in 4:4:4 at 10 bits.
#[test]
fn lossless_clips_decode_to_the_source_samples() {
    for preset in ["0", "6", "10"] {
        round_trip(8, YUV420, &["--lossless", "--preset", preset]);
    }
    round_trip(10, YUV444, &["--lossless", "--preset", "6"]);
}

/// `--icc`, `--itut-t35` and `--user-data-unregistered` put one metadata OBU
/// of each file in front of every key frame, the stream does not depend on
/// the thread count, and a file that its syntax cannot carry is refused.
#[test]
fn metadata_files_write_metadata_obus() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let icc = temp_input("icc", &[0x49; 130]);
    let t35 = temp_input("t35", &[0xFF, 0x01, 0x00, 0x3C]);
    let user = temp_input("uuid", b"0123456789abcdefuser data");
    let files = [
        ["--icc", icc.to_str().unwrap()],
        ["--itut-t35", t35.to_str().unwrap()],
        ["--user-data-unregistered", user.to_str().unwrap()],
    ];
    let encode = |threads: &str, extra: &[&str]| {
        let ivf = temp_output("ivf");
        let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
        args.extend([ivf.to_str().unwrap(), "--keyint", "4", "--threads", threads]);
        args.extend(extra);
        let status = splot(&args).status.success();
        let bytes = std::fs::read(&ivf).unwrap_or_default();
        let _ = std::fs::remove_file(&ivf);
        (status, bytes)
    };
    let (ok, stream) = encode("1", files.as_flattened());
    assert!(ok);
    assert_eq!(encode("8", files.as_flattened()), (true, stream.clone()));
    let ivf = temp_output("ivf");
    std::fs::write(&ivf, &stream).unwrap();
    for args in [vec!["inspect", "--json"], vec!["validate", "--strict"]] {
        let mut args = args;
        args.push(ivf.to_str().unwrap());
        let output = splot(&args);
        assert!(output.status.success(), "{output:?}");
        if args[0] == "inspect" {
            let json = String::from_utf8(output.stdout).unwrap();
            for name in [
                "METADATA_TYPE_ICC_PROFILE",
                "METADATA_TYPE_ITUT_T35",
                "METADATA_TYPE_USER_DATA_UNREGISTERED",
            ] {
                let named = json.matches(name).count();
                assert!(
                    named > 0 && named % FRAMES.div_ceil(4) == 0,
                    "{name}: {named}"
                );
            }
        }
    }

    let bad_icc = temp_input("icc", &[0x49; 127]);
    let bad_t35 = temp_input("t35", &[0xFF]);
    let bad_user = temp_input("uuid", &[0; 15]);
    for bad in [
        ["--icc", bad_icc.to_str().unwrap()],
        ["--itut-t35", bad_t35.to_str().unwrap()],
        ["--user-data-unregistered", bad_user.to_str().unwrap()],
        ["--icc", "/nonexistent/splot.icc"],
    ] {
        assert!(!encode("1", &bad).0, "{bad:?}");
    }
    for path in [input, icc, t35, user, bad_icc, bad_t35, bad_user, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--timecode`, `--temporal-point-info`, `--scan-type-info` and
/// `--banding-hints` put one metadata OBU of each kind in front of every
/// output frame, `splot validate --strict` accepts the stream, and a
/// stream without timing info or a bad banding hints file is refused.
#[test]
fn frame_metadata_flags_write_metadata_obus() {
    let (y4m, _) = synthetic_y4m(8, YUV420, FRAMES);
    let input = temp_input("y4m", &y4m);
    let banding = temp_input("banding", &[0xA8, 0xA6]);
    let bad_banding = temp_input("banding", &[0xA8]);
    let ivf = temp_output("ivf");
    let encode = |extra: &[&str]| {
        let mut args = vec!["encode", input.to_str().unwrap(), "-o"];
        args.extend([ivf.to_str().unwrap(), "--keyint", "4"]);
        args.extend(extra);
        splot(&args).status.success()
    };
    let flags = [
        "--timing-info",
        "--timecode",
        "--temporal-point-info",
        "--scan-type-info",
        "--frame-hash",
        "per-plane",
        "--banding-hints",
        banding.to_str().unwrap(),
    ];
    assert!(encode(&flags));
    for args in [vec!["inspect", "--json"], vec!["validate", "--strict"]] {
        let mut args = args;
        args.push(ivf.to_str().unwrap());
        let output = splot(&args);
        assert!(output.status.success(), "{output:?}");
        if args[0] == "inspect" {
            let json = String::from_utf8(output.stdout).unwrap();
            for name in [
                "METADATA_TYPE_TIMECODE",
                "METADATA_TYPE_TEMPORAL_POINT_INFO",
                "METADATA_TYPE_SCAN_TYPE",
                "METADATA_TYPE_BANDING_HINTS",
                "METADATA_TYPE_DECODED_FRAME_HASH",
            ] {
                let named = json.matches(name).count();
                assert!(named >= FRAMES && named % FRAMES == 0, "{name}: {named}");
            }
        }
    }
    assert!(!encode(&flags[1..]));
    assert!(!encode(&["--banding-hints", bad_banding.to_str().unwrap()]));
    for path in [input, banding, bad_banding, ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--preset-set layer_records=1` and `layer_records=2` pass `validate --strict`
/// (including with temporal layers, `--multi-frame-header`, and `--decoder-model`),
/// `decode --operating-point local:0:0:N` selects layers `0..=N`, and `--still`
/// refuses `layer_records > 0`.
#[test]
fn layer_records_streams_validate_strict_and_select_operating_points() {
    let frames = 18;
    let (y4m, _) = synthetic_y4m(8, YUV420, frames);
    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );
    let frame_bytes = 72 * 24 + 2 * 36 * 12;

    for extra in [
        &["--preset-set", "layer_records=1", "--keyint", "8"][..],
        &[
            "--preset-set",
            "layer_records=2",
            "--multi-frame-header",
            "--keyint",
            "8",
        ][..],
        &[
            "--preset-set",
            "layer_records=2",
            "--decoder-model",
            "--timing-info",
            "--rc",
            "cbr",
            "--bitrate",
            "500",
            "--level",
            "4.0",
            "--tier",
            "high",
            "--keyint",
            "8",
        ][..],
    ] {
        let mut args = vec!["encode", input_s, "-o", ivf_s];
        args.extend_from_slice(extra);
        let enc = splot(&args);
        assert!(enc.status.success(), "{extra:?}: {enc:?}");
        let val = splot(&["validate", "--strict", ivf_s]);
        assert!(val.status.success(), "{extra:?}: {val:?}");
    }

    let enc = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--keyint",
        "12",
        "--preset-set",
        "layer_records=2",
        "--preset-set",
        "max_tlayer_id=2",
        "--preset-set",
        "implicit_output=true",
    ]);
    assert!(enc.status.success(), "{enc:?}");
    let val = splot(&["validate", "--strict", ivf_s]);
    assert!(val.status.success(), "{val:?}");

    let raw_ref = temp_output("yuv");
    let raw_ref_s = raw_ref.to_str().unwrap();
    let full = splot(&[
        "decode",
        ivf_s,
        "--output",
        raw_ref_s,
        "--output-format",
        "raw",
    ]);
    assert!(full.status.success(), "default decode: {full:?}");
    let full_bytes = std::fs::read(&raw_ref).unwrap();
    assert_eq!(full_bytes.len(), frames * frame_bytes);

    let mut sizes = Vec::new();
    for n in 0..=2u8 {
        let op = format!("local:0:0:{n}");
        let dec = splot(&[
            "decode",
            ivf_s,
            "--operating-point",
            &op,
            "--output",
            raw_s,
            "--output-format",
            "raw",
        ]);
        assert!(dec.status.success(), "{op}: {dec:?}");
        let op_bytes = std::fs::read(&raw).unwrap();
        assert_eq!(op_bytes.len() % frame_bytes, 0, "{op}: partial frame");

        let layer = n.to_string();
        let ref_dec = splot(&[
            "decode",
            ivf_s,
            "--temporal-layer",
            &layer,
            "--output",
            raw_ref_s,
            "--output-format",
            "raw",
        ]);
        assert!(
            ref_dec.status.success(),
            "--temporal-layer {n}: {ref_dec:?}"
        );
        let ref_bytes = std::fs::read(&raw_ref).unwrap();
        assert_eq!(
            op_bytes, ref_bytes,
            "{op} decoded bytes differ from --temporal-layer {n}"
        );
        if n == 2 {
            assert_eq!(op_bytes, full_bytes, "{op} differs from full decode");
        }
        sizes.push(op_bytes.len() / frame_bytes);
    }
    assert!(
        sizes[0] > 0 && sizes[0] < sizes[1] && sizes[1] < sizes[2],
        "{sizes:?}"
    );
    assert_eq!(sizes[2], frames);

    let still = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--still",
        "--preset-set",
        "layer_records=1",
    ]);
    assert_eq!(still.status.code(), Some(2), "{still:?}");

    for path in [input, ivf, raw, raw_ref] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--embedded-layers 2` emits a strict-conformant two-layer Annex B stream
/// whose `--embedded-layer 0` decode matches base-layer output, whose
/// `--embedded-layer all` decode outputs both layers per TU, and whose
/// incompatible CLI flags fail with exit code 2.
#[test]
fn embedded_layers_streams_validate_strict_and_select_layers() {
    let frames = 6;
    let (y4m, _) = synthetic_y4m(8, YUV420, frames);
    let input = temp_input("y4m", &y4m);
    let obu = temp_output("obu");
    let raw_ml0 = temp_output("yuv");
    let raw_ml1 = temp_output("yuv");
    let raw_all = temp_output("yuv");
    let (input_s, obu_s, raw_ml0_s, raw_ml1_s, raw_all_s) = (
        input.to_str().unwrap(),
        obu.to_str().unwrap(),
        raw_ml0.to_str().unwrap(),
        raw_ml1.to_str().unwrap(),
        raw_all.to_str().unwrap(),
    );

    let enc = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--keyint",
        "4",
        "--embedded-layers",
        "2",
        "--preset-set",
        "layer_records=2",
        "--frame-hash",
        "frame",
    ]);
    assert!(enc.status.success(), "{enc:?}");

    let val = splot(&["validate", "--strict", obu_s]);
    assert!(val.status.success(), "{val:?}");

    let frame_bytes: usize = plane_sizes(YUV420).into_iter().map(|(w, h)| w * h).sum();
    let dec_ml0 = splot(&[
        "decode",
        obu_s,
        "--embedded-layer",
        "0",
        "--output",
        raw_ml0_s,
        "--output-format",
        "raw",
    ]);
    assert!(dec_ml0.status.success(), "{dec_ml0:?}");
    let ml0_bytes = std::fs::read(&raw_ml0).unwrap();
    assert_eq!(ml0_bytes.len(), frames * frame_bytes);

    let dec_ml1 = splot(&[
        "decode",
        obu_s,
        "--embedded-layer",
        "1",
        "--output",
        raw_ml1_s,
        "--output-format",
        "raw",
    ]);
    assert!(dec_ml1.status.success(), "{dec_ml1:?}");
    let ml1_bytes = std::fs::read(&raw_ml1).unwrap();
    assert_eq!(ml1_bytes.len(), frames * frame_bytes);
    assert_ne!(ml1_bytes, ml0_bytes, "ML1 output must differ from ML0");

    let dec_all = splot(&[
        "decode",
        obu_s,
        "--embedded-layer",
        "all",
        "--output",
        raw_all_s,
        "--output-format",
        "raw",
    ]);
    assert!(dec_all.status.success(), "{dec_all:?}");
    let all_bytes = std::fs::read(&raw_all).unwrap();
    assert_eq!(all_bytes.len(), frames * 2 * frame_bytes);
    for (tu, pair) in all_bytes.chunks_exact(frame_bytes * 2).enumerate() {
        assert_eq!(
            &pair[..frame_bytes],
            &ml0_bytes[tu * frame_bytes..(tu + 1) * frame_bytes],
            "TU {tu} ML0 frame in --embedded-layer all must match --embedded-layer 0"
        );
        assert_eq!(
            &pair[frame_bytes..],
            &ml1_bytes[tu * frame_bytes..(tu + 1) * frame_bytes],
            "TU {tu} ML1 frame in --embedded-layer all must match --embedded-layer 1"
        );
    }

    for bad in [
        &[
            "encode",
            input_s,
            "-o",
            obu_s,
            "--embedded-layers",
            "2",
            "--still",
        ][..],
        &[
            "encode",
            input_s,
            "-o",
            obu_s,
            "--embedded-layers",
            "2",
            "--profile",
            "0",
        ][..],
    ] {
        let out = splot(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
    }

    for path in [input, obu, raw_ml0, raw_ml1, raw_all] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--extended-layer N` emits a strict-conformant stream whose OBUs carry
/// `obu_xlayer_id = N`, decodes under `--extended-layer N` (both IVF and
/// Annex B), and refuses invalid flag combinations with exit code 2.
#[test]
fn extended_layer_streams_validate_strict_and_decode_selected_layer() {
    let frames = 6;
    let (y4m, _) = synthetic_y4m(8, YUV420, frames);
    let input = temp_input("y4m", &y4m);
    let obu = temp_output("obu");
    let ivf = temp_output("ivf");
    let raw_obu = temp_output("yuv");
    let raw_ivf = temp_output("yuv");
    let (input_s, obu_s, ivf_s, raw_obu_s, raw_ivf_s) = (
        input.to_str().unwrap(),
        obu.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw_obu.to_str().unwrap(),
        raw_ivf.to_str().unwrap(),
    );

    let enc_obu = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--keyint",
        "3",
        "--extended-layer",
        "3",
        "--preset-set",
        "layer_records=2",
    ]);
    assert!(enc_obu.status.success(), "{enc_obu:?}");
    let val_obu = splot(&["validate", "--strict", obu_s]);
    assert!(val_obu.status.success(), "{val_obu:?}");

    let inspect_obu = splot(&["inspect", "--json", obu_s]);
    assert!(inspect_obu.status.success(), "{inspect_obu:?}");
    let json = String::from_utf8(inspect_obu.stdout).unwrap();
    assert!(json.contains("\"extended_layer_id\": 3"), "{json}");
    assert!(json.contains("\"extended_layer_id\": 31"), "{json}");

    let frame_bytes: usize = plane_sizes(YUV420).into_iter().map(|(w, h)| w * h).sum();
    let dec_obu = splot(&[
        "decode",
        obu_s,
        "--extended-layer",
        "3",
        "--output",
        raw_obu_s,
        "--output-format",
        "raw",
    ]);
    assert!(dec_obu.status.success(), "{dec_obu:?}");
    let obu_pixels = std::fs::read(&raw_obu).unwrap();
    assert_eq!(obu_pixels.len(), frames * frame_bytes);

    let missing = splot(&[
        "decode",
        obu_s,
        "--extended-layer",
        "0",
        "--output",
        raw_ivf_s,
        "--output-format",
        "raw",
    ]);
    assert!(!missing.status.success(), "xlayer 0 must be absent");

    let enc_ivf = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--keyint",
        "3",
        "--extended-layer",
        "3",
        "--preset-set",
        "layer_records=2",
    ]);
    assert!(enc_ivf.status.success(), "{enc_ivf:?}");
    let val_ivf = splot(&["validate", "--strict", ivf_s]);
    assert!(val_ivf.status.success(), "{val_ivf:?}");
    let dec_ivf = splot(&[
        "decode",
        ivf_s,
        "--extended-layer",
        "3",
        "--output",
        raw_ivf_s,
        "--output-format",
        "raw",
    ]);
    assert!(dec_ivf.status.success(), "{dec_ivf:?}");
    assert_eq!(std::fs::read(&raw_ivf).unwrap(), obu_pixels);

    let enc_ml = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--keyint",
        "3",
        "--extended-layer",
        "7",
        "--embedded-layers",
        "2",
        "--preset-set",
        "layer_records=2",
    ]);
    assert!(enc_ml.status.success(), "{enc_ml:?}");
    let val_ml = splot(&["validate", "--strict", obu_s]);
    assert!(val_ml.status.success(), "{val_ml:?}");

    let enc_pad = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--keyint",
        "3",
        "--extended-layer",
        "5",
        "--bitrate",
        "500",
        "--rc",
        "cbr",
        "--cbr-padding",
    ]);
    assert!(enc_pad.status.success(), "{enc_pad:?}");
    let val_pad = splot(&["validate", "--strict", obu_s]);
    assert!(val_pad.status.success(), "{val_pad:?}");

    for bad in [
        &["encode", input_s, "-o", obu_s, "--extended-layer", "31"][..],
        &[
            "encode",
            input_s,
            "-o",
            obu_s,
            "--extended-layer",
            "3",
            "--still",
        ][..],
        &[
            "encode",
            input_s,
            "-o",
            obu_s,
            "--extended-layer",
            "3",
            "--atlas",
        ][..],
        &["encode", input_s, "-o", obu_s, "--atlas", "--still"][..],
    ] {
        let out = splot(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
    }

    for path in [input, obu, ivf, raw_obu, raw_ivf] {
        let _ = std::fs::remove_file(path);
    }
}

/// `--atlas` emits a global single-mode `OBU_ATLAS_SEGMENT` in each key TU,
/// passes `splot validate --strict`, appears in `splot inspect --json`, and
/// decodes cleanly.
#[test]
fn single_atlas_streams_validate_strict_inspect_and_decode() {
    let frames = 6;
    let (y4m, _) = synthetic_y4m(8, YUV420, frames);
    let input = temp_input("y4m", &y4m);
    let obu = temp_output("obu");
    let raw = temp_output("yuv");
    let (input_s, obu_s, raw_s) = (
        input.to_str().unwrap(),
        obu.to_str().unwrap(),
        raw.to_str().unwrap(),
    );

    let enc = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--keyint",
        "3",
        "--atlas",
        "--preset-set",
        "layer_records=2",
    ]);
    assert!(enc.status.success(), "{enc:?}");

    let val = splot(&["validate", "--strict", obu_s]);
    assert!(val.status.success(), "{val:?}");

    let inspect = splot(&["inspect", "--json", obu_s]);
    assert!(inspect.status.success(), "{inspect:?}");
    let json = String::from_utf8(inspect.stdout).unwrap();
    assert_eq!(
        json.matches("\"syntax\": \"atlas_segment_info_obu\"")
            .count(),
        2,
        "{json}"
    );
    assert!(json.contains("\"mode\": 2"), "{json}");

    let dec = splot(&["decode", obu_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(dec.status.success(), "{dec:?}");
    let frame_bytes: usize = plane_sizes(YUV420).into_iter().map(|(w, h)| w * h).sum();
    assert_eq!(std::fs::read(&raw).unwrap().len(), frames * frame_bytes);

    for path in [input, obu, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// Explicit-output temporal layers (`implicit_output=false`) with `keyint=300`
/// and `layer_records=2` validate cleanly under `--strict` on both the full
/// stream and every Annex F sub-bitstream, and decode each local operating
/// point identically to `--temporal-layer`.
#[test]
fn explicit_output_temporal_layers_validate_strict_and_select_operating_points() {
    let frames = 18usize;
    let (y4m, _) = synthetic_y4m(8, YUV420, frames);
    let input = temp_input("y4m", &y4m);
    let obu = temp_output("obu");
    let sub_obu = temp_output("obu");
    let raw = temp_output("yuv");
    let raw_ref = temp_output("yuv");
    let [input_s, obu_s, sub_s, raw_s, raw_ref_s] =
        [&input, &obu, &sub_obu, &raw, &raw_ref].map(|p| p.to_str().unwrap());

    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--qp",
        "90",
        "--keyint",
        "300",
        "--preset-set",
        "max_tlayer_id=2",
        "--preset-set",
        "implicit_output=false",
        "--preset-set",
        "layer_records=2",
    ]);
    assert!(encode.status.success(), "{encode:?}");

    let validate = splot(&["validate", "--strict", obu_s]);
    assert!(validate.status.success(), "strict validate: {validate:?}");

    let bytes = std::fs::read(&obu).unwrap();
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&bytes);
    assert!(parsed.error.is_none());
    let mut tus: Vec<Vec<_>> = Vec::new();
    for item in &parsed.obus {
        if item.header.obu_type == splot_core::types::ObuType::TemporalDelimiter {
            tus.push(Vec::new());
        }
        tus.last_mut().unwrap().push(item);
    }
    let codes_frame =
        |t: splot_core::types::ObuType| t.is_tile_group() || t.is_tip_frame() || t.is_sef();

    let frame_bytes: usize = plane_sizes(YUV420).iter().map(|(w, h)| w * h).sum();
    let mut sizes = Vec::new();
    for n in 0u8..=2 {
        let mut w = splot_core::write::BitWriter::new();
        for tu in &tus {
            let kept: Vec<_> = tu
                .iter()
                .copied()
                .filter(|o| o.header.temporal_layer_id.get() <= n)
                .collect();
            if kept.iter().any(|o| codes_frame(o.header.obu_type)) {
                for o in kept {
                    splot_core::write::write_annexb_obu(&mut w, &o.header, o.payload).unwrap();
                }
            }
        }
        std::fs::write(&sub_obu, w.into_bytes()).unwrap();
        let val_sub = splot(&["validate", "--strict", sub_s]);
        assert!(
            val_sub.status.success(),
            "strict validate sub {n}: {val_sub:?}"
        );

        let op = format!("local:0:0:{n}");
        let dec = splot(&[
            "decode",
            obu_s,
            "--operating-point",
            &op,
            "--output",
            raw_s,
            "--output-format",
            "raw",
        ]);
        assert!(dec.status.success(), "{op}: {dec:?}");
        let op_bytes = std::fs::read(&raw).unwrap();

        let sub_dec = splot(&[
            "decode",
            sub_s,
            "--output",
            raw_ref_s,
            "--output-format",
            "raw",
        ]);
        assert!(sub_dec.status.success(), "sub {n}: {sub_dec:?}");
        let sub_bytes = std::fs::read(&raw_ref).unwrap();
        assert_eq!(op_bytes, sub_bytes, "op {n} vs sub {n}");
        sizes.push(op_bytes.len() / frame_bytes);
    }
    assert!(
        sizes[0] > 0 && sizes[0] < sizes[1] && sizes[1] < sizes[2],
        "{sizes:?}"
    );
    assert_eq!(sizes[2], frames);

    for path in [input, obu, sub_obu, raw, raw_ref] {
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn sequence_change_cli_annexb_validates_strict_and_ivf_refuses_dim_change() {
    let (y4m, _) = synthetic_y4m(8, YUV420, 8);
    let input = temp_input("y4m", &y4m);
    let obu = temp_output("obu");
    let ivf = temp_output("ivf");
    let ivf_same = temp_output("ivf");
    let raw = temp_output("yuv");
    let [input_s, obu_s, ivf_s, ivf_same_s, raw_s] =
        [&input, &obu, &ivf, &ivf_same, &raw].map(|p| p.to_str().unwrap());

    let bad_ivf = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--output-format",
        "ivf",
        "--preset",
        "10",
        "--sequence-change",
        "4:48x24",
    ]);
    assert!(!bad_ivf.status.success(), "{bad_ivf:?}");
    let stderr = String::from_utf8_lossy(&bad_ivf.stderr);
    assert!(stderr.contains("--output-format annexb"), "{stderr}");

    let ok_ivf = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_same_s,
        "--output-format",
        "ivf",
        "--preset",
        "10",
        "--sequence-change",
        "4:72x24",
    ]);
    assert!(ok_ivf.status.success(), "{ok_ivf:?}");
    let val_ivf = splot(&["validate", "--strict", ivf_same_s]);
    assert!(val_ivf.status.success(), "strict validate ivf: {val_ivf:?}");

    let ivf_bytes = std::fs::read(&ivf_same).unwrap();
    let mut cursor = 32usize;
    let mut seq_ids = Vec::new();
    while cursor + 12 <= ivf_bytes.len() {
        let len = u32::from_le_bytes(ivf_bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        let payload = &ivf_bytes[cursor + 12..cursor + 12 + len];
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(payload);
        assert!(parsed.error.is_none());
        for obu in parsed.obus {
            if obu.header.obu_type == splot_core::types::ObuType::SequenceHeader {
                let mut reader = splot_core::bitio::BitReader::new(
                    obu.payload,
                    splot_core::span::ByteOffset::new(0),
                );
                let seq =
                    splot_core::headers::sequence::parse_sequence_header(&mut reader).unwrap();
                seq_ids.push(seq.general.seq_header_id.get());
            }
        }
        cursor += 12 + len;
    }
    assert_eq!(seq_ids, vec![0, 1]);

    let unreached = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--output-format",
        "annexb",
        "--preset",
        "10",
        "--sequence-change",
        "20:48x24",
    ]);
    assert!(!unreached.status.success(), "{unreached:?}");
    assert!(
        String::from_utf8_lossy(&unreached.stderr).contains("was not reached"),
        "{unreached:?}"
    );

    let bad_crop_out = temp_output("obu");
    let _ = std::fs::remove_file(&bad_crop_out);
    let bad_crop = splot(&[
        "encode",
        input_s,
        "-o",
        bad_crop_out.to_str().unwrap(),
        "--output-format",
        "annexb",
        "--preset",
        "10",
        "--crop",
        "0,20,0,0",
        "--sequence-change",
        "4:16x24",
    ]);
    assert!(!bad_crop.status.success(), "{bad_crop:?}");
    assert!(
        !bad_crop_out.exists(),
        "preflight validation must fail before creating output"
    );

    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        obu_s,
        "--output-format",
        "annexb",
        "--preset",
        "10",
        "--sequence-change",
        "4:48x24",
    ]);
    assert!(encode.status.success(), "{encode:?}");

    let validate = splot(&["validate", "--strict", obu_s]);
    assert!(
        validate.status.success(),
        "strict validate annexb: {validate:?}"
    );

    let decode = splot(&["decode", obu_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    let decoded = std::fs::read(&raw).unwrap();
    let expected_len = 4 * (WIDTH * HEIGHT * 3 / 2) + 4 * (48 * 24 * 3 / 2);
    assert_eq!(decoded.len(), expected_len);

    for path in [input, obu, ivf, ivf_same, raw] {
        let _ = std::fs::remove_file(path);
    }
}

/// `splot mux` joins 2-stream (4:2:0 8-bit) and 3-stream (4:4:4 10-bit)
/// multi-key-TU Annex B encodes into a multistream bitstream that passes
/// `splot validate --strict`, decodes each extended layer and global operating
/// point byte-for-byte, and composes pixel-for-pixel with `splot compose`.
#[test]
fn multistream_mux_validates_strict_decodes_and_composes() {
    let frames = 6usize;
    let (y4m_a, _) = synthetic_y4m(8, YUV420, frames);
    let (y4m_b, _) = synthetic_y4m(8, YUV420, frames);
    let (y4m_short, _) = synthetic_y4m(8, YUV420, 3);
    let in_a = temp_input("y4m", &y4m_a);
    let in_b = temp_input("y4m", &y4m_b);
    let in_short = temp_input("y4m", &y4m_short);
    let obu_a = temp_output("obu");
    let obu_b = temp_output("obu");
    let obu_short = temp_output("obu");
    let mux_msdo = temp_output("obu");
    let mux_full = temp_output("obu");
    let mux_atlas_only = temp_output("obu");
    let raw_a = temp_output("yuv");
    let raw_b = temp_output("yuv");
    let raw_x3 = temp_output("yuv");
    let raw_x7 = temp_output("yuv");
    let raw_op1 = temp_output("yuv");
    let raw_op2 = temp_output("yuv");
    let composed = temp_output("yuv");

    let [in_a_s, in_b_s, in_short_s, obu_a_s, obu_b_s, obu_short_s] =
        [&in_a, &in_b, &in_short, &obu_a, &obu_b, &obu_short].map(|p| p.to_str().unwrap());
    let [mux_msdo_s, mux_full_s, mux_atlas_only_s] =
        [&mux_msdo, &mux_full, &mux_atlas_only].map(|p| p.to_str().unwrap());
    let [
        raw_a_s,
        raw_b_s,
        raw_x3_s,
        raw_x7_s,
        raw_op1_s,
        raw_op2_s,
        composed_s,
    ] = [
        &raw_a, &raw_b, &raw_x3, &raw_x7, &raw_op1, &raw_op2, &composed,
    ]
    .map(|p| p.to_str().unwrap());

    for (inp, out, qp) in [
        (in_a_s, obu_a_s, "90"),
        (in_b_s, obu_b_s, "120"),
        (in_short_s, obu_short_s, "100"),
    ] {
        let enc = splot(&[
            "encode",
            inp,
            "-o",
            out,
            "--output-format",
            "annexb",
            "--preset",
            "10",
            "--qp",
            qp,
            "--keyint",
            "3",
        ]);
        assert!(enc.status.success(), "{enc:?}");
    }

    assert!(
        splot(&[
            "decode",
            obu_a_s,
            "--output",
            raw_a_s,
            "--output-format",
            "raw"
        ])
        .status
        .success()
    );
    assert!(
        splot(&[
            "decode",
            obu_b_s,
            "--output",
            raw_b_s,
            "--output-format",
            "raw"
        ])
        .status
        .success()
    );
    let ref_a = std::fs::read(&raw_a).unwrap();
    let ref_b = std::fs::read(&raw_b).unwrap();

    let run_msdo = splot(&["mux", obu_a_s, obu_b_s, "-o", mux_msdo_s]);
    assert!(run_msdo.status.success(), "{run_msdo:?}");
    let val_msdo = splot(&["validate", "--strict", mux_msdo_s]);
    assert!(val_msdo.status.success(), "{val_msdo:?}");

    let run_atlas = splot(&[
        "mux",
        obu_a_s,
        obu_b_s,
        "-o",
        mux_atlas_only_s,
        "--xlayers",
        "0,1",
        "--atlas",
    ]);
    assert!(run_atlas.status.success(), "{run_atlas:?}");
    let val_atlas = splot(&["validate", "--strict", mux_atlas_only_s]);
    assert!(val_atlas.status.success(), "{val_atlas:?}");

    let run_full = splot(&[
        "mux",
        obu_a_s,
        obu_b_s,
        "-o",
        mux_full_s,
        "--xlayers",
        "3,7",
        "--layer-records",
        "2",
        "--atlas",
        "--doh-constraint",
    ]);
    assert!(run_full.status.success(), "{run_full:?}");
    let val_full = splot(&["validate", "--strict", mux_full_s]);
    assert!(val_full.status.success(), "{val_full:?}");

    assert!(
        splot(&[
            "decode",
            mux_full_s,
            "--extended-layer",
            "3",
            "--output",
            raw_x3_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    assert!(
        splot(&[
            "decode",
            mux_full_s,
            "--extended-layer",
            "7",
            "--output",
            raw_x7_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    assert_eq!(std::fs::read(&raw_x3).unwrap(), ref_a);
    assert_eq!(std::fs::read(&raw_x7).unwrap(), ref_b);

    assert!(
        splot(&[
            "decode",
            mux_full_s,
            "--operating-point",
            "global:0:1",
            "--output",
            raw_op1_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    assert!(
        splot(&[
            "decode",
            mux_full_s,
            "--operating-point",
            "global:0:2",
            "--output",
            raw_op2_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    assert_eq!(std::fs::read(&raw_op1).unwrap(), ref_a);
    assert_eq!(std::fs::read(&raw_op2).unwrap(), ref_b);

    for stream_s in [mux_atlas_only_s, mux_full_s] {
        let comp = splot(&["compose", stream_s, "-o", composed_s]);
        assert!(comp.status.success(), "{comp:?}");
        let comp_bytes = std::fs::read(&composed).unwrap();
        let (w, h) = (WIDTH, HEIGHT);
        let cw = w / 2;
        let ch = h / 2;
        let frame_src = w * h + 2 * cw * ch;
        let frame_dst = (2 * w) * h + 2 * (2 * cw) * ch;
        assert_eq!(comp_bytes.len(), frames * frame_dst);
        for f in 0..frames {
            let fa = &ref_a[f * frame_src..(f + 1) * frame_src];
            let fb = &ref_b[f * frame_src..(f + 1) * frame_src];
            let fd = &comp_bytes[f * frame_dst..(f + 1) * frame_dst];
            for row in 0..h {
                assert_eq!(
                    &fd[row * 2 * w..row * 2 * w + w],
                    &fa[row * w..(row + 1) * w]
                );
                assert_eq!(
                    &fd[row * 2 * w + w..(row + 1) * 2 * w],
                    &fb[row * w..(row + 1) * w]
                );
            }
            let dst_u_off = 2 * w * h;
            let src_u_off = w * h;
            for plane in 0..2usize {
                let du = dst_u_off + plane * (2 * cw * ch);
                let su = src_u_off + plane * (cw * ch);
                for row in 0..ch {
                    assert_eq!(
                        &fd[du + row * 2 * cw..du + row * 2 * cw + cw],
                        &fa[su + row * cw..su + (row + 1) * cw]
                    );
                    assert_eq!(
                        &fd[du + row * 2 * cw + cw..du + (row + 1) * 2 * cw],
                        &fb[su + row * cw..su + (row + 1) * cw]
                    );
                }
            }
        }
    }

    let (y4m_10, _) = synthetic_y4m(10, YUV444, frames);
    let in_10 = temp_input("y4m", &y4m_10);
    let obu_10 = temp_output("obu");
    let mux_10 = temp_output("obu");
    let raw_10_ref = temp_output("yuv");
    let raw_10_x5 = temp_output("yuv");
    let [in_10_s, obu_10_s, mux_10_s, raw_10_ref_s, raw_10_x5_s] =
        [&in_10, &obu_10, &mux_10, &raw_10_ref, &raw_10_x5].map(|p| p.to_str().unwrap());
    assert!(
        splot(&[
            "encode",
            in_10_s,
            "-o",
            obu_10_s,
            "--output-format",
            "annexb",
            "--preset",
            "10",
            "--qp",
            "100",
            "--keyint",
            "3",
        ])
        .status
        .success()
    );
    assert!(
        splot(&[
            "decode",
            obu_10_s,
            "--output",
            raw_10_ref_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    let run_3 = splot(&[
        "mux",
        obu_10_s,
        obu_10_s,
        obu_10_s,
        "-o",
        mux_10_s,
        "--xlayers",
        "0,2,5",
        "--layer-records",
        "2",
        "--atlas",
        "--doh-constraint",
    ]);
    assert!(run_3.status.success(), "{run_3:?}");
    let val_3 = splot(&["validate", "--strict", mux_10_s]);
    assert!(val_3.status.success(), "{val_3:?}");
    assert!(
        splot(&[
            "decode",
            mux_10_s,
            "--extended-layer",
            "5",
            "--output",
            raw_10_x5_s,
            "--output-format",
            "raw",
        ])
        .status
        .success()
    );
    assert_eq!(
        std::fs::read(&raw_10_x5).unwrap(),
        std::fs::read(&raw_10_ref).unwrap()
    );

    for bad in [
        &["mux", obu_a_s, "-o", mux_msdo_s][..],
        &["mux", obu_a_s, obu_b_s, "-o", mux_msdo_s, "--xlayers", "0"][..],
        &[
            "mux",
            obu_a_s,
            obu_b_s,
            "-o",
            mux_msdo_s,
            "--xlayers",
            "2,2",
        ][..],
        &["mux", obu_a_s, obu_short_s, "-o", mux_msdo_s][..],
    ] {
        let out = splot(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
    }

    for path in [
        in_a,
        in_b,
        in_short,
        obu_a,
        obu_b,
        obu_short,
        mux_msdo,
        mux_full,
        mux_atlas_only,
        raw_a,
        raw_b,
        raw_x3,
        raw_x7,
        raw_op1,
        raw_op2,
        composed,
        in_10,
        obu_10,
        mux_10,
        raw_10_ref,
        raw_10_x5,
    ] {
        let _ = std::fs::remove_file(path);
    }
}
