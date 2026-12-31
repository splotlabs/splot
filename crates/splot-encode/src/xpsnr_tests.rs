// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! XPSNR of synthetic videos against the numbers of an independent tool.

use splot_recon::PixelFormat;

use super::*;
use crate::cli_driver::compare_files;
use crate::config::Config;

/// A video and the XPSNR of Y, U and V of its frames and of the whole video.
struct Case {
    size: (u32, u32),
    chroma: PixelFormat,
    bit_depth: BitDepth,
    frame_rate: (u32, u32),
    frames: &'static [[f64; 3]],
    video: [f64; 3],
}

const NAN: f64 = f64::NAN;

/// Measured with the `xpsnr` filter of FFmpeg 9.1 on the files that
/// [`write_the_videos`] makes, with the source as the first input.
const CASES: [Case; 7] = [
    Case {
        size: (96, 80),
        chroma: PixelFormat::Yuv420,
        bit_depth: BitDepth::Eight,
        frame_rate: (30, 1),
        frames: &[
            [41.3323, 43.1664, 41.7076],
            [32.3228, 34.0017, 32.8325],
            [32.2873, 33.8382, 32.4882],
        ],
        video: [34.4124, 36.0596, 34.7693],
    },
    Case {
        size: (97, 83),
        chroma: PixelFormat::Yuv420,
        bit_depth: BitDepth::Ten,
        frame_rate: (60000, 1001),
        frames: &[
            [41.2632, 43.2690, 41.7370],
            [41.1573, 43.1048, 41.5559],
            [30.3755, 32.1133, 30.7180],
            [30.4386, 32.0819, 30.5310],
        ],
        video: [34.2273, 35.9810, 34.4928],
    },
    Case {
        size: (64, 48),
        chroma: PixelFormat::Yuv444,
        bit_depth: BitDepth::Eight,
        frame_rate: (25, 1),
        frames: &[
            [41.9018, 40.1779, 38.6827],
            [33.7539, 31.7230, 30.2863],
            [33.6623, 31.6639, 30.1068],
        ],
        video: [35.6849, 33.7170, 32.2201],
    },
    Case {
        size: (646, 482),
        chroma: PixelFormat::Monochrome,
        bit_depth: BitDepth::Eight,
        frame_rate: (50, 1),
        frames: &[
            [44.2467, NAN, NAN],
            [44.1259, NAN, NAN],
            [35.2574, NAN, NAN],
        ],
        video: [40.1122, NAN, NAN],
    },
    Case {
        size: (2060, 1154),
        chroma: PixelFormat::Yuv420,
        bit_depth: BitDepth::Eight,
        frame_rate: (60, 1),
        frames: &[
            [46.5286, 46.5575, 46.6091],
            [46.4833, 46.5335, 46.5641],
            [39.2155, 39.3382, 39.2558],
        ],
        video: [43.3491, 43.4331, 43.4080],
    },
    Case {
        size: (2060, 1154),
        chroma: PixelFormat::Yuv420,
        bit_depth: BitDepth::Ten,
        frame_rate: (24, 1),
        frames: &[[46.5856, 46.6172, 46.6562], [39.3703, 39.4655, 39.3926]],
        video: [42.2493, 42.3252, 42.2863],
    },
    Case {
        size: (40, 40),
        chroma: PixelFormat::Yuv420,
        bit_depth: BitDepth::Eight,
        frame_rate: (30, 1),
        frames: &[[47.0566, 46.3627, 45.0452], [46.8476, 46.5321, 45.3091]],
        video: [46.9515, 46.4470, 45.1761],
    },
];

/// How far the numbers can differ in dB: the filter prints four decimals and
/// rounds the weighted error of a plane to an integer.
const TOLERANCE: f64 = 0.001;

impl Case {
    fn config(&self) -> Config {
        let mut config = Config::new(self.size.0, self.size.1);
        (config.chroma, config.bit_depth) = (self.chroma, self.bit_depth);
        config.frame_rate = self.frame_rate;
        config
    }

