// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! BD-rate (`cargo xtask bd-rate`): the regression gate with `--base <rev>`, or one local clip.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result, anyhow, bail, ensure};

use crate::perf::{self, Accept, Verdict, accepted_pct, verdict};
use crate::util::{ensure_dir, run_checked, write_bytes, ws_args};

const ACCEPT_KEY: &str = "Bd-Rate-Accept";
const CRF_LIMIT: f64 = 0.3;
const TARGET_LIMIT: f64 = 1.0;
const CLIP_LIMIT_FACTOR: f64 = 3.0;
const RATE_ERROR_LIMIT: f64 = 2.0;

/// Name, source file, and optional resize flags for preparing a matching scoring source.
type Clip = (&'static str, &'static str, &'static str);
const SKY: Clip = ("BlueSky", "BlueSky_360p25_v2_qp110_130f.ivf", "");
const PEOPLE: Clip = ("FourPeople", "FourPeople_480x270_60_qp110_130f.ivf", "");
const SHORE: Clip = (
    "Bayshore",
    "Vertical_Bayshore_270x480_2997_qp110_130f.ivf",
    "",
);
const DRIVE: Clip = (
    "DrivingPOV-10bit",
    "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf",
    "--resize-denominator 16",
);
const SCREEN: Clip = ("Screen", "SceneComposition_1_screen_qp135_130f.ivf", "");
const CLIPS: [Clip; 5] = [SKY, PEOPLE, SHORE, DRIVE, SCREEN];
const SOURCE_FRAMES: usize = 65;
const SCROLL: Clip = ("Scroll", "scroll.y4m", "");
const SCROLL_FRAMES: usize = 96;
/// The quality of this clip jumps by 6 to 9 dB between 155 and 192 kb/s. No target lies there.
const SCROLL_KBPS: [u32; 4] = [48, 96, 216, 384];
type Clips = &'static [(Clip, usize)];
const P5_P6_CLIPS: Clips = &[(SKY, 17), (PEOPLE, 33), (SHORE, 17)];
const P6_CBR: Clips = &[(DRIVE, 17), (PEOPLE, 33)];
const P8_CLIPS: Clips = &[(SKY, 33), (DRIVE, 33)];
const P10_CRF: Clips = &[(SKY, 65), (PEOPLE, 65), (DRIVE, 65)];
const P10_VBR: Clips = &[(DRIVE, 33)];
const P10_SCREEN: Clips = &[(SCROLL, SCROLL_FRAMES)];

const CRF: [u32; 4] = [22, 30, 38, 46];
const KBPS: [u32; 4] = [250, 500, 1000, 2000];

/// Name, `splot encode` flags before the operating point, operating points, and clips with
/// their frame counts.
type Row = (&'static str, &'static str, [u32; 4], Clips);
const ROWS: [Row; 11] = [
    ("crf-p5", "--preset 5 --crf", CRF, P5_P6_CLIPS),
    ("crf-p6", "--preset 6 --crf", CRF, P5_P6_CLIPS),
    ("cbr-p6", "--preset 6 --rc cbr --bitrate", KBPS, P6_CBR),
    ("vbr-p8", "--preset 8 --rc vbr --bitrate", KBPS, P8_CLIPS),
    ("crf-p8", "--preset 8 --crf", CRF, P8_CLIPS),
    ("screen-p9", "--preset 9 --crf", CRF, &[(SCREEN, 5)]),
    ("crf-p10", "--preset 10 --crf", CRF, P10_CRF),
    ("vbr-p10", "--preset 10 --rc vbr --bitrate", KBPS, P10_VBR),
    (
        "two-pass-p8",
        "--two-pass --preset 8 --rc vbr --bitrate",
        KBPS,
        P8_CLIPS,
    ),
    (
        "screen-vbr-p10",
        "--preset 10 --content screen --rc vbr --bitrate",
        SCROLL_KBPS,
        P10_SCREEN,
    ),
    (
        "screen-two-pass-p10",
        "--two-pass --preset 10 --content screen --rc vbr --bitrate",
        SCROLL_KBPS,
        P10_SCREEN,
    ),
];

/// A fixed toolbar above a scrolling grid and changing color tiles.
fn scroll_y4m() -> Vec<u8> {
    let mut out = b"YUV4MPEG2 W192 H128 F30:1 Ip A1:1 C420jpeg\n".to_vec();
    for t in 0..SCROLL_FRAMES {
        out.extend_from_slice(b"FRAME\n");
        for (step, color) in [(1, 1), (2, 3), (2, 5)] {
            for y in (0..128).step_by(step) {
                let sy = y + t.saturating_sub(16) * 3;
                for x in (0..192).step_by(step) {
                    let tile = if y < 16 {
                        x / 16
                    } else if x >= 128 {
                        (x / 4 * (y / 4 + t / 2)) ^ (t + y / 4)
                    } else if sy % 12 < 8 && x % 6 < 4 {
                        (x / 6) ^ (sy / 12)
                    } else {
                        0
                    };
                    out.push(16 + 28 * ((tile * color) % 8) as u8);
                }
            }
        }
    }
    out
}

/// Options of `cargo xtask bd-rate`.
#[derive(clap::Args, Debug)]
pub(crate) struct BdRateOptions {
    #[arg(long)]
    pub(crate) clip: Option<PathBuf>,
    #[arg(long, default_value_t = 8)]
    pub(crate) frames: usize,
    #[arg(long, default_value_t = 6)]
    pub(crate) preset: u8,
    #[arg(long, default_value_t = 6)]
    pub(crate) cpu_used: u8,
    #[arg(long = "qp", value_delimiter = ',', default_values_t = [60u16, 90, 120, 150])]
    pub(crate) qps: Vec<u16>,
    #[arg(long)]
    pub(crate) intra: bool,
    #[arg(long)]
    pub(crate) baseline: Option<PathBuf>,
    #[arg(long = "encoder-arg", allow_hyphen_values = true)]
    pub(crate) encoder_args: Vec<String>,
    /// Revision to compare with. Runs the gate on its own clips.
    #[arg(long, conflicts_with_all = ["clip", "baseline", "encoder_args", "intra"])]
    pub(crate) base: Option<String>,
    /// Release binary of the base revision to use without a build.
    #[arg(long, requires = "base")]
    pub(crate) base_bin: Option<PathBuf>,
    /// Release binary to use without a build.
    #[arg(long, requires = "base")]
    pub(crate) head_bin: Option<PathBuf>,
    #[arg(long, requires = "base")]
    pub(crate) report_only: bool,
    /// Encodes to run at the same time; all CPUs by default.
    #[arg(long, requires = "base")]
    pub(crate) jobs: Option<NonZeroUsize>,
}

/// Runs the BD-rate comparison.
pub(crate) fn run_bd_rate(root: &Path, options: &BdRateOptions) -> Result<()> {
    if let Some(base) = &options.base {
        return run_gate(root, base, options);
    }
    if options.qps.len() < 4 {
        bail!("bd-rate needs at least four --qp values");
    }
    let work = run_directory(&root.join("target/bd-rate"))?;
    println!("bd-rate streams in {}", work.display());
    let clip = if let Some(clip) = &options.clip {
        clip.clone()
    } else {
        let p = work.join("synthetic-352x288.y4m");
        write_bytes(
            &p,
            crate::encode_perf::synthetic_y4m(352, 288, options.frames),
        )?;
        p
    };
    let splot = crate::conformance::build_splot_binary(root, &["--release"])?;
    let avmenc = std::env::var_os("AVMENC").map(PathBuf::from);
    let (anchor_is_splot, anchor_bin) = match (&options.baseline, &avmenc) {
        (Some(b), _) => (true, b.as_path()),
        (None, Some(a)) => (false, a.as_path()),
        (None, None) => bail!("set AVMENC to an avmenc binary, or pass --baseline <splot>"),
    };
    if !anchor_is_splot && !options.encoder_args.is_empty() {
        bail!("--encoder-arg needs a --baseline splot anchor");
    }
    let (mut curves, mut counts) = (Vec::new(), None);
    for (name, is_splot, binary) in [
        ("splot", true, splot.as_path()),
        ("anchor", anchor_is_splot, anchor_bin),
    ] {
        let mut points = Vec::new();
        for &qp in &options.qps {
            let ivf = work.join(format!("{name}-q{qp}.ivf"));
            run_checked(
                binary,
                None,
                &[],
                encode_args(is_splot, options, qp, &clip, &ivf),
            )
            .with_context(|| format!("{name} qp {qp} failed"))?;
            let (frames, quality) = score(&splot, &clip, &ivf)?;
            let bytes = payload(&ivf, y4m_frame_rate(&clip)?, frames, is_splot)?;
            let [xpsnr, _, psnr, _] = quality;
            let kbits = bytes as f64 * 8.0 / 1000.0 / frames as f64;
            println!(
                "{name:<6} qp {qp:>3}: {kbits:>9.2} kbit/frame  XPSNR-Y {xpsnr:>6.2}  PSNR-Y {psnr:>6.2}"
            );
            if *counts.get_or_insert(frames) != frames {
                bail!(
                    "{} has {frames} frames, another stream has more or fewer",
                    ivf.display()
                );
            }
            points.push((kbits, quality));
        }
        curves.push(points);
    }
    let rate = |quality| plane_bd_rate(&curves[1], &curves[0], quality).map(|v| v.0);
    println!(
        "BD-rate splot vs anchor (luma): {:+.2}% XPSNR, {:+.2}% PSNR",
        rate(0).context(
            "Use four strictly monotone points on each curve and a common XPSNR interval."
        )?,
        rate(2).unwrap_or(f64::NAN)
    );
    Ok(())
}

/// XPSNR-Y, XPSNR 6:1:1, PSNR-Y and PSNR 6:1:1 in dB.
type Quality = [f64; 4];
/// Bitrate in kb/s, and the quality.
type Point = (f64, Quality);
/// Base and head points of each clip of one row.
type Curves = Vec<[Vec<Point>; 2]>;

/// Fails when head has a worse XPSNR BD-rate or target accuracy than `rev`. The head binary
/// scores the streams of both sides. The encoder is deterministic, so each point runs once
/// and equal streams give exactly 0. The files have a directory for each process, because
/// two runs in one checkout must not score the streams of each other.
fn run_gate(root: &Path, rev: &str, options: &BdRateOptions) -> Result<()> {
    let head = options.head_bin.clone().map_or_else(
        || crate::conformance::build_splot_binary(root, &["--release"]),
        Ok,
    )?;
    let names: Vec<String> = ROWS
        .iter()
        .flat_map(|row| [row.0.to_owned(), error_row(row.0)])
        .collect();
    let base_bin = options.base_bin.as_deref();
    let base = perf::Base::new(root, rev, base_bin, &head, ACCEPT_KEY, &names)?;
    let jobs = options
        .jobs
        .map_or_else(std::thread::available_parallelism, Ok)?;
    let results = run_directory(&root.join("target/bd-rate"))?;
    let (points, csv) = with_streams(&results, |work| {
        let streams = root.join("target/perf-streams");
        perf::fetch_streams(root, &streams, CLIPS.map(|(_, sample, _)| sample))?;
        let source = |sample: &str| work.join(sample).with_extension("y4m");
        parallel(jobs, &CLIPS, |(_, sample, resize)| {
            let y4m = source(sample);
            let run = |flags: &str, output: &Path, input: &Path| {
                let args = ws_args(flags, &[output.as_os_str(), input.as_os_str()]);
                run_checked(&base.bin, None, &[], args)
            };
            let decode = format!("decode --output-format y4m --limit {SOURCE_FRAMES} -o");
            run(&decode, &y4m, &streams.join(sample))?;
            if !resize.is_empty() {
                let resized = y4m.with_extension("ivf");
                let encode = format!("encode --qp 1 --preset 10 --progress off {resize} -o");
                run(&encode, &resized, &y4m)?;
                run(&decode, &y4m, &resized)?;
            }
            Ok(())
        })?;

        write_bytes(&source(SCROLL.1), scroll_y4m())?;
        let mut encodes = Vec::new();
        for (row, flags, points, clips) in &ROWS {
            for &((clip, sample, _), frames) in *clips {
                for (side, bin) in [("base", &base.bin), ("head", &head)] {
                    encodes.extend(points.map(|point| {
                        let output = work.join(format!("{side}-{row}-{clip}-{point}.ivf"));
                        let flags = format!(
                            "encode --threads 1 --stats --progress off --limit {frames} {flags} {point} -o"
                        );
                        let id = format!("{row},{clip},{side},{point}");
                        let target = (*points != CRF).then_some(point);
                        (bin, flags, output, source(sample), frames, id, target)
                    }));
                }
            }
        }
        let measured = parallel(
            jobs,
            &encodes,
            |(bin, flags, output, source, frames, id, target)| {
                let args = ws_args(flags, &[output.as_os_str(), source.as_os_str()]);
                let stats = run_checked(bin, None, &[], args)?.stdout;
                let coded = coded_bits(&String::from_utf8(stats)?)
                    .with_context(|| format!("--stats of {}", output.display()))?;
                let fps = y4m_frame_rate(source)?;
                let bytes = payload(output, fps, *frames, true)?;
                let kbps = bitrate(bytes, fps, *frames);
                let (count, quality) = score(&head, source, output)?;
                ensure!(
                    count == *frames,
                    "{} has {count} displayed frames, expected {frames}",
                    output.display()
                );
                let errors = if let Some(target) = target {
                    let error = error_pct(kbps, *target);
                    format!("{error},{}", error.abs())
                } else {
                    ",".to_owned()
                };
                let (num, den) = fps;
                let [xy, xyuv, y, yuv] = quality;
                let line = format!(
                    "{id},{frames},{num},{den},{bytes},{coded},{kbps},{errors},{xy},{xyuv},{y},{yuv}\n"
                );
                Ok(((kbps, quality), line))
            },
        )?;
        let (points, data): (Vec<_>, String) = measured.into_iter().unzip();
        let csv = format!(
            "row,clip,side,point,frames,fps_num,fps_den,payload_bytes,coded_bits,kbps,error_pct,abs_error_pct,xpsnr_y,xpsnr_611,psnr_y,psnr_611\n{data}"
        );
        let path = results.join("points.csv");
        write_bytes(&path, &csv)?;
        println!("BD-rate points in {}\n{csv}", path.display());
        Ok((points, csv))
    })?;
    let mut points = points.chunks(CRF.len()).map(<[Point]>::to_vec);
    let mut next = || points.next().context("an encode is missing");
    let curves: Vec<Curves> = ROWS
        .iter()
        .map(|row| row.3.iter().map(|_| Ok([next()?, next()?])).collect())
        .collect::<Result<_>>()?;

    let judged = judge(&curves, &base.accepts);
    let mut summary = match &judged {
        Ok((lines, detail)) => {
            let mut summary = format!(
                "### XPSNR BD-rate: head vs base `{}`\n\n| Row | Clip | Result | Limit | Verdict | PSNR BD-rate, not judged |\n|---|---|---|---:|---|---|\n",
                &base.sha[..base.sha.len().min(12)]
            );
            for (row, clip, result, limit, verdict, psnr) in lines {
                let _ = writeln!(
                    summary,
                    "| {row} | {clip} | {result} | {limit:.2}% | {verdict:?} | {psnr} |"
                );
                if *verdict == Verdict::Fail {
                    println!("::error::bd-rate {row} {clip}: {result}, limit {limit:.2}%");
                }
            }
            for (row, pct, reason) in &base.accepts {
                let _ = writeln!(summary, "\n{ACCEPT_KEY}: {row} +{pct}% {reason}");
            }
            summary.push_str(detail);
            summary
        }
        Err(error) => format!("### Invalid BD-rate comparison\n\n{error:#}\n"),
    };
    println!("{summary}");
    let _ = write!(
        summary,
        "\n<details><summary>Bitrate and quality of each point</summary>\n\n~~~csv\n{csv}~~~\n\n</details>\n"
    );
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        write_bytes(Path::new(&path), &summary).context("failed to write GITHUB_STEP_SUMMARY")?;
    }
    let (lines, _) = judged?;
    if !options.report_only && lines.iter().any(|l| l.4 == Verdict::Fail) {
        bail!(
            "BD-rate or target accuracy is worse than the limit; see the table, or add a `{ACCEPT_KEY}: <row> +X% <reason>` trailer"
        );
    }
    Ok(())
}

