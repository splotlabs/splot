// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end encoder oracle: `splot encode` codes a 4:2:0, 4:2:2 or 4:4:4

#![cfg(not(coverage))]
#![expect(clippy::unwrap_used, clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, run_flags, run_flags_ok, splot_ok};

const WIDTH: usize = 72;
const HEIGHT: usize = 24;
const FRAMES: usize = 6;
const YUV420: (usize, usize) = (1, 1);
const YUV422: (usize, usize) = (1, 0);
const YUV444: (usize, usize) = (0, 0);

#[track_caller]
fn enc(inp: &Tmp, out: &Tmp, flags: &str) -> std::process::Output {
    run_flags_ok(&["encode", inp.s(), "-o", out.s()], flags)
}
#[track_caller]
fn enc_val(inp: &Tmp, ext: &str, flags: &str) -> Tmp {
    let out = Tmp::out(ext);
    enc(inp, &out, flags);
    val(&out);
    out
}
#[track_caller]
fn enc_exit2(inp: &Tmp, out: &Tmp, cases: &[&str]) {
    for flags in cases {
        let res = run_flags(&["encode", inp.s(), "-o", out.s()], flags);
        assert_eq!(res.status.code(), Some(2), "{flags}: {res:?}");
    }
}
#[track_caller]
fn assert_encode_error(r: &std::process::Output, message: &str) {
    assert_eq!(r.status.code(), Some(2), "{r:?}");
    assert!(
        String::from_utf8_lossy(&r.stderr).contains(message),
        "{r:?}"
    );
}
#[track_caller]
fn dec_raw(inp: &Tmp, flags: &str) -> Vec<u8> {
    let out = Tmp::out("yuv");
    run_flags_ok(
        &[
            "decode",
            inp.s(),
            "--output",
            out.s(),
            "--output-format",
            "raw",
        ],
        flags,
    );
    out.read()
}
#[track_caller]
fn val(p: &Tmp) {
    splot_ok(&["validate", "--strict", p.s()]);
}
#[track_caller]
fn inspect_json(p: &Tmp) -> String {
    String::from_utf8(splot_ok(&["inspect", "--json", p.s()]).stdout).unwrap()
}
fn y4m8(n: usize) -> Tmp {
    Tmp::input("y4m", &synthetic_y4m(8, YUV420, n).0)
}
fn ivf_frames(bytes: &[u8]) -> Vec<(u64, &[u8])> {
    let (mut at, mut out) = (32, Vec::new());
    while at + 12 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let pts = u64::from_le_bytes(bytes[at + 4..at + 12].try_into().unwrap());
        out.push((pts, &bytes[at + 12..at + 12 + len]));
        at += 12 + len;
    }
    out
}
fn plane_sizes((sx, sy): (usize, usize)) -> [(usize, usize); 3] {
    [
        (WIDTH, HEIGHT),
        (WIDTH >> sx, HEIGHT >> sy),
        (WIDTH >> sx, HEIGHT >> sy),
    ]
}
fn frame_bytes(w: usize, h: usize) -> usize {
    w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
}