    /// The source and the decoded planes of frame `index`: a moving texture
    /// whose detail and steps change from one 32-sample square to the next.
    fn planes(&self, index: u32) -> [[Vec<u16>; 3]; 2] {
        let sizes = self.config().plane_sizes().unwrap();
        let depth = self.bit_depth.bits() - 8;
        let planes = core::array::from_fn::<_, 3, _>(|plane| {
            let size = sizes
                .get(plane)
                .map_or((0, 0), |size| (size.width(), size.height()));
            let sample = |at: usize| {
                let (x, y) = ((at % size.0) as u32, (at / size.0) as u32);
                let square = x / 32 + 3 * (y / 32) + plane as u32;
                let (moved, detail) = (x + index * (square % 5), 1 << (square % 7));
                let noise = ((moved * 7919) ^ (y * 104_729)).wrapping_mul(2_654_435_761) >> 20;
                let value = (((moved + 2 * y + 9 * index) / 3 % 160 + 32) << depth)
                    + noise % (detail << depth);
                let step = (3 + square % 11) << depth;
                let coded = value / step * step + step / 2;
                [value, coded.min((256 << depth) - 1)].map(|v| v as u16)
            };
            let pairs = (0..size.0 * size.1).map(sample);
            pairs
                .map(<(u16, u16)>::from)
                .unzip::<_, _, Vec<_>, Vec<_>>()
        });
        let [(y, dy), (u, du), (v, dv)] = planes;
        [[y, u, v], [dy, du, dv]]
    }

    /// The Y4M files of the source and of the decoded video.
    fn y4m(&self) -> [Vec<u8>; 2] {
        let tag = match (self.chroma, self.bit_depth) {
            (PixelFormat::Monochrome, BitDepth::Eight) => "mono",
            (PixelFormat::Yuv444, BitDepth::Eight) => "444",
            (PixelFormat::Yuv420, BitDepth::Ten) => "420p10 XYSCSS=420P10",
            _ => "420jpeg",
        };
        let ((width, height), (num, den)) = (self.size, self.frame_rate);
        let header = format!("YUV4MPEG2 W{width} H{height} F{num}:{den} Ip A1:1 C{tag}\n");
        let mut files = [header.clone().into_bytes(), header.into_bytes()];
        for index in 0..self.frames.len() {
            for (file, planes) in files.iter_mut().zip(self.planes(index as u32)) {
                file.extend_from_slice(b"FRAME\n");
                let bytes = usize::from(self.bit_depth.bits().div_ceil(8));
                let samples = planes.iter().flatten();
                file.extend(samples.flat_map(|v| v.to_le_bytes().into_iter().take(bytes)));
            }
        }
        files
    }
}

fn assert_close(found: [f64; 3], expected: [f64; 3], case: &str) {
    for (found, expected) in found.into_iter().zip(expected) {
        let missing = found.is_nan() && expected.is_nan();
        assert!(
            missing || (found - expected).abs() <= TOLERANCE,
            "{case}: {found} is not {expected}"
        );
    }
}

#[test]
fn xpsnr_matches_ffmpeg() {
    for case in &CASES {
        let config = case.config();
        let mut evaluator = Evaluator::new(case.frame_rate);
        let name = format!("{:?} {:?} {:?}", case.size, case.chroma, case.bit_depth);
        for (index, &expected) in case.frames.iter().enumerate() {
            let [source, decoded] = case
                .planes(index as u32)
                .map(|planes| SourceFrame::new(&config, 0, planes).unwrap());
            let quality = evaluator.frame(source, &decoded).unwrap();
            assert_close(quality.xpsnr, expected, &format!("{name} frame {index}"));
        }
        assert_close(evaluator.video().xpsnr, case.video, &name);
    }
}

/// Writes each video to the directory `XPSNR_VIDEOS`. The numbers of a video are
/// those of `ffmpeg -i source.y4m -i decoded.y4m -lavfi xpsnr=stats_file=- -f null -`.
#[test]
#[ignore = "writes the input of an external tool"]
fn write_the_videos() {
    let directory = std::path::PathBuf::from(std::env::var_os("XPSNR_VIDEOS").unwrap());
    for (at, case) in CASES.iter().enumerate() {
        for (file, name) in case.y4m().iter().zip(["source", "decoded"]) {
            std::fs::write(directory.join(format!("{at}-{name}.y4m")), file).unwrap();
        }
    }
}