fn with_streams<T>(results: &Path, run: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let dir = results.join("streams");
    std::fs::create_dir(&dir)?;
    let measured = run(&dir);
    let cleanup = std::fs::remove_dir_all(dir);
    let points = measured?;
    cleanup?;
    Ok(points)
}

/// Applies `work` to each job on `workers` threads and returns the results in job order.
fn parallel<J: Sync, T: Send>(
    workers: NonZeroUsize,
    jobs: &[J],
    work: impl Fn(&J) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let next = AtomicUsize::new(0);
    let run = || {
        std::iter::from_fn(|| {
            let index = next.fetch_add(1, Ordering::Relaxed);
            Some((index, work(jobs.get(index)?)))
        })
        .collect::<Vec<_>>()
    };
    let mut results = Vec::new();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers.get()).map(|_| scope.spawn(run)).collect();
        for thread in threads {
            results.extend(thread.join().map_err(|_| anyhow!("a worker panicked"))?);
        }
        anyhow::Ok(())
    })?;
    results.sort_by_key(|&(index, _)| index);
    results.into_iter().map(|(_, result)| result).collect()
}

fn y4m_frame_rate(path: &Path) -> Result<(u32, u32)> {
    let mut header = String::new();
    BufReader::new(std::fs::File::open(path)?).read_line(&mut header)?;
    let rate = header.split_whitespace().find_map(|f| f.strip_prefix('F'));
    let (num, den) = rate
        .and_then(|f| f.split_once(':'))
        .with_context(|| format!("{} has no Y4M frame rate", path.display()))?;
    Ok((num.parse()?, den.parse()?))
}