fn synthetic_y4m(bits: u32, sub: (usize, usize), count: usize) -> (Vec<u8>, Vec<Vec<u16>>) {
    let layout = ["444", "422", "420"][sub.0 + sub.1];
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
        for (plane, (w, h)) in plane_sizes(sub).into_iter().enumerate() {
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

fn noisy_y4m(header: &[u8], samples_per_frame: usize, mut state: u32, amps: &[i32]) -> Vec<u8> {
    let mut y4m = header.to_vec();
    for &amp in amps {
        y4m.extend_from_slice(b"FRAME\n");
        let span = (2 * amp + 1) as u32;
        for _ in 0..samples_per_frame {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            y4m.push((128 + (state % span) as i32 - amp).clamp(0, 255) as u8);
        }
    }
    y4m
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

fn round_trip(bits: u32, sub: (usize, usize), rc: &str) {
    let (y4m, source) = synthetic_y4m(bits, sub, FRAMES);
    let (inp, ivf) = (Tmp::input("y4m", &y4m), Tmp::out("ivf"));
    let stats =
        String::from_utf8(enc(&inp, &ivf, &format!("--keyint 4 --stats {rc}")).stdout).unwrap();
    let mut reported = [[f64::NAN; 3]; FRAMES];
    for line in stats.lines().skip(1) {
        let f: Vec<&str> = line.split(',').collect();
        reported[f[1].parse::<usize>().unwrap()] =
            core::array::from_fn(|p| f[4 + p].parse().unwrap());
    }
    assert_eq!(stats.lines().count(), FRAMES + 1, "{stats}");
    val(&ivf);
    let bytes = dec_raw(&ivf, "");
    let decoded: Vec<u16> = if bits == 8 {
        bytes.iter().map(|&b| u16::from(b)).collect()
    } else {
        bytes
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect()
    };
    let sizes = plane_sizes(sub);
    let frame_len: usize = sizes.iter().map(|(w, h)| w * h).sum();
    assert_eq!(decoded.len(), FRAMES * frame_len);
    let lossless = rc.split_whitespace().any(|f| f == "--lossless");
    for (idx, (frame, coded)) in source.iter().zip(decoded.chunks(frame_len)).enumerate() {
        let mut start = 0;
        for (plane, (w, h)) in sizes.into_iter().enumerate() {
            let span = start..start + w * h;
            start = span.end;
            let (m, e) = (
                psnr(&frame[span.clone()], &coded[span.clone()], bits),
                reported[idx][plane],
            );
            if lossless {
                assert_eq!(
                    frame[span.clone()],
                    coded[span],
                    "frame {idx} plane {plane}"
                );
            }
            assert!(
                (m.is_infinite() && e.is_infinite()) || (m - e).abs() < 1e-3,
                "frame {idx} plane {plane}: {m} != {e}"
            );
            assert!(m > 15.0, "frame {idx} plane {plane}: psnr {m}");
        }
    }
}

#[test]
fn eight_bit_clip_encodes_validates_and_decodes_to_the_encoder_stats() {
    round_trip(8, YUV420, "--qp 90");
}
#[test]
fn ten_bit_clip_encodes_validates_and_decodes_to_the_encoder_stats() {
    round_trip(10, YUV420, "--qp 90");
}
#[test]
fn chroma_422_and_444_clips_encode_validate_and_decode_to_the_encoder_stats() {
    for bits in [8, 10] {
        round_trip(bits, YUV422, "--qp 90");
        round_trip(bits, YUV444, "--qp 90");
    }
}
#[test]
fn requested_profiles_validate_and_decode() {
    round_trip(8, YUV420, "--qp 90 --profile 2");
    round_trip(10, YUV444, "--qp 90 --profile 31");
    enc_exit2(
        &Tmp::input("y4m", &synthetic_y4m(8, YUV444, 1).0),
        &Tmp::out("ivf"),
        &["--profile 3", "--profile 5", "--profile 32"],
    );
}
#[test]
fn requested_levels_validate_and_decode() {
    round_trip(8, YUV420, "--qp 90 --level auto");
    round_trip(10, YUV444, "--qp 90 --level 4.0 --tier high");
    enc_exit2(
        &y4m8(1),
        &Tmp::out("ivf"),
        &[
            "--level 9.0",
            "--level 3.1 --tier high",
            "--level 2.0 --rc cbr --bitrate 2000",
        ],
    );
}
#[test]
fn encode_writes_the_same_stream_to_standard_output() {
    let (inp, ivf) = (y4m8(2), Tmp::out("ivf"));
    enc(&inp, &ivf, "");
    let piped = splot_ok(&["encode", inp.s(), "-o", "-"]);
    assert!(piped.stdout == ivf.read() && !std::path::Path::new("-").exists());
}
#[test]
fn decoder_model_streams_validate_and_decode() {
    let m = "--rc cbr --bitrate 300 --decoder-model";
    round_trip(8, YUV420, &format!("{m} --level auto"));
    round_trip(10, YUV444, &format!("{m} --level 4.0 --tier high"));
    let bad_max = format!("{m} --level max");
    enc_exit2(
        &y4m8(1),
        &Tmp::out("ivf"),
        &[
            "--qp 90 --level 2.0 --timing-info --decoder-model",
            &bad_max,
        ],
    );
}
#[test]
fn still_pictures_validate_and_decode() {
    for (bits, sub, flags) in [
        (8, YUV420, "--qp 90 --still"),
        (10, YUV444, "--qp 90 --still"),
        (8, YUV420, "--bitrate 200 --two-pass --still --limit 3"),
    ] {
        let input = Tmp::input("y4m", &synthetic_y4m(bits, sub, FRAMES).0);
        let ivf = enc_val(&input, "ivf", flags);
        let samples: usize = plane_sizes(sub).iter().map(|(w, h)| w * h).sum();
        let bytes = samples * if bits == 8 { 1 } else { 2 };
        assert_eq!(dec_raw(&ivf, "").len(), bytes);
    }
}
#[test]
fn implicit_output_clips_decode_in_input_order() {
    let flags = "--qp 90 --preset-set implicit_output=true";
    round_trip(8, YUV420, flags);
    let ivf = Tmp::out("ivf");
    enc(&y4m8(FRAMES), &ivf, &format!("--keyint 4 {flags}"));
    let raw = ivf.read();
    let mut pts: Vec<u64> = ivf_frames(&raw).into_iter().map(|(p, _)| p).collect();
    assert!(!pts.is_sorted(), "{pts:?}");
    pts.sort_unstable();
    assert_eq!(pts, (0..FRAMES as u64).collect::<Vec<_>>());
}
#[test]
fn multi_frame_header_clips_validate_and_decode() {
    round_trip(8, YUV420, "--qp 90 --multi-frame-header");
}
#[test]
fn annexb_output_is_the_ivf_payloads_without_the_container() {
    let (inp, ivf) = (y4m8(FRAMES), Tmp::out("ivf"));
    enc(&inp, &ivf, "--qp 90");
    let obu = enc_val(&inp, "obu", "--qp 90 --output-format annexb");
    let ivf_bytes = ivf.read();
    let payloads: Vec<u8> = ivf_frames(&ivf_bytes)
        .into_iter()
        .flat_map(|(_, b)| b.iter().copied())
        .collect();
    assert!(obu.read() == payloads && dec_raw(&obu, "") == dec_raw(&ivf, ""));
}
/// A host without a backend uses its best one, so each name can run on each host.
#[test]
fn each_simd_backend_writes_the_same_bytes() {
    let header = b"YUV4MPEG2 W136 H136 F30:1 Ip A1:1 C420jpeg\n";
    let mut y4m = noisy_y4m(header, frame_bytes(136, 136), 7, &[9, 40, 20, 60, 9]);
    for frame in y4m[header.len()..].chunks_mut(6 + frame_bytes(136, 136)) {
        frame[6..6 + 136 * 136]
            .chunks_mut(136)
            .for_each(|row| row[..68].fill(90));
    }
    let inp = Tmp::input("y4m", &y4m);
    let encode = |backend, xpsnr_aq| {
        let out = Tmp::out("ivf");
        let flags = format!("--preset 8 --crf 30 --preset-set xpsnr_aq={xpsnr_aq}");
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
            .env("SPLOT_SIMD", backend)
            .args(["encode", inp.s(), "-o", out.s()])
            .args(flags.split(' '))
            .output();
        assert!(run.unwrap().status.success(), "{backend}");
        out.read()
    };
    let auto = encode("auto", 50);
    assert!(auto != encode("auto", 0), "no effect");
    for backend in ["sse2", "avx2", "avx512", "neon"] {
        assert!(encode(backend, 50) == auto, "{backend}");
    }
}
#[test]
fn low_delay_clips_code_every_frame_in_input_order() {
    round_trip(8, YUV420, "--qp 90 --low-delay");
    let inp = y4m8(FRAMES);
    let run = |flags: &str| {
        let ivf = Tmp::out("ivf");
        let out = enc(&inp, &ivf, &format!("--keyint 16 --stats {flags}"));
        (String::from_utf8(out.stdout).unwrap(), ivf.read())
    };
    let (stats, low_delay) = run("--low-delay");
    let pts: Vec<&str> = stats
        .lines()
        .skip(1)
        .map(|l| l.split(',').nth(1).unwrap())
        .collect();
    assert_eq!(pts, ["0", "1", "2", "3", "4", "5"]);
    assert_eq!(run("--preset-set mini_gop_size=1 --preset-set bitrate_mini_gop_size=1 --preset-set lookahead_frames=1").1, low_delay);
    assert_ne!(run("").1, low_delay);
}
#[test]
fn the_default_rate_control_is_crf_20() {
    let inp = y4m8(FRAMES);
    let run = |flags: &str| {
        let ivf = Tmp::out("ivf");
        enc(&inp, &ivf, flags);
        ivf.read()
    };
    let (default, capped) = (run(""), run("--max-bitrate 50 --buffer 500"));
    assert!(default == run("--crf 20") && default != run("--qp 80"));
    assert!(capped == run("--crf 20 --max-bitrate 50 --buffer 500") && capped != default);
}
#[test]
fn resized_clips_code_and_decode_at_the_scaled_size() {
    let inp = y4m8(FRAMES);
    let ivf = enc_val(&inp, "ivf", "--resize-denominator 16");
    assert!(
        ivf.read()[12..16] == [36, 0, 12, 0]
            && dec_raw(&ivf, "").len() == FRAMES * frame_bytes(36, 12)
    );
    enc_exit2(&inp, &ivf, &["--resize-denominator 8"]);
}
#[test]
fn resize_schedule_clips_validate_and_decode_at_scheduled_sizes() {
    let inp = y4m8(5);
    let ivf = enc_val(&inp, "ivf", "--resize-schedule 8,12,16,12,8");
    let expected = frame_bytes(72, 24) * 2 + frame_bytes(48, 16) * 2 + frame_bytes(36, 12);
    assert!(ivf.read()[12..16] == [72, 0, 24, 0] && dec_raw(&ivf, "").len() == expected);
    enc_exit2(
        &inp,
        &ivf,
        &[
            "--resize-schedule 7",
            "--resize-schedule 8,17",
            "--resize-schedule 8,12 --resize-denominator 12",
        ],
    );
}
#[test]
fn cropped_clips_decode_to_the_window() {
    let inp = y4m8(FRAMES);
    let ivf = enc_val(&inp, "ivf", "--crop 2,5,2,4");
    assert!(
        ivf.read()[12..16] == [72, 0, 24, 0]
            && dec_raw(&ivf, "").len() == FRAMES * (65 * 18 + 2 * 33 * 9)
    );
    enc_exit2(
        &inp,
        &ivf,
        &["--crop 40,40,0,0", "--crop 1,2,2,4", "--crop 1,2,3"],
    );
}
#[test]
fn cbr_padding_clips_validate_and_decode() {
    let inp = y4m8(FRAMES);
    let ivf = enc_val(&inp, "ivf", "--bitrate 500 --rc cbr --cbr-padding");
    assert_eq!(dec_raw(&ivf, "").len(), FRAMES * frame_bytes(WIDTH, HEIGHT));
    enc_exit2(&inp, &ivf, &["--cbr-padding"]);
}
#[test]
fn film_grain_modes_validate_and_decode() {
    let inp = Tmp::input(
        "y4m",
        &noisy_y4m(
            b"YUV4MPEG2 W72 H40 F30:1 Ip C444\n",
            3 * 72 * 40,
            0x51a7_29c3,
            &[7; FRAMES],
        ),
    );
    let ivf = enc_val(
        &inp,
        "ivf",
        "--film-grain --film-grain-block-size 32 --film-grain-overlap --matrix-coefficients 0",
    );
    common::assert_contains_all(
        &inspect_json(&ivf),
        &[
            "\"overlap_flag\": true",
            "\"clip_to_restricted_range\": true",
            "\"film_grain_block_size\": true",
        ],
    );
    assert_eq!(dec_raw(&ivf, "").len(), FRAMES * 3 * 72 * 40);
    enc_exit2(
        &inp,
        &ivf,
        &[
            "--film-grain-overlap",
            "--film-grain-block-size 16",
            "--film-grain-block-size 32",
        ],
    );
}
#[test]
fn film_grain_update_validates_and_decodes() {
    let (amps, samples) = ([4, 4, 18, 18, 4, 18], 128 * 96 + 2 * 64 * 48);
    let inp = Tmp::input(
        "y4m",
        &noisy_y4m(
            b"YUV4MPEG2 W128 H96 F30:1 Ip C420jpeg\n",
            samples,
            0x91e1_0da5,
            &amps,
        ),
    );
    let ivf = enc_val(&inp, "ivf", "--preset 8 --film-grain --film-grain-update");
    let json = inspect_json(&ivf);
    assert!(
        json.contains("\"slot\": 0")
            && json.contains("\"slot\": 1")
            && dec_raw(&ivf, "").len() == amps.len() * samples
    );
    enc_val(
        &inp,
        "ivf",
        "--preset 6 --film-grain --film-grain-update --preset-set max_tlayer_id=2 --preset-set implicit_output=true",
    );
    enc_exit2(
        &inp,
        &ivf,
        &[
            "--film-grain-update",
            "--film-grain --film-grain-update --still",
        ],
    );
}
#[test]
fn denoise_noise_level_validates_and_decodes() {
    let samples = 128 * 96 + 2 * 64 * 48;
    let inp = Tmp::input(
        "y4m",
        &noisy_y4m(
            b"YUV4MPEG2 W128 H96 F30:1 Ip C420jpeg\n",
            samples,
            0x4c11_db71,
            &[8, 8, 8, 15, 15, 15],
        ),
    );
    let fg = Tmp::out("ivf");
    enc(&inp, &fg, "--preset 8 --crf 28 --film-grain");
    let dn = enc_val(&inp, "ivf", "--preset 8 --crf 28 --denoise-noise-level 20");
    assert!(std::fs::metadata(&*dn).unwrap().len() < std::fs::metadata(&*fg).unwrap().len());
    assert!(
        inspect_json(&dn).contains("\"slot\": 0") && dec_raw(&dn, "").len() == FRAMES * samples
    );
    enc_val(
        &inp,
        "ivf",
        "--preset 8 --crf 32 --denoise-noise-level 20 --film-grain-update --film-grain-overlap --film-grain-block-size 32",
    );
    enc_exit2(
        &inp,
        &dn,
        &[
            "--denoise-noise-level 51",
            "--denoise-noise-level 20 --lossless",
            "--denoise-noise-level 0 --film-grain-overlap",
            "--denoise-noise-level 0 --film-grain-block-size 16",
        ],
    );
    enc(&inp, &dn, "--limit 1 --denoise-noise-level 0 --lossless");
    enc(
        &inp,
        &dn,
        "--limit 1 --preset 8 --film-grain --denoise-noise-level 0",
    );
}
#[test]
fn crf_and_bitrate_clips_encode_validate_and_decode_to_the_encoder_stats() {
    for (bits, flags) in [
        (8, "--crf 25"),
        (10, "--bitrate 200 --rc cbr"),
        (8, "--bitrate 200 --rc cbr --buffer 250 --initial-buffer 50"),
        (8, "--bitrate 200 --two-pass"),
        (8, "--crf 20 --max-bitrate 100 --buffer 500"),
    ] {
        round_trip(bits, YUV420, flags);
    }
}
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
fn byte_identical_across_thread_counts(sub: (usize, usize)) {
    let inp = Tmp::input("y4m", &synthetic_y4m(8, sub, 10).0);
    for (tiles, preset) in [("1x1", "6"), ("2x1", "7"), ("auto", "8")] {
        let [s1, s3] = ["1", "3"].map(|t| {
            let ivf = Tmp::out("ivf");
            enc(
                &inp,
                &ivf,
                &format!("--keyint 16 --preset {preset} --qp 90 --tiles {tiles} --threads {t}"),
            );
            ivf.read()
        });
        assert_eq!(s3, s1, "{sub:?} --tiles {tiles}");
    }
}
#[test]
fn tile_group_clips_validate_and_decode() {
    round_trip(8, YUV420, "--qp 90 --preset 10 --tiles 2x1 --threads 2");
    round_trip(8, YUV420, "--qp 90 --preset 10 --tiles 2x1 --tile-groups 2");
    enc_exit2(&y4m8(FRAMES), &Tmp::out("ivf"), &["--tile-groups 0"]);
}
#[test]
fn explicit_tile_clips_validate_and_decode() {
    for flags in [
        "--qp 90 --preset 10 --tile-widths 1 --tile-groups 2",
        "--bitrate 200 --preset 7 --two-pass --tile-widths 1,1 --tile-groups 2 --threads 4",
    ] {
        round_trip(8, YUV420, flags);
    }
    let invalid = [
        "--tiles 2x1 --tile-widths 1",
        "--bitrate 200 --preset 7 --tile-widths 3",
        "--bitrate 200 --preset 7 --tile-widths 3 --two-pass",
    ];
    enc_exit2(&y4m8(FRAMES), &Tmp::out("ivf"), &invalid);
}
#[test]
fn content_flags_write_a_content_interpretation_obu() {
    let flags = "--qp 90 --timing-info --color-primaries 9 --transfer-characteristics 16 --matrix-coefficients 9 --color-range full --chroma-sample-position left --sar 4:3 --mastering-display G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,1) --content-light 1000,400";
    round_trip(8, YUV420, flags);
    let (inp, ivf) = (y4m8(FRAMES), Tmp::out("ivf"));
    enc(&inp, &ivf, &format!("--keyint 4 {flags}"));
    let json = inspect_json(&ivf);
    let described = json.matches("\"color_description_present\": true").count();
    assert_eq!(described, FRAMES.div_ceil(4), "{json}");
    for f in ["chroma_sample_position", "aspect_ratio_info", "timing_info"] {
        assert_eq!(
            json.matches(&format!("\"{f}_present\": true")).count(),
            described,
            "{f}"
        );
    }
    for n in ["METADATA_TYPE_HDR_MDCV", "METADATA_TYPE_HDR_CLL"] {
        let c = json.matches(n).count();
        assert!(c > 0 && c % described == 0, "{n}: {c}");
    }
    enc_exit2(
        &inp,
        &ivf,
        &[
            "--sar 4:0",
            "--mastering-display G(1,2)B(3,4)R(5,6)WP(7,8)",
            "--content-light 1000",
        ],
    );
}
#[test]
fn lossless_clips_decode_to_the_source_samples() {
    for p in ["0", "6", "10"] {
        round_trip(8, YUV420, &format!("--lossless --preset {p}"));
    }
    round_trip(10, YUV444, "--lossless --preset 6");
}
#[test]
fn metadata_files_write_metadata_obus() {
    let (inp, icc, t35, user) = (
        y4m8(FRAMES),
        Tmp::input("icc", &[0x49; 130]),
        Tmp::input("t35", &[0xFF, 0x01, 0x00, 0x3C]),
        Tmp::input("uuid", b"0123456789abcdefuser data"),
    );
    let files = [
        "--icc",
        icc.s(),
        "--itut-t35",
        t35.s(),
        "--user-data-unregistered",
        user.s(),
    ];
    let run = |threads: &str, extra: &[&str]| {
        let ivf = Tmp::out("ivf");
        let ok = common::splot(
            &[
                &[
                    "encode",
                    inp.s(),
                    "-o",
                    ivf.s(),
                    "--keyint",
                    "4",
                    "--threads",
                    threads,
                ][..],
                extra,
            ]
            .concat(),
        )
        .status
        .success();
        (ok, std::fs::read(&*ivf).unwrap_or_default())
    };
    let (ok, stream) = run("1", &files);
    assert!(ok && run("8", &files) == (true, stream.clone()));
    let ivf = Tmp::input("ivf", &stream);
    val(&ivf);
    let json = inspect_json(&ivf);
    for n in [
        "METADATA_TYPE_ICC_PROFILE",
        "METADATA_TYPE_ITUT_T35",
        "METADATA_TYPE_USER_DATA_UNREGISTERED",
    ] {
        let c = json.matches(n).count();
        assert!(c > 0 && c % FRAMES.div_ceil(4) == 0, "{n}: {c}");
    }
    let (bi, bt, bu) = (
        Tmp::input("icc", &[0x49; 127]),
        Tmp::input("t35", &[0xFF]),
        Tmp::input("uuid", &[0; 15]),
    );
    for bad in [
        ["--icc", bi.s()],
        ["--itut-t35", bt.s()],
        ["--user-data-unregistered", bu.s()],
        ["--icc", "/nonexistent/splot.icc"],
    ] {
        assert!(!run("1", &bad).0, "{bad:?}");
    }
}
#[test]
fn frame_metadata_flags_write_metadata_obus() {
    let (inp, banding, bad_banding, ivf) = (
        y4m8(FRAMES),
        Tmp::input("banding", &[0xA8, 0xA6]),
        Tmp::input("banding", &[0xA8]),
        Tmp::out("ivf"),
    );
    let run = |extra: &[&str]| {
        common::splot(
            &[
                &["encode", inp.s(), "-o", ivf.s(), "--keyint", "4"][..],
                extra,
            ]
            .concat(),
        )
        .status
        .success()
    };
    let flags = [
        "--timing-info",
        "--timecode",
        "--temporal-point-info",
        "--scan-type-info",
        "--frame-hash",
        "per-plane",
        "--banding-hints",
        banding.s(),
    ];
    assert!(run(&flags));
    val(&ivf);
    let json = inspect_json(&ivf);
    for n in [
        "METADATA_TYPE_TIMECODE",
        "METADATA_TYPE_TEMPORAL_POINT_INFO",
        "METADATA_TYPE_SCAN_TYPE",
        "METADATA_TYPE_BANDING_HINTS",
        "METADATA_TYPE_DECODED_FRAME_HASH",
    ] {
        let c = json.matches(n).count();
        assert!(c >= FRAMES && c % FRAMES == 0, "{n}: {c}");
    }
    assert!(run(&flags[1..]) && !run(&["--banding-hints", bad_banding.s()]));
}
#[test]
fn decode_verify_checks_the_frame_hashes_of_a_stream() {
    let verify = |ivf: &Tmp, flags: &str| {
        let run = run_flags(&["decode", "--verify", ivf.s()], flags);
        let [out, err] = [run.stdout, run.stderr].map(|text| String::from_utf8(text).unwrap());
        (run.status.code(), out, err)
    };
    let inp = y4m8(3);
    let (plain, hashed) = (Tmp::out("ivf"), Tmp::out("ivf"));
    enc(&inp, &plain, "");
    enc(&inp, &hashed, "--frame-hash per-plane");
    for (stream, frames) in [
        (&plain, "0 of 3 output frames; 3 not checked (no hash)"),
        (&hashed, "3 of 3 output frames"),
    ] {
        let text = format!("verified the hashes of {frames}\n");
        let expected = (Some(0), String::new(), text);
        assert_eq!(verify(stream, "--output-format null"), expected);
    }
    let mut bytes = hashed.read();
    let last = bytes.len() - 2;
    bytes[last] ^= 1;
    let carried = u128::from_be_bytes(bytes[last - 15..=last].try_into().unwrap());
    let (wrong, out) = (Tmp::input("ivf", &bytes), Tmp::out("yuv"));
    val(&wrong);
    splot_ok(&["decode", wrong.s(), "--output-format", "null"]);
    let (code, _, text) = verify(&wrong, &format!("--output-format raw -o {}", out.s()));
    let details = format!(
        "output_index: 2\nplane: V\nhas_grain: false\ncarried_hash: {carried:032x}\ndecoded_hash: {:032x}\n",
        carried ^ 1
    );
    assert!(
        text.starts_with("rule_id: decode/frame-hash-mismatch\n") && text.ends_with(&details),
        "{text}"
    );
    assert!(code == Some(1) && !out.0.exists());
    let json = verify(&wrong, "--output-format null --json").1;
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["carried_hash"], format!("{carried:032x}"));
}
#[test]
fn layer_records_streams_validate_strict_and_select_operating_points() {
    let (frames, inp, fb) = (18, y4m8(18), frame_bytes(WIDTH, HEIGHT));
    for extra in [
        "--preset-set layer_records=1 --keyint 8",
        "--preset-set layer_records=2 --multi-frame-header --keyint 8",
        "--low-delay --multi-frame-header --scan-type-info --preset-set layer_records=2 --preset-set switch_frames=4 --preset-set switch_type=1 --preset-set long_term_id_bits=3",
        "--preset-set layer_records=2 --decoder-model --timing-info --rc cbr --bitrate 500 --level 4.0 --tier high --keyint 8",
    ] {
        enc_val(&inp, "ivf", extra);
    }
    let ivf = enc_val(
        &inp,
        "ivf",
        "--keyint 12 --preset-set layer_records=2 --preset-set max_tlayer_id=2 --preset-set implicit_output=true",
    );
    let full = dec_raw(&ivf, "");
    assert_eq!(full.len(), frames * fb);
    let sizes: Vec<_> = (0..=2u8)
        .map(|n| {
            let op = dec_raw(&ivf, &format!("--operating-point local:0:0:{n}"));
            assert!(op.len().is_multiple_of(fb));
            assert!(op == dec_raw(&ivf, &format!("--temporal-layer {n}")));
            if n == 2 {
                assert_eq!(op, full);
            }
            op.len() / fb
        })
        .collect();
    assert!(
        sizes[0] > 0 && sizes[0] < sizes[1] && sizes[1] < sizes[2] && sizes[2] == frames,
        "{sizes:?}"
    );
    enc_exit2(&inp, &ivf, &["--still --preset-set layer_records=1"]);

    let obu = enc_val(
        &inp,
        "obu",
        "--output-format annexb --qp 90 --keyint 300 --preset-set max_tlayer_id=2 --preset-set implicit_output=false --preset-set layer_records=2",
    );
    let bytes = obu.read();
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&bytes);
    assert!(parsed.error.is_none());
    let mut tus: Vec<Vec<_>> = Vec::new();
    for item in &parsed.obus {
        if item.header.obu_type == splot_core::types::ObuType::TemporalDelimiter {
            tus.push(Vec::new());
        }
        tus.last_mut().unwrap().push(item);
    }
    let sub = Tmp::out("obu");
    let esizes: Vec<_> = (0u8..=2)
        .map(|n| {
            let mut w = splot_core::write::BitWriter::new();
            for tu in &tus {
                let kept: Vec<_> = tu
                    .iter()
                    .copied()
                    .filter(|o| o.header.temporal_layer_id.get() <= n)
                    .collect();
                if kept.iter().any(|o| {
                    let t = o.header.obu_type;
                    t.is_tile_group() || t.is_tip_frame() || t.is_sef()
                }) {
                    for o in kept {
                        splot_core::write::write_annexb_obu(&mut w, &o.header, o.payload).unwrap();
                    }
                }
            }
            std::fs::write(&*sub, w.into_bytes()).unwrap();
            val(&sub);
            let op = dec_raw(&obu, &format!("--operating-point local:0:0:{n}"));
            assert_eq!(op, dec_raw(&sub, ""), "op {n} vs sub {n}");
            op.len() / fb
        })
        .collect();
    assert!(
        esizes[0] > 0 && esizes[0] < esizes[1] && esizes[1] < esizes[2] && esizes[2] == frames,
        "{esizes:?}"
    );
}
#[test]
fn embedded_layers_streams_validate_strict_and_select_layers() {
    let (inp, fb) = (y4m8(FRAMES), frame_bytes(WIDTH, HEIGHT));
    let obu = enc_val(
        &inp,
        "obu",
        "--output-format annexb --keyint 4 --embedded-layers 2 --preset-set layer_records=2 --frame-hash frame",
    );
    let (ml0, ml1, all) = (
        dec_raw(&obu, "--embedded-layer 0"),
        dec_raw(&obu, "--embedded-layer 1"),
        dec_raw(&obu, "--embedded-layer all"),
    );
    assert!(
        ml0.len() == FRAMES * fb
            && ml1.len() == FRAMES * fb
            && all.len() == FRAMES * 2 * fb
            && ml1 != ml0
    );
    for (tu, pair) in all.chunks_exact(fb * 2).enumerate() {
        assert!(
            pair[..fb] == ml0[tu * fb..(tu + 1) * fb] && pair[fb..] == ml1[tu * fb..(tu + 1) * fb]
        );
    }
    enc_exit2(
        &inp,
        &obu,
        &[
            "--embedded-layers 2 --still",
            "--embedded-layers 2 --profile 0",
        ],
    );
}
#[test]
fn extended_layer_streams_validate_strict_and_decode_selected_layer() {
    let inp = y4m8(FRAMES);
    let obu = enc_val(
        &inp,
        "obu",
        "--output-format annexb --keyint 3 --extended-layer 3 --preset-set layer_records=2",
    );
    let json = inspect_json(&obu);
    assert!(
        json.contains("\"extended_layer_id\": 3") && json.contains("\"extended_layer_id\": 31")
    );
    let obu_px = dec_raw(&obu, "--extended-layer 3");
    assert_eq!(obu_px.len(), FRAMES * frame_bytes(WIDTH, HEIGHT));
    assert!(
        !run_flags(
            &["decode", obu.s(), "--output", Tmp::out("yuv").s()],
            "--extended-layer 0 --output-format raw"
        )
        .status
        .success()
    );
    let ivf = enc_val(
        &inp,
        "ivf",
        "--keyint 3 --extended-layer 3 --preset-set layer_records=2",
    );
    assert_eq!(dec_raw(&ivf, "--extended-layer 3"), obu_px);
    for extra in [
        "--output-format annexb --keyint 3 --extended-layer 7 --embedded-layers 2 --preset-set layer_records=2",
        "--output-format annexb --keyint 3 --extended-layer 5 --bitrate 500 --rc cbr --cbr-padding",
    ] {
        enc_val(&inp, "obu", extra);
    }
    enc_exit2(
        &inp,
        &obu,
        &[
            "--extended-layer 31",
            "--extended-layer 3 --still",
            "--extended-layer 3 --atlas",
            "--atlas --still",
        ],
    );
}
#[test]
fn single_atlas_streams_validate_strict_inspect_and_decode() {
    let obu = enc_val(
        &y4m8(FRAMES),
        "obu",
        "--output-format annexb --keyint 3 --atlas --preset-set layer_records=2",
    );
    let json = inspect_json(&obu);
    assert!(
        json.matches("\"syntax\": \"atlas_segment_info_obu\"")
            .count()
            == 2
            && json.contains("\"mode\": 2")
    );
    assert_eq!(dec_raw(&obu, "").len(), FRAMES * frame_bytes(WIDTH, HEIGHT));
}
#[test]
fn encode_failure_preserves_input_and_output() {
    let input = y4m8(3);
    let bytes = input.read();
    let alias = "the input and output are the same file";
    let rejected = |src: &Tmp, dst: &Tmp, flags: &str, message: &str| {
        let r = run_flags(&["encode", src.s(), "-o", dst.s()], flags);
        assert_encode_error(&r, message);
        assert_eq!(dst.read(), bytes);
    };
    let annexb = "--output-format annexb --low-delay --preset 10";
    rejected(&input, &input, "--preset 10", alias);
    rejected(&input, &input, annexb, alias);
    let link = Tmp::out("ivf");
    std::fs::hard_link(&*input, &*link).unwrap();
    let message = if cfg!(windows) {
        "failed to create output file"
    } else {
        alias
    };
    rejected(&input, &link, "--preset 10 --low-delay", message);
    let short = Tmp::input("y4m", &bytes[..bytes.len() - 1]);
    let read = "failed to read Y4M input";
    rejected(&short, &input, "--preset 10 --low-delay", read);
}
#[cfg(unix)]
#[test]
fn encode_follows_output_links() {
    use std::io::Seek;
    let input = y4m8(3);
    let path = Tmp::out("ivf");
    let link = Tmp::out("link");
    let alias = Tmp::out("alias");
    let short = "--preset 10 --limit 1";
    std::os::unix::fs::symlink(path.file_name().unwrap(), &*link).unwrap();
    enc(&input, &link, short);
    assert!(link.is_symlink());
    val(&path);
    std::fs::hard_link(&*path, &*alias).unwrap();
    let first = alias.read();
    enc(&input, &link, "--preset 10");
    assert_ne!(alias.read(), first);
    assert_eq!(alias.read(), path.read());
    val(&alias);
    let redirect = |src: &Tmp, flags: &str| {
        let mut file = std::fs::File::options().write(true).open(&*alias).unwrap();
        file.seek(std::io::SeekFrom::Start(7)).unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
            .args(["encode", src.s(), "-o", "/dev/stdout"])
            .args(flags.split_ascii_whitespace())
            .stdout(file)
            .output()
            .unwrap()
    };
    let saved = alias.read();
    let mut bytes = input.read();
    bytes.pop();
    let r = redirect(&Tmp::input("y4m", &bytes), "--preset 10 --low-delay");
    assert_encode_error(&r, "failed to read Y4M input");
    assert_eq!(alias.read(), saved);
    assert!(redirect(&input, short).status.success());
    assert_eq!(alias.read(), first);
}
#[test]
fn sequence_change_cli_annexb_validates_strict_and_ivf_refuses_dim_change() {
    let inp = y4m8(8);
    let dir = Tmp::dir("encode-sequence-change");
    let output = Tmp(dir.join("out.ivf"));
    std::fs::write(&output, b"original").unwrap();
    let before = common::read_dir_names(&dir);
    let _reader = std::fs::File::open(&output).unwrap();
    for (flags, message) in [
        (
            "--output-format ivf --preset 10 --sequence-change 4:48x24",
            "--output-format annexb",
        ),
        (
            "--output-format annexb --preset 10 --low-delay --sequence-change 20:48x24",
            "was not reached",
        ),
    ] {
        let r = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
            .args(["encode", inp.s(), "-o", output.s()])
            .args(flags.split_ascii_whitespace())
            .envs(["TMPDIR", "TEMP", "TMP"].map(|key| (key, &*dir)))
            .output()
            .unwrap();
        assert_encode_error(&r, message);
        assert_eq!(output.read(), b"original");
        assert_eq!(common::read_dir_names(&dir), before);
    }
    let same = enc_val(
        &inp,
        "ivf",
        "--output-format ivf --preset 10 --sequence-change 4:72x24",
    );
    let mut seq_ids = Vec::new();
    for (_, payload) in ivf_frames(&same.read()) {
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(payload);
        assert!(parsed.error.is_none());
        for o in parsed.obus {
            if o.header.obu_type == splot_core::types::ObuType::SequenceHeader {
                let mut r = splot_core::bitio::BitReader::new(
                    o.payload,
                    splot_core::span::ByteOffset::new(0),
                );
                let seq = splot_core::headers::sequence::parse_sequence_header(&mut r).unwrap();
                seq_ids.push(seq.general.seq_header_id.get());
            }
        }
    }
    assert_eq!(seq_ids, [0, 1]);
    let bad_crop = Tmp::out("obu");
    assert!(!bad_crop.exists());
    let r = run_flags(
        &["encode", inp.s(), "-o", bad_crop.s()],
        "--output-format annexb --preset 10 --crop 0,20,0,0 --sequence-change 4:16x24",
    );
    assert!(!r.status.success() && !bad_crop.exists());
    let obu = enc_val(
        &inp,
        "obu",
        "--output-format annexb --preset 10 --sequence-change 4:48x24",
    );
    assert_eq!(
        dec_raw(&obu, "").len(),
        4 * (frame_bytes(WIDTH, HEIGHT) + frame_bytes(48, 24))
    );
}
#[test]
fn multistream_mux_validates_strict_decodes_and_composes() {
    let (in_a, in_sh) = (y4m8(FRAMES), y4m8(3));
    let [obu_a, obu_b, obu_sh] =
        [(&in_a, "90"), (&in_a, "120"), (&in_sh, "100")].map(|(inp, qp)| {
            let out = Tmp::out("obu");
            enc(
                inp,
                &out,
                &format!("--output-format annexb --preset 10 --qp {qp} --keyint 3"),
            );
            out
        });
    let (ref_a, ref_b) = (dec_raw(&obu_a, ""), dec_raw(&obu_b, ""));
    let [msdo, atlas, full] = [
        "",
        "--xlayers 0,1 --atlas",
        "--xlayers 3,7 --layer-records 2 --atlas --doh-constraint",
    ]
    .map(|flags| {
        let out = Tmp::out("obu");
        run_flags_ok(&["mux", obu_a.s(), obu_b.s(), "-o", out.s()], flags);
        val(&out);
        out
    });
    for (flags, expected) in [
        ("--extended-layer 3", &ref_a),
        ("--extended-layer 7", &ref_b),
        ("--operating-point global:0:1", &ref_a),
        ("--operating-point global:0:2", &ref_b),
    ] {
        assert_eq!(&dec_raw(&full, flags), expected);
    }
    let ((w, h), (cw, ch), comp) = ((WIDTH, HEIGHT), (WIDTH / 2, HEIGHT / 2), Tmp::out("yuv"));
    let (f_src, f_dst) = (w * h + 2 * cw * ch, (2 * w) * h + 2 * (2 * cw) * ch);
    for stream in [&atlas, &full] {
        splot_ok(&["compose", stream.s(), "-o", comp.s()]);
        let bytes = comp.read();
        assert_eq!(bytes.len(), FRAMES * f_dst);
        for f in 0..FRAMES {
            let (fa, fb, fd) = (
                &ref_a[f * f_src..],
                &ref_b[f * f_src..],
                &bytes[f * f_dst..],
            );
            for r in 0..h {
                assert!(
                    fd[r * 2 * w..r * 2 * w + w] == fa[r * w..(r + 1) * w]
                        && fd[r * 2 * w + w..(r + 1) * 2 * w] == fb[r * w..(r + 1) * w]
                );
            }
            for p in 0..2usize {
                let (du, su) = (2 * w * h + p * 2 * cw * ch, w * h + p * cw * ch);
                for r in 0..ch {
                    assert_eq!(
                        fd[du + r * 2 * cw..du + r * 2 * cw + cw],
                        fa[su + r * cw..su + (r + 1) * cw]
                    );
                    assert_eq!(
                        fd[du + r * 2 * cw + cw..du + (r + 1) * 2 * cw],
                        fb[su + r * cw..su + (r + 1) * cw]
                    );
                }
            }
        }
    }
    let obu10 = Tmp::out("obu");
    enc(
        &Tmp::input("y4m", &synthetic_y4m(10, YUV444, FRAMES).0),
        &obu10,
        "--output-format annexb --preset 10 --qp 100 --keyint 3",
    );
    let mux10 = Tmp::out("obu");
    run_flags_ok(
        &["mux", obu10.s(), obu10.s(), obu10.s(), "-o", mux10.s()],
        "--xlayers 0,2,5 --layer-records 2 --atlas --doh-constraint",
    );
    val(&mux10);
    assert_eq!(dec_raw(&mux10, "--extended-layer 5"), dec_raw(&obu10, ""));
    for (base, flags) in [
        (&["mux", obu_a.s(), "-o", msdo.s()][..], ""),
        (
            &["mux", obu_a.s(), obu_b.s(), "-o", msdo.s()],
            "--xlayers 0",
        ),
        (
            &["mux", obu_a.s(), obu_b.s(), "-o", msdo.s()],
            "--xlayers 2,2",
        ),
        (&["mux", obu_a.s(), obu_sh.s(), "-o", msdo.s()], ""),
    ] {
        assert_eq!(
            run_flags(base, flags).status.code(),
            Some(2),
            "{base:?} {flags}"
        );
    }
}