#[test]
fn files_compare_like_their_frames() {
    let name = format!("splot-xpsnr-{}", std::process::id());
    let directory = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = directory.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    for case in [&CASES[1], &CASES[2]] {
        let [source, decoded] = case.y4m();
        let frame = (source.len() - source.iter().position(|&b| b == b'\n').unwrap() - 1)
            / case.frames.len();
        let header = source.len() - frame * case.frames.len();
        let (source_path, decoded_path) = (write("source", &source), write("decoded", &decoded));
        let (frames, quality) = compare_files(&source_path, &decoded_path).unwrap();
        assert_eq!(frames, case.frames.len() as u64);
        assert_close(quality.xpsnr, case.video, "files");
        let first = write("first", &decoded[..header + frame]);
        let (frames, quality) = compare_files(&source_path, &first).unwrap();
        assert_eq!(frames, 1);
        assert_close(quality.xpsnr, case.frames[0], "the first frame");
        let other = write("other", &CASES[6].y4m()[1]);
        let empty = write("empty", &decoded[..header]);
        for (source, decoded, message) in [
            (&first, &decoded_path, "has only 1 frames"),
            (&source_path, &empty, "has no frames"),
            (&source_path, &other, "failed to compare frame 0"),
            (
                &directory.join("missing"),
                &decoded_path,
                "failed to open input file",
            ),
        ] {
            let error = compare_files(source, decoded).unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// The visibility of an error in each block follows the weights of the metric, and
/// a larger block has the mean of its samples. Blocks without activity, as in black
/// bars, have none.
#[test]
fn visibility_follows_the_weights_of_the_metric() {
    for case in &CASES {
        let [source, _] = case.planes(0);
        let source = SourceFrame::new(&case.config(), 0, source).unwrap();
        let past = [Some(&source); 2];
        let mut activity = Activity::new(crate::simd_backend(), &source, past, (30, 1)).unwrap();
        let (block, weights) = activity.weights();
        let (width, height) = (case.size.0 as usize, case.size.1 as usize);
        let (columns, rows) = (width.div_ceil(block), height.div_ceil(block));
        let visibility = activity.visibility((columns, rows, block));
        if activity.sums.is_empty() {
            assert_eq!(visibility, [0]);
            continue;
        }
        let ratios = visibility.iter().zip(&weights).zip(&activity.sums);
        let ratios: Vec<_> = ratios
            .filter(|(_, sums)| **sums != [0; 2])
            .map(|((&visible, weight), _)| f64::from(visible) / weight)
            .collect();
        for ratio in &ratios {
            let near = (ratio / ratios[0] - 1.0).abs() < 0.01;
            assert!(near, "{:?}: {ratio} {}", case.size, ratios[0]);
        }
        let area = |at: usize| {
            let (x, y) = (at % columns * block, at / columns * block);
            ((width - x).min(block) * (height - y).min(block)) as f64
        };
        let sum: f64 = (0..columns * rows)
            .map(|at| f64::from(visibility[at]) * area(at))
            .sum();
        let whole = activity.visibility((1, 1, width.max(height)));
        let mean = sum / (width * height) as f64;
        assert!((f64::from(whole[0]) / mean - 1.0).abs() < 0.001);
        activity.sums[..columns].fill([0; 2]);
        let bars = activity.visibility((columns, rows, block));
        assert!(bars[..columns].iter().all(|&visible| visible == 0));
    }
}

/// The change over time looks one frame back, and two from 32 frames per second.
#[test]
fn the_first_frames_have_no_past() {
    let config = Config::new(64, 64);
    let still = crate::lookahead::tests::frame(&config, 0, 0, 0);
    let past = Some(&still);
    let has_past = |history, rate| {
        let activity = Activity::new(crate::simd_backend(), &still, history, (rate, 1));
        activity.unwrap().has_past
    };
    for (rate, frames) in [(30, [false, true, true]), (60, [false, false, true])] {
        let histories = [[None, None], [past, None], [past, past]];
        assert_eq!(histories.map(|history| has_past(history, rate)), frames);
    }
}

/// The activity stays with a frame of the same size, and not with another size.
#[test]
fn a_changed_frame_of_the_same_size_keeps_the_activity() {
    let case = &CASES[0];
    let config = case.config();
    let [source, _] = case.planes(0);
    let mut frame = SourceFrame::new(&config, 0, source).unwrap();
    let activity = Activity::new(crate::simd_backend(), &frame, [None, None], (30, 1));
    frame.activity = Some(activity.unwrap().into());
    let sizes = frame.plane_sizes();
    let planes = || crate::frame::PlaneStorage::Eight(Default::default());
    assert_eq!(frame.with_planes(sizes, planes()).activity, frame.activity);
    assert_eq!(frame.with_planes(&sizes[1..], planes()).activity, None);
}

/// An exact frame is infinite, and a video with a coded frame that is not exact
/// stays finite. A missing plane is NaN, and so is a video without frames.
#[test]
fn exact_and_missing_planes() {
    let mut config = Config::new(64, 48);
    config.chroma = PixelFormat::Monochrome;
    let frame = |last: u16| {
        let mut luma = vec![90; 64 * 48];
        luma[70] = last;
        SourceFrame::new(&config, 0, [luma, Vec::new(), Vec::new()]).unwrap()
    };
    let mut evaluator = Evaluator::new((30, 1));
    assert!(evaluator.video().xpsnr[0].is_nan());
    let exact = evaluator.frame(frame(90), &frame(90)).unwrap();
    assert_eq!([exact.xpsnr[0], exact.psnr[0]], [f64::INFINITY; 2]);
    assert!(exact.xpsnr[1].is_nan() && exact.psnr[2].is_nan());
    let changed = evaluator.frame(frame(90), &frame(91)).unwrap();
    let video = evaluator.video();
    let halved = 20.0 * 2f64.log10();
    assert!(
        (video.xpsnr[0] - changed.xpsnr[0] - halved).abs() < 1e-9,
        "{video:?}"
    );
    assert!(
        (video.psnr[0] - changed.psnr[0] - halved / 2.0).abs() < 1e-9,
        "{video:?}"
    );
}

/// Two frames of a pair have one format. A history of another one is not read.
#[test]
fn frames_of_other_formats_are_errors() {
    let frame = |config: &Config| {
        let sizes = config.plane_sizes().unwrap();
        let planes =
            core::array::from_fn(|p| vec![0; sizes.get(p).map_or(0, |s| s.width() * s.height())]);
        SourceFrame::new(config, 0, planes).unwrap()
    };
    let config = Config::new(64, 48);
    let mut other = [config.clone(), config.clone(), config.clone()];
    other[0].width = 62;
    other[1].chroma = PixelFormat::Monochrome;
    other[2].bit_depth = BitDepth::Ten;
    let mut evaluator = Evaluator::new((30, 1));
    for other in &other {
        assert!(evaluator.frame(frame(&config), &frame(other)).is_err());
    }
    for next in other.iter().chain([&config]) {
        let quality = evaluator.frame(frame(next), &frame(next)).unwrap();
        assert_eq!(quality.xpsnr[0], f64::INFINITY);
    }
}

/// A frame of another size ends the history, also when the first size returns.
#[test]
fn a_size_change_starts_a_new_history() {
    let pair = |case: &Case, index| {
        let config = case.config();
        case.planes(index)
            .map(|planes| SourceFrame::new(&config, 0, planes).unwrap())
    };
    let measure = |frames: &[(&Case, u32)]| {
        let mut evaluator = Evaluator::new((60, 1));
        let qualities = frames.iter().map(|&(case, index)| {
            let [source, decoded] = pair(case, index);
            evaluator.frame(source, &decoded).unwrap()
        });
        qualities.last()
    };
    let (first, small) = (&CASES[0], &CASES[6]);
    let changed = measure(&[(first, 0), (small, 0), (first, 1)]);
    assert_eq!(changed, measure(&[(first, 1)]));
    assert_ne!(changed, measure(&[(first, 0), (first, 1)]));
}

/// [`Activity::spatial_energy`] increases on textured blocks relative to flat blocks.
#[test]
fn spatial_energy_tracks_texture_over_flat_frames() {
    let config = Config::new(96, 80);
    let f0 = crate::lookahead::tests::frame(&config, 0, 0, 0);
    let grid = (6, 5, 16);
    let act0 = Activity::new(crate::simd_backend(), &f0, [None, None], (30, 1)).unwrap();

    let flat = {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|p| vec![128u16; sizes[p].width() * sizes[p].height()]);
        SourceFrame::new(&config, 0, planes).unwrap()
    };
    let act_flat = Activity::new(crate::simd_backend(), &flat, [None, None], (30, 1)).unwrap();
    let energy_tex = act0.spatial_energy(grid);
    let energy_flat = act_flat.spatial_energy(grid);
    assert!(energy_tex.iter().zip(&energy_flat).all(|(t, f)| t > f));
}