fn payload(path: &Path, fps: (u32, u32), frames: usize, splot_y4m: bool) -> Result<u64> {
    let file = BufReader::new(std::fs::File::open(path)?);
    ivf_bytes(file, fps, frames, splot_y4m)
        .with_context(|| format!("invalid IVF in {}", path.display()))
}

/// Only the Splot CLI promises one packet per Y4M input, stamped with its ordinal.
/// AVM can group displays. Rust callers can supply repeated timestamps.
fn ivf_bytes(
    mut input: impl BufRead,
    (num, den): (u32, u32),
    frames: usize,
    splot_y4m: bool,
) -> Result<u64> {
    let mut header = [0; 32];
    input.read_exact(&mut header)?;
    let len = u16::from_le_bytes([header[6], header[7]]);
    ensure!(
        header[..6] == *b"DKIF\0\0" && header[8..12] == *b"AV02" && len >= 32,
        "invalid AV02 header"
    );
    ensure!(
        header[12..14] != [0, 0] && header[14..16] != [0, 0],
        "zero IVF dimension"
    );
    let field = |i| -> Result<u32> { Ok(u32::from_le_bytes(header[i..i + 4].try_into()?)) };
    let (rate, scale, count) = (field(16)?, field(20)?, field(24)?);
    ensure!(
        frames > 0 && num > 0 && den > 0 && rate > 0 && scale > 0,
        "invalid duration"
    );
    ensure!(
        u64::from(rate) * u64::from(den) == u64::from(scale) * u64::from(num),
        "IVF cadence differs from Y4M"
    );
    let extended = u64::from(len - 32);
    let read = io::copy(&mut input.by_ref().take(extended), &mut io::sink())?;
    ensure!(read == extended, "truncated IVF header");
    let (mut bytes, mut records) = (0u64, 0usize);
    let mut record = [0; 12];
    while !input.fill_buf()?.is_empty() {
        input.read_exact(&mut record)?;
        let size = u64::from(u32::from_le_bytes(record[..4].try_into()?));
        let pts = u64::from_le_bytes(record[4..].try_into()?);
        ensure!(size > 0, "empty IVF packet {records}");
        ensure!(
            !splot_y4m || pts == records as u64,
            "IVF packet {records} has timestamp {pts}"
        );
        let n = io::copy(&mut input.by_ref().take(size), &mut io::sink())?;
        ensure!(n == size, "truncated IVF packet {records}");
        bytes = bytes.checked_add(size).context("payload too large")?;
        records += 1;
    }
    ensure!(
        bytes != 0 && (!splot_y4m || records == frames),
        "{records} IVF packets for {frames} frames"
    );
    let count = count as usize;
    ensure!(
        count == 0 || count == records || (!splot_y4m && count == frames),
        "IVF declares {count} for {records} packets and {frames} frames"
    );
    Ok(bytes)
}

fn bitrate(bytes: u64, (num, den): (u32, u32), frames: usize) -> f64 {
    bytes as f64 * 8.0 * f64::from(num) / (1000.0 * frames as f64 * f64::from(den))
}

fn error_pct(kbps: f64, target: u32) -> f64 {
    (kbps / f64::from(target) - 1.0) * 100.0
}

fn coded_bits(csv: &str) -> Result<u64> {
    let mut bits = csv.lines().map(|row| row.split(',').nth(3));
    ensure!(bits.next().flatten() == Some("bits"), "missing bits column");
    bits.try_fold(0u64, |total, value| {
        let value = value.context("missing coded bits")?.parse()?;
        total.checked_add(value).context("coded bits overflow")
    })
}

/// Decodes `stream` and compares it with the Y4M file `source`. Returns the number of
/// frames and the quality.
fn score(splot: &Path, source: &Path, stream: &Path) -> Result<(usize, Quality)> {
    let decoded = stream.with_extension("y4m");
    let paths = [decoded.as_os_str(), stream.as_os_str()];
    let decode = ws_args("decode --threads 1 --output-format y4m -o", &paths);
    run_checked(splot, None, &[], decode)?;
    let compare = ws_args("xpsnr", &[source.as_os_str(), decoded.as_os_str()]);
    let csv = run_checked(splot, None, &[], compare)?.stdout;
    std::fs::remove_file(&decoded)?;
    parse_score(&String::from_utf8(csv)?)
        .with_context(|| format!("unexpected score of {}", stream.display()))
}

/// Reads the CSV of `splot xpsnr`.
fn parse_score(csv: &str) -> Option<(usize, Quality)> {
    let (count, planes) = csv.lines().nth(1)?.split_once(',')?;
    let planes: Vec<f64> = planes
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let yuv = |y: f64, u: f64, v: f64| (6.0 * y + u + v) / 8.0;
    let [xy, xu, xv, y, u, v] = planes.try_into().ok()?;
    Some((count.parse().ok()?, [xy, yuv(xy, xu, xv), y, yuv(y, u, v)]))
}

/// Row, clip, result, limit, verdict, and the PSNR BD-rate.
type Line = (String, &'static str, String, f64, Verdict, String);

fn error_row(row: &str) -> String {
    format!("{row}-error")
}

fn compare(base: &[Point], head: &[Point]) -> Result<(Quality, String)> {
    let mut rates = [f64::NAN; 4];
    let mut ranges = Vec::new();
    for (quality, rate) in rates.iter_mut().enumerate() {
        let measured = plane_bd_rate(base, head, quality);
        if quality < 2 {
            let plane = ["Y", "6:1:1"][quality];
            let (pct, lo, hi) = measured.with_context(|| {
                format!("invalid XPSNR {plane} curves, need four strictly monotone finite points and at least 50% common range")
            })?;
            *rate = pct;
            ranges.push(format!("{lo:.3}–{hi:.3}"));
        } else if let Some((pct, ..)) = measured {
            *rate = pct;
        }
    }
    Ok((rates, ranges.join(" / ")))
}

/// Judges each mode against its base. The difference between modes is diagnostic.
fn judge(all: &[Curves], accepts: &[Accept]) -> Result<(Vec<Line>, String)> {
    ensure!(all.len() == ROWS.len(), "incomplete BD-rate matrix");
    let mut lines = Vec::new();
    let mut detail = String::from(
        "\n| Row | Clip | Common XPSNR dB, Y / 6:1:1 | Peak absolute target error, base → head |\n|---|---|---|---|\n",
    );
    let mut modes = String::from(
        "\n### Two passes vs one, diagnostic\n\n| Row | Clip | Binary | XPSNR-Y | XPSNR 6:1:1 | Common dB, Y / 6:1:1 |\n|---|---|---|---|---|---|\n",
    );
    for ((row, flags, points, clips), curves) in ROWS.iter().zip(all) {
        ensure!(curves.len() == clips.len(), "{row} is missing a clip pair");
        let has_target = *points != CRF;
        let single = if let Some(one) = flags.strip_prefix("--two-pass ") {
            let idx = ROWS
                .iter()
                .position(|(_, args, rates, cases)| {
                    *args == one && rates == points && cases == clips
                })
                .with_context(|| format!("{row} has no matching one-pass row"))?;
            Some(&all[idx])
        } else {
            None
        };
        let limit = if has_target { TARGET_LIMIT } else { CRF_LIMIT };
        let mut push = |row: String, clip: &'static str, result, delta, limit: f64, psnr| {
            let effective = limit.max(accepted_pct(accepts, &row));
            let verdict = verdict(delta, limit, effective);
            lines.push((row, clip, result, effective, verdict, psnr));
        };
        let mut push_rates = |clip: &'static str, rates: Quality, limit| {
            let [y, yuv, psnr_y, psnr_yuv] = rates;
            let [result, psnr] = [(y, yuv), (psnr_y, psnr_yuv)]
                .map(|(y, yuv)| format!("{y:+.3}% Y, {yuv:+.3}% 6:1:1"));
            push((*row).to_owned(), clip, result, y.max(yuv), limit, psnr);
        };
        let mut mean = [0.0; 4];
        let mut errors = [0.0; 2];
        for (i, (((clip, ..), _), pair)) in clips.iter().zip(curves).enumerate() {
            ensure!(
                pair.iter().all(|side| side.len() == points.len()),
                "{row} {clip} is missing a point"
            );
            let (rates, ranges) =
                compare(&pair[0], &pair[1]).with_context(|| format!("{row} {clip}"))?;
            for (avg, rate) in mean.iter_mut().zip(rates) {
                *avg += rate / clips.len() as f64;
            }
            if clips.len() > 1 {
                push_rates(clip, rates, limit * CLIP_LIMIT_FACTOR);
            }
            let mut peak = [0.0f64; 2];
            for (side, name) in ["base", "head"].into_iter().enumerate() {
                if has_target {
                    for (p, &target) in pair[side].iter().zip(points) {
                        let error = error_pct(p.0, target).abs();
                        peak[side] = peak[side].max(error);
                        errors[side] += error;
                    }
                }
                if let Some(single) = single {
                    let one = single.get(i).context("missing one-pass clip")?;
                    let ([y, yuv, ..], common) = compare(&one[side], &pair[side])
                        .with_context(|| format!("{row} {clip} {name} vs one pass"))?;
                    let _ = writeln!(
                        modes,
                        "| {row} | {clip} | {name} | {y:+.3}% | {yuv:+.3}% | {common} |"
                    );
                }
            }
            let worst = if has_target {
                format!("{:.3}% → {:.3}%", peak[0], peak[1])
            } else {
                String::new()
            };
            let _ = writeln!(detail, "| {row} | {clip} | {ranges} | {worst} |");
        }
        push_rates("mean", mean, limit);
        if has_target {
            let [base, head] = errors.map(|sum| sum / (curves.len() * points.len()) as f64);
            let result = format!("{base:.3}% → {head:.3}% from the target");
            push(
                error_row(row),
                "mean",
                result,
                head - base,
                RATE_ERROR_LIMIT,
                String::new(),
            );
        }
    }
    detail.push_str(&modes);
    Ok((lines, detail))
}

fn run_directory(parent: &Path) -> Result<PathBuf> {
    ensure_dir(parent)?;
    let pid = std::process::id();
    for n in 0usize.. {
        let path = parent.join(format!("run-{pid}-{n}"));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).with_context(|| format!("create {}", path.display())),
        }
    }
    bail!("no free run directory under {}", parent.display())
}

fn encode_args(
    is_splot: bool,
    options: &BdRateOptions,
    qp: u16,
    clip: &Path,
    ivf: &Path,
) -> Vec<OsString> {
    if is_splot {
        let mut args: Vec<OsString> = vec!["encode".into()];
        args.extend(options.encoder_args.iter().map(OsString::from));
        let keyint = if options.intra { 1 } else { 30 };
        args.extend(ws_args(
            &format!(
                "--threads 1 --limit {} --keyint {keyint} --preset {} --qp {qp} -o",
                options.frames, options.preset
            ),
            &[ivf.as_os_str(), clip.as_os_str()],
        ));
        args
    } else {
        let (kf, lag) = if options.intra { (0, 0) } else { (30, 16) };
        let mut args = ws_args("", &[clip.as_os_str(), OsStr::new("-o"), ivf.as_os_str()]);
        args.extend(ws_args(
            &format!("--ivf -q --limit={} --end-usage=q --qp={qp} --cpu-used={} --kf-max-dist={kf} --lag-in-frames={lag}", options.frames, options.cpu_used),
            &[],
        ));
        args
    }
}

/// BD-rate and the common quality interval in dB.
fn plane_bd_rate(anchor: &[Point], test: &[Point], quality: usize) -> Option<(f64, f64, f64)> {
    let curve =
        |points: &[Point]| -> Vec<_> { points.iter().map(|p| (p.0, p.1[quality])).collect() };
    bd_rate(&curve(anchor), &curve(test))
}

fn bd_rate(anchor: &[(f64, f64)], test: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    let range = |pts: &[(f64, f64)]| {
        let valid = pts
            .iter()
            .all(|&(r, q)| r > 0.0 && r.is_finite() && q.is_finite());
        let (first, last) = (pts.first()?.1, pts.last()?.1);
        let monotone = pts.array_windows().all(|&[(r, q), (s, t)]| {
            if first < last {
                r < s && q < t
            } else {
                r > s && q > t
            }
        });
        (pts.len() >= 4 && valid && monotone).then_some((first.min(last), first.max(last)))
    };
    let ((lo_a, hi_a), (lo_t, hi_t)) = (range(anchor)?, range(test)?);
    let (lo, hi) = (lo_a.max(lo_t), hi_a.min(hi_t));
    if hi <= lo || hi - lo < 0.5 * (hi_a.max(hi_t) - lo_a.min(lo_t)) {
        return None;
    }
    let mean = |points: &[(f64, f64)]| {
        let mut knots: Vec<_> = points.iter().map(|&(r, q)| (q, r.ln())).collect();
        knots.sort_by(|a, b| a.0.total_cmp(&b.0));
        pchip_mean(&knots, lo, hi)
    };
    let rate = (mean(test) - mean(anchor)).exp_m1() * 100.0;
    rate.is_finite().then_some((rate, lo, hi))
}

/// Mean between `lo` and `hi` of the piecewise cubic Hermite curve through `knots`, which rise
/// in both coordinates. The slopes of Fritsch and Butland keep the curve monotone, and
/// Simpson's rule is exact for each piece.
fn pchip_mean(knots: &[(f64, f64)], lo: f64, hi: f64) -> f64 {
    let step = |&[(x, y), (z, w)]: &[(f64, f64); 2]| (z - x, (w - y) / (z - x));
    let steps: Vec<_> = knots.array_windows().map(step).collect();
    let end = |(h, m), (i, n)| f64::max(((2.0 * h + i) * m - h * n) / (h + i), 0.0);
    let inner = |&[(h, m), (i, n)]: &[(f64, f64); 2]| {
        3.0 * (h + i) / ((h + 2.0 * i) / m + (2.0 * h + i) / n)
    };
    let last = steps.len() - 1;
    let mut slopes = vec![end(steps[0], steps[1])];
    slopes.extend(steps.array_windows().map(inner));
    slopes.push(end(steps[last], steps[last - 1]));
    let mut area = 0.0;
    for (&[(x, y), (z, w)], &[s, e]) in knots.array_windows().zip(slopes.array_windows()) {
        let (from, to) = (x.max(lo), z.min(hi));
        let at = |q: f64| {
            let (t, u) = ((q - x) / (z - x), (z - q) / (z - x));
            u * u * (y * (1.0 + 2.0 * t) + s * (q - x))
                + t * t * (w * (1.0 + 2.0 * u) - e * (z - q))
        };
        if from < to {
            area += (to - from) / 6.0 * (at(from) + 4.0 * at(from.midpoint(to)) + at(to));
        }
    }
    area / (hi - lo)
}

#[cfg(test)]
mod tests {
    use super::{
        CRF, Curves, Point, ROWS, Verdict, bd_rate, bitrate, coded_bits, ivf_bytes, judge,
        parse_score, run_directory, with_streams,
    };

    #[test]
    fn each_run_has_its_own_directory_and_cleans_up_on_error() {
        let parent = crate::util::TestDir::new("splot-bd-rate", &[]);
        let first = run_directory(&parent).unwrap();
        let second = run_directory(&parent).unwrap();
        assert!(first != second && first.is_dir() && second.is_dir());
        let err = with_streams(&first, |dir| {
            let path = dir.join("bad.ivf");
            std::fs::write(&path, b"broken")?;
            super::payload(&path, (25, 1), 1, true)
        });
        assert!(err.is_err() && !first.join("streams").exists());
    }

    #[test]
    fn packet_bytes_include_hidden_frames_and_display_only_payload() {
        let fixture = include_bytes!(
            "../../tests/conformance/vectors/valid/syn-tip-seg-skip-globalmv-64x64.ivf"
        );
        let mut ivf = fixture.to_vec();
        let fps = (30000u32, 1001u32);
        ivf[6] = 36;
        ivf.splice(32..32, [55; 4]);
        ivf[16..20].copy_from_slice(&fps.0.to_le_bytes());
        ivf[20..24].copy_from_slice(&fps.1.to_le_bytes());
        let bytes = ivf_bytes(&ivf[..], fps, 3, true).unwrap();
        assert_eq!(bytes, 518 + 472 + 5);
        assert_eq!(bytes as usize, ivf.len() - 36 - 3 * 12);
        assert!((bitrate(bytes, fps, 3) - 79_600.0 / 1001.0).abs() < 1e-12);
        for n in 0..ivf.len() {
            assert!(ivf_bytes(&ivf[..n], fps, 3, true).is_err(), "{n}");
        }
        for (at, value) in [
            (0, 0),
            (4, 36 << 16 | 1),
            (4, 31 << 16),
            (8, 0),
            (12, 64 << 16),
            (12, 64),
            (16, 0),
            (20, 0),
            (24, 4),
            (36, 0),
            (36, u32::MAX),
        ] {
            let mut bad = ivf.clone();
            bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert!(ivf_bytes(&bad[..], fps, 3, true).is_err(), "{at}");
        }
        for frames in [0, 2, 4] {
            assert!(ivf_bytes(&ivf[..], fps, frames, true).is_err());
        }
        for rate in [(30, 1), (0, 1), (1, 0)] {
            assert!(ivf_bytes(&ivf[..], rate, 3, true).is_err());
        }
        let last_pts = ivf.len() - 5 - 8;
        ivf[last_pts] = 1;
        assert!(ivf_bytes(&ivf[..], fps, 3, true).is_err());
        assert_eq!(ivf_bytes(&ivf[..], fps, 3, false).unwrap(), bytes);
        let grouped = include_bytes!(
            "../../tests/conformance/vectors/valid/syn-frame-sef-families-64x64.ivf"
        );
        assert_eq!(ivf_bytes(&grouped[..], (30, 1), 4, false).unwrap(), 138);
        assert!(ivf_bytes(&grouped[..], (30, 1), 4, true).is_err());
        ivf.push(0);
        assert!(ivf_bytes(&ivf[..], fps, 3, false).is_err());
    }

    #[test]
    fn stats_give_coded_bits_and_the_score_gives_the_quality() {
        let csv = "frame,pts,qp,bits,psnr_y\n0,0,9,3000,20.0\n1,1,9,1000,inf\n";
        assert_eq!(coded_bits(csv).unwrap(), 4000);
        for bad in [
            "",
            "0,0,9,18446744073709551615\n1,1,9,1",
            "0,0,9",
            "0,0,9,x,1",
        ] {
            assert!(coded_bits(&format!("frame,pts,qp,bits\n{bad}\n")).is_err());
        }
        let score = parse_score("h\n17,30.0,40.0,42.0,20.0,28.0,inf\n").unwrap();
        assert_eq!(score, (17, [30.0, 32.75, 20.0, f64::INFINITY]));
        for csv in [
            "",
            "h\n",
            "h\n17,1,2,3,4,5",
            "h\n17,1,2,3,4,5,x",
            "h\nx,1,2,3,4,5,6",
            "h\n17,1,2,3,4,5,6,x",
        ] {
            assert_eq!(parse_score(csv), None, "{csv}");
        }
    }

    #[test]
    fn an_xpsnr_loss_fails_in_its_own_row_and_a_trailer_accepts_it() {
        type Head = fn(&str, &str) -> (f64, f64);
        let run = |head: Head, accept: &str| {
            let curve = |points: &[u32; 4], (rate, chroma): (f64, f64)| -> Vec<Point> {
                let point = |&p: &u32| {
                    let kbps = f64::from(if *points == CRF { 2000 / p } else { p });
                    let xpsnr = 10.0 * kbps.log10();
                    let psnr = if rate < 1.0 { xpsnr - 1.0 } else { xpsnr };
                    (kbps * rate, [xpsnr, xpsnr + chroma, psnr, 30.0])
                };
                points.iter().map(point).collect()
            };
            let curves: Vec<Curves> = ROWS
                .iter()
                .map(|(row, _, points, clips)| {
                    let sides =
                        |clip: &str| [(1.0, 0.0), head(row, clip)].map(|h| curve(points, h));
                    clips.iter().map(|((clip, ..), _)| sides(clip)).collect()
                })
                .collect();
            let (lines, detail) =
                judge(&curves, &[(accept.to_owned(), 0.6, String::new())]).unwrap();
            assert!(detail.contains("screen-two-pass-p10 | Scroll | head |"));
            assert!(detail.contains("two-pass-p8 | BlueSky | head |"));
            lines
                .iter()
                .filter(|l| matches!(l.4, Verdict::Accepted | Verdict::Fail))
                .map(|l| format!("{} {} {:?}", l.0, l.1, l.4))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let preset_8_loses: Head = |row, _| match row {
            "crf-p8" => (1.005, 0.0),
            _ => (0.99, 0.0),
        };
        let cases: [(Head, &str, &str); 10] = [
            (|_, _| (1.0, 0.0), "", ""),
            (|_, _| (0.99, 0.0), "", ""),
            (preset_8_loses, "", "crf-p8 mean Fail"),
            (
                |row, _| (if row == "two-pass-p8" { 1.015 } else { 1.0 }, 0.0),
                "",
                "two-pass-p8 mean Fail",
            ),
            (
                |row, _| match row {
                    "screen-two-pass-p10" => (0.9, 0.0),
                    _ => (1.0, 0.0),
                },
                "",
                "screen-two-pass-p10-error mean Fail",
            ),
            (preset_8_loses, "crf-p6", "crf-p8 mean Fail"),
            (preset_8_loses, "crf-p8", "crf-p8 mean Accepted"),
            (
                |row, clip| match (row, clip) {
                    ("crf-p8", "BlueSky") => (1.02, 0.0),
                    ("crf-p8", _) => (0.98, 0.0),
                    _ => (1.0, 0.0),
                },
                "",
                "crf-p8 BlueSky Fail",
            ),
            (
                |row, _| (1.0, if row == "screen-p9" { -0.5 } else { 0.0 }),
                "",
                "screen-p9 mean Fail",
            ),
            (
                |row, _| (if row == "cbr-p6" { 0.8 } else { 1.0 }, 0.0),
                "",
                "cbr-p6-error mean Fail",
            ),
        ];
        for (head, accept, expected) in cases {
            assert_eq!(run(head, accept), expected);
        }
    }

    #[test]
    fn incomplete_pairs_and_invalid_curves_fail() {
        let anchor = [(1.0, 30.0), (2.0, 33.0), (3.0, 36.0), (4.0, 39.0)];
        let pts: Vec<_> = anchor.map(|(r, q)| (r, [q; 4])).into();
        let mut curves: Vec<_> = ROWS
            .iter()
            .map(|r| vec![[pts.clone(), pts.clone()]; r.3.len()])
            .collect();
        assert_eq!(bd_rate(&anchor, &anchor), Some((0.0, 30.0, 39.0)));
        for point in [
            (0.0, 33.0),
            (3.5, 33.0),
            (2.0, 29.0),
            (1.0, 33.0),
            (f64::NAN, 33.0),
        ] {
            let mut bad = anchor;
            bad[1] = point;
            assert!(bd_rate(&anchor, &bad).is_none());
        }
        for shift in [4.0, 10.0] {
            assert!(bd_rate(&anchor, &anchor.map(|(r, q)| (r, q + shift))).is_none());
        }
        assert!(judge(&curves, &[]).is_ok());
        let mut shifted = curves.clone();
        let other = anchor.map(|(r, q)| (r, [q + 4.0; 4])).to_vec();
        shifted.last_mut().unwrap()[0] = [other.clone(), other];
        let error = judge(&shifted, &[]).unwrap_err();
        assert!(error.to_string().contains("vs one pass"), "{error}");
        curves.last_mut().unwrap()[0][1].pop();
        assert!(judge(&curves, &[]).is_err());
        curves.last_mut().unwrap().pop();
        assert!(judge(&curves, &[]).is_err());
        curves.pop();
        assert!(judge(&curves, &[]).is_err());
    }

    #[test]
    fn bd_rate_uses_the_common_range_even_for_close_points() {
        let close = [(150.0, 45.0), (165.0, 45.1), (180.0, 45.2), (205.0, 45.3)];
        let (delta, _, _) = bd_rate(&close, &close.map(|(r, q)| (0.99 * r, q))).unwrap();
        assert!((delta + 1.0).abs() < 1e-6, "{delta}%");
        let repeated = [(150.0, 45.0), (165.0, 48.0), (180.0, 52.0), (205.0, 52.0)];
        assert!(bd_rate(&close, &repeated).is_none());
        let exact = [close[0], close[1], close[2], (205.0, f64::INFINITY)];
        assert!(bd_rate(&close, &exact).is_none());
        let anchor = [(49.0, 18.0), (98.0, 22.6), (193.0, 39.7), (384.0, 48.6)];
        let test = [(49.0, 16.0), (98.0, 23.0), (193.0, 40.0), (384.0, 48.6)];
        let (delta, lo, hi) = bd_rate(&anchor, &test).unwrap();
        assert_eq!((lo, hi), (18.0, 48.6));
        assert!((delta + 0.803_603_005).abs() < 1e-6, "not PCHIP: {delta}%");
        let anchor = [(100.0, 30.0), (200.0, 33.0), (400.0, 36.0), (800.0, 39.0)];
        let (rate, _, _) = bd_rate(&anchor, &anchor.map(|(r, p)| (r * 0.9, p))).unwrap();
        assert!(
            (rate + 10.0).abs() < 1e-6 && bd_rate(&anchor, &[(1.0, 50.0), (2.0, 51.0)]).is_none()
        );
    }
}
