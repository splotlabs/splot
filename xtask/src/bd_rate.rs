// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! BD-rate (`cargo xtask bd-rate`): the regression gate with `--base <rev>`, or one local clip.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::BufRead as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::perf::{self, Accept, Verdict, accepted_pct, verdict};
use crate::util::{ensure_dir, read_bytes, run_checked, write_bytes, ws_args};

const ACCEPT_KEY: &str = "Bd-Rate-Accept";
const CRF_LIMIT: f64 = 0.3;
const TARGET_LIMIT: f64 = 1.0;
const CLIP_LIMIT_FACTOR: f64 = 3.0;
const RATE_ERROR_LIMIT: f64 = 2.0;

/// Name, EwoutH sample, and `splot encode` flags.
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

const CRF: [u32; 4] = [22, 30, 38, 46];
const KBPS: [u32; 4] = [250, 500, 1000, 2000];

/// Name, `splot encode` flags before the operating point, operating points, and clips with
/// their frame counts.
type Row = (
    &'static str,
    &'static str,
    [u32; 4],
    &'static [(Clip, usize)],
);
const ROWS: [Row; 7] = [
    (
        "crf-p6",
        "--preset 6 --crf",
        CRF,
        &[(SKY, 17), (PEOPLE, 33), (SHORE, 17)],
    ),
    (
        "cbr-p6",
        "--preset 6 --rc cbr --bitrate",
        KBPS,
        &[(DRIVE, 17), (PEOPLE, 33)],
    ),
    (
        "vbr-p8",
        "--preset 8 --rc vbr --bitrate",
        KBPS,
        &[(SKY, 33), (DRIVE, 33)],
    ),
    ("crf-p8", "--preset 8 --crf", CRF, &[(SKY, 33), (DRIVE, 33)]),
    ("screen-p9", "--preset 9 --crf", CRF, &[(SCREEN, 5)]),
    (
        "crf-p10",
        "--preset 10 --crf",
        CRF,
        &[(SKY, 65), (PEOPLE, 65), (DRIVE, 65)],
    ),
    (
        "vbr-p10",
        "--preset 10 --rc vbr --bitrate",
        KBPS,
        &[(DRIVE, 33)],
    ),
];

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
    let source = y4m_luma(&read_bytes(&clip)?, options.frames)?;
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
    let mut curves = Vec::new();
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
            let bytes = std::fs::metadata(&ivf)?.len();
            let decoded = run_checked(
                &splot,
                None,
                &[],
                ws_args("decode -o -", &[ivf.as_os_str()]),
            )
            .with_context(|| format!("decode of {} failed", ivf.display()))?;
            let psnr = luma_psnr(&source, &y4m_luma(&decoded.stdout, options.frames)?)?;
            let kbits = bytes as f64 * 8.0 / 1000.0 / source.3.len() as f64;
            println!("{name:<6} qp {qp:>3}: {kbits:>9.2} kbit/frame  Y-PSNR {psnr:>6.2}");
            points.push((kbits, psnr));
        }
        curves.push(points);
    }
    let rate = bd_rate(&curves[1], &curves[0])
        .context("Use four distinct PSNR values on each curve and a common PSNR interval.")?;
    println!("BD-rate splot vs anchor (luma): {rate:+.2}%");
    Ok(())
}

/// Bitrate in kb/s, then PSNR-Y and 6:1:1 PSNR in dB.
type Point = (f64, [f64; 2]);
/// Base and head points of each clip of one row.
type Curves = Vec<[Vec<Point>; 2]>;

/// Fails when head has a worse BD-rate or target accuracy than `rev`. The encoder is
/// deterministic, so each point runs once and equal streams give exactly 0.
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
    let work = root.join("target/bd-rate/gate");
    ensure_dir(&work)?;

    let streams = root.join("target/perf-streams");
    perf::fetch_streams(root, &streams, CLIPS.map(|(_, sample, _)| sample))?;
    let source = |sample: &str| work.join(sample).with_extension("y4m");
    parallel(jobs, &CLIPS, |(_, sample, _)| {
        let flags = format!("decode --output-format y4m --limit {SOURCE_FRAMES} -o");
        let paths = [source(sample), streams.join(sample)];
        let args = ws_args(&flags, &[paths[0].as_os_str(), paths[1].as_os_str()]);
        run_checked(&base.bin, None, &[], args)
    })?;

    let mut encodes = Vec::new();
    for (row, flags, points, clips) in &ROWS {
        for &((clip, sample, clip_flags), frames) in *clips {
            for (side, bin) in [("base", &base.bin), ("head", &head)] {
                encodes.extend(points.map(|point| {
                    let output = work.join(format!("{side}-{row}-{clip}-{point}.ivf"));
                    let flags = format!(
                        "encode --threads 1 --stats --progress off --limit {frames} {clip_flags} {flags} {point} -o"
                    );
                    (bin, flags, output, source(sample), frames)
                }));
            }
        }
    }
    let points = parallel(jobs, &encodes, |(bin, flags, output, source, frames)| {
        let args = ws_args(flags, &[output.as_os_str(), source.as_os_str()]);
        let stats = run_checked(bin, None, &[], args)?.stdout;
        parse_stats(&String::from_utf8(stats)?, y4m_frame_rate(source)?, *frames)
            .with_context(|| format!("--stats of {}", output.display()))
    })?;
    let mut points = points.chunks(CRF.len()).map(<[Point]>::to_vec);
    let mut next = || points.next().context("an encode is missing");
    let curves: Vec<Curves> = ROWS
        .iter()
        .map(|row| row.3.iter().map(|_| Ok([next()?, next()?])).collect())
        .collect::<Result<_>>()?;

    let lines = judge(&curves, &base.accepts)?;
    let mut summary = format!(
        "### BD-rate: head vs base `{}`\n\n| Row | Clip | Result | Limit | Verdict |\n|---|---|---|---:|---|\n",
        &base.sha[..base.sha.len().min(12)]
    );
    for (row, clip, result, limit, verdict) in &lines {
        let _ = writeln!(
            summary,
            "| {row} | {clip} | {result} | {limit:.2}% | {verdict:?} |"
        );
        if *verdict == Verdict::Fail {
            println!("::error::bd-rate {row} {clip}: {result}, limit {limit:.2}%");
        }
    }
    for (row, pct, reason) in &base.accepts {
        let _ = writeln!(summary, "\n{ACCEPT_KEY}: {row} +{pct}% {reason}");
    }
    summary.push_str("\n<details><summary>Bitrate and PSNR of each point</summary>\n\n| Row | Clip | Point | kb/s | PSNR-Y | PSNR 6:1:1 |\n|---|---|---:|---:|---:|---:|\n");
    for ((row, _, points, clips), curves) in ROWS.iter().zip(&curves) {
        for (((clip, ..), _), [base, head]) in clips.iter().zip(curves) {
            for (point, (b, h)) in points.iter().zip(base.iter().zip(head)) {
                let _ = writeln!(
                    summary,
                    "| {row} | {clip} | {point} | {:.1} → {:.1} | {:.2} → {:.2} | {:.2} → {:.2} |",
                    b.0, h.0, b.1[0], h.1[0], b.1[1], h.1[1]
                );
            }
        }
    }
    summary.push_str("\n</details>\n");
    println!("{summary}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        write_bytes(Path::new(&path), &summary).context("failed to write GITHUB_STEP_SUMMARY")?;
    }
    let comparison = std::process::Command::new("python3")
        .arg(root.join("scripts/check-rate-study.py"))
        .args([&base.bin, &head, &streams, &work])
        .status()?;
    if !comparison.success() {
        bail!("the rate control comparison failed");
    }
    if !options.report_only && lines.iter().any(|l| l.4 == Verdict::Fail) {
        bail!(
            "BD-rate or target accuracy is worse than the limit; see the table, or add a `{ACCEPT_KEY}: <row> +X% <reason>` trailer"
        );
    }
    Ok(())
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

fn y4m_frame_rate(path: &Path) -> Result<f64> {
    let mut header = String::new();
    std::io::BufReader::new(std::fs::File::open(path)?).read_line(&mut header)?;
    let rate = header.split_whitespace().find_map(|f| f.strip_prefix('F'));
    let (num, den) = rate
        .and_then(|f| f.split_once(':'))
        .with_context(|| format!("{} has no Y4M frame rate", path.display()))?;
    Ok(num.parse::<f64>()? / den.parse::<f64>()?)
}

/// Reads the `--stats` CSV. The PSNR of a clip comes from its mean squared error.
fn parse_stats(csv: &str, frame_rate: f64, frames: usize) -> Result<Point> {
    let (mut bits, mut noise, mut count) = (0.0, [0.0; 3], 0);
    for line in csv.lines().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        let [_, _, _, frame_bits, planes @ ..] = fields.as_slice() else {
            bail!("unexpected line {line}");
        };
        if planes.len() != noise.len() {
            bail!("unexpected line {line}");
        }
        bits += frame_bits.parse::<f64>()?;
        for (sum, psnr) in noise.iter_mut().zip(planes) {
            *sum += 10f64.powf(-psnr.parse::<f64>()? / 10.0);
        }
        count += 1;
    }
    if count != frames {
        bail!("{count} frames, expected {frames}");
    }
    let [y, u, v] = noise.map(|sum| -10.0 * (sum / frames as f64).log10());
    let kbps = bits * frame_rate / frames as f64 / 1000.0;
    Ok((kbps, [y, (6.0 * y + u + v) / 8.0]))
}

/// Row, clip, result, limit, and verdict.
type Line = (String, &'static str, String, f64, Verdict);

fn error_row(row: &str) -> String {
    format!("{row}-error")
}

/// Judges the clips and the mean of each row, and the bitrate error of the rows with a target.
fn judge(curves: &[Curves], accepts: &[Accept]) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    for ((row, _, points, clips), curves) in ROWS.iter().zip(curves) {
        let has_target = *points == KBPS;
        let limit = if has_target { TARGET_LIMIT } else { CRF_LIMIT };
        let mut push = |row: String, clip: &'static str, result, delta, limit: f64| {
            let effective = limit.max(accepted_pct(accepts, &row));
            let verdict = verdict(delta, limit, effective);
            lines.push((row, clip, result, effective, verdict));
        };
        let mut push_rates = |clip: &'static str, [y, yuv]: [f64; 2], limit| {
            let result = format!("{y:+.3}% Y, {yuv:+.3}% 6:1:1");
            push((*row).to_owned(), clip, result, y.max(yuv), limit);
        };
        let mut mean = [0.0; 2];
        for (((clip, ..), _), [base, head]) in clips.iter().zip(curves) {
            let mut rates = [0.0; 2];
            for (plane, rate) in rates.iter_mut().enumerate() {
                let curve = |points: &[Point]| -> Vec<(f64, f64)> {
                    points.iter().map(|p| (p.0, p.1[plane])).collect()
                };
                *rate = bd_rate(&curve(base), &curve(head)).with_context(|| {
                    format!("{row} {clip}: the curves need four finite, distinct PSNR values and a common range")
                })?;
                mean[plane] += *rate / clips.len() as f64;
            }
            if clips.len() > 1 {
                push_rates(clip, rates, limit * CLIP_LIMIT_FACTOR);
            }
        }
        push_rates("mean", mean, limit);
        if has_target {
            let error = |side: usize| {
                let errors = curves.iter().flat_map(|clip| {
                    let targets = points.iter().map(|&target| f64::from(target));
                    clip[side]
                        .iter()
                        .zip(targets)
                        .map(|(p, t)| (p.0 / t - 1.0).abs())
                });
                errors.sum::<f64>() * 100.0 / (curves.len() * points.len()) as f64
            };
            let (base, head) = (error(0), error(1));
            let result = format!("{base:.1}% → {head:.1}% from the target");
            push(
                error_row(row),
                "mean",
                result,
                head - base,
                RATE_ERROR_LIMIT,
            );
        }
    }
    Ok(lines)
}

fn run_directory(parent: &Path) -> Result<PathBuf> {
    ensure_dir(parent)?;
    let pid = std::process::id();
    for n in 0usize.. {
        let path = parent.join(if n == 0 {
            format!("run-{pid}")
        } else {
            format!("run-{pid}-{n}")
        });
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

type Luma = (usize, usize, u16, Vec<Vec<u16>>);

fn y4m_luma(data: &[u8], limit: usize) -> Result<Luma> {
    let header_end = data
        .iter()
        .position(|&b| b == b'\n')
        .context("Y4M header has no newline")?;
    let header = std::str::from_utf8(&data[..header_end]).context("Y4M header is not UTF-8")?;
    let field = |tag: &str| header.split_whitespace().find_map(|f| f.strip_prefix(tag));
    let (width, height): (usize, usize) = (
        field("W").context("Y4M W")?.parse()?,
        field("H").context("Y4M H")?.parse()?,
    );
    let colour = field("C")
        .or_else(|| field("XYSCSS="))
        .map(str::to_ascii_lowercase);
    let bytes: usize = match colour.as_deref() {
        None | Some("420" | "420jpeg" | "420mpeg2" | "420paldv") => 1,
        Some("420p10") => 2,
        Some(c) => bail!("bd-rate measures 8-bit and 10-bit 4:2:0 clips only, not {c}"),
    };
    let too_large = || anyhow::anyhow!("Y4M frame size {width}x{height} overflows");
    let luma_bytes = width
        .checked_mul(height)
        .and_then(|s| s.checked_mul(bytes))
        .ok_or_else(too_large)?;
    let frame = width
        .div_ceil(2)
        .checked_mul(height.div_ceil(2))
        .and_then(|c| c.checked_mul(2 * bytes))
        .and_then(|c| c.checked_add(luma_bytes))
        .ok_or_else(too_large)?;
    let (mut pos, mut planes) = (header_end + 1, Vec::new());
    while planes.len() < limit && pos < data.len() {
        pos += data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .context("Y4M frame header has no newline")?
            + 1;
        let luma = pos
            .checked_add(luma_bytes)
            .and_then(|end| data.get(pos..end))
            .context("Y4M frame is truncated")?;
        planes.push(if bytes == 1 {
            luma.iter().map(|&b| u16::from(b)).collect()
        } else {
            luma.chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect()
        });
        pos = pos.saturating_add(frame);
    }
    if planes.is_empty() {
        bail!("Y4M clip has no frames");
    }
    Ok((width, height, if bytes == 1 { 255 } else { 1023 }, planes))
}

fn luma_psnr(source: &Luma, decoded: &Luma) -> Result<f64> {
    if (decoded.0, decoded.1, decoded.2) != (source.0, source.1, source.2) {
        bail!("decoded stream size/bit-depth mismatch");
    }
    if decoded.3.len() < source.3.len() {
        bail!("decoded stream has fewer frames than source");
    }
    let peak = f64::from(source.2).powi(2);
    let sum: f64 = source
        .3
        .iter()
        .zip(&decoded.3)
        .map(|(src, out)| {
            let sse: u64 = src
                .iter()
                .zip(out)
                .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
                .sum();
            let mse = sse as f64 / (source.0 * source.1) as f64;
            if mse == 0.0 {
                100.0
            } else {
                10.0 * (peak / mse).log10()
            }
        })
        .sum();
    Ok(sum / source.3.len() as f64)
}

fn bd_rate(anchor: &[(f64, f64)], test: &[(f64, f64)]) -> Option<f64> {
    let range = |pts: &[(f64, f64)]| {
        pts.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, p)| {
            (lo.min(p), hi.max(p))
        })
    };
    let ((lo_a, hi_a), (lo_t, hi_t)) = (range(anchor), range(test));
    let (lo, hi) = (lo_a.max(lo_t), hi_a.min(hi_t));
    if hi <= lo {
        return None;
    }
    let center = lo.midpoint(hi);
    let mean = |pts: &[(f64, f64)], min: f64, max: f64| -> Option<f64> {
        let scale = (center - min).max(max - center);
        let [constant, _, quadratic, _] = cubic_fit(pts, center, scale)?;
        let radius = (hi - lo) / (2.0 * scale);
        Some(constant + quadratic * radius.powi(2) / 3.0)
    };
    let rate = (mean(test, lo_t, hi_t)? - mean(anchor, lo_a, hi_a)?).exp_m1() * 100.0;
    rate.is_finite().then_some(rate)
}

fn cubic_fit(points: &[(f64, f64)], center: f64, scale: f64) -> Option<[f64; 4]> {
    let mut m = [[0.0f64; 5]; 4];
    for &(rate, quality) in points {
        let p = (quality - center) / scale;
        let y = rate.ln();
        for (i, row) in m.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().take(4).enumerate() {
                *cell += p.powi((i + j) as i32);
            }
            row[4] += y * p.powi(i as i32);
        }
    }
    for col in 0..4 {
        let pivot = (col..4).max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs()))?;
        m.swap(col, pivot);
        if m[col][col].abs() < 1e-12 {
            return None;
        }
        for row in 0..4 {
            if row != col {
                let (factor, pivot_row) = (m[row][col] / m[col][col], m[col]);
                for (cell, &p) in m[row].iter_mut().zip(&pivot_row) {
                    *cell -= factor * p;
                }
            }
        }
    }
    Some([0, 1, 2, 3].map(|i| m[i][4] / m[i][i]))
}

#[cfg(test)]
mod tests {
    use super::{
        CRF, Curves, Point, ROWS, Verdict, bd_rate, judge, luma_psnr, parse_stats, run_directory,
        y4m_luma,
    };

    fn y4m(colour: &str, (w, h): (usize, usize), frames: usize, bytes: usize) -> Vec<u8> {
        let mut data = format!("YUV4MPEG2 W{w} H{h} F25:1 C{colour}\n").into_bytes();
        let chroma = 2 * w.div_ceil(2) * h.div_ceil(2);
        for f in 0..frames {
            data.extend_from_slice(b"FRAME\n");
            for s in (0..w * h)
                .map(|k| (f * 100 + k) as u16)
                .chain(core::iter::repeat_n(7, chroma))
            {
                data.extend_from_slice(&s.to_le_bytes()[..bytes]);
            }
        }
        data
    }

    #[test]
    fn run_dir_y4m_psnr() {
        let parent = std::env::temp_dir().join(format!("splot-bd-rate-{}", std::process::id()));
        let first = run_directory(&parent).unwrap();
        let second = run_directory(&parent).unwrap();
        assert!(first != second && first.is_dir() && second.is_dir());
        std::fs::remove_dir_all(&parent).unwrap();
        let clip = y4m("420p10", (3, 3), 2, 2);
        let source = y4m_luma(&clip, 8).unwrap();
        let planes = vec![(0..9).collect::<Vec<u16>>(), (100..109).collect()];
        assert_eq!(source, (3, 3, 1023, planes));
        let mut decoded = source.clone();
        decoded.3.iter_mut().for_each(|p| p[4] += 10);
        let expected = 10.0 * (1023.0_f64.powi(2) * 9.0 / 100.0).log10();
        assert!((luma_psnr(&source, &decoded).unwrap() - expected).abs() < 1e-9);
        for (c, b) in [("420p12", 2), ("422", 1), ("420p9", 2)] {
            assert!(y4m_luma(&y4m(c, (3, 3), 1, b), 8).is_err());
        }
        let mut cut = y4m("420p10", (3, 3), 1, 2);
        cut.truncate(cut.iter().rposition(|&b| b == b'\n').unwrap() + 2);
        assert!(y4m_luma(&cut, 8).is_err());
        let ext = String::from_utf8(clip)
            .unwrap()
            .replacen(" C420p10", " XYSCSS=420P10", 1);
        assert_eq!(y4m_luma(ext.as_bytes(), 8).unwrap().3, source.3);
        let paldv = y4m_luma(&y4m("420paldv", (3, 3), 2, 1), 8).unwrap();
        assert_eq!(paldv, (3, 3, 255, source.3));
    }

    #[test]
    fn stats_give_the_bitrate_and_the_psnr_of_the_mean_error() {
        let header = "frame,pts,qp,bits,psnr_y,psnr_u,psnr_v\n";
        let csv = format!("{header}0,0,9,3000,20.0,30.0,40.0\n1,1,9,1000,inf,30.0,40.0\n");
        let (kbps, [y, yuv]) = parse_stats(&csv, 25.0, 2).unwrap();
        assert!((kbps - 50.0).abs() < 1e-9);
        let expected = 20.0 + 10.0 * 2f64.log10();
        assert!((y - expected).abs() < 1e-9);
        assert!((yuv - (6.0 * expected + 70.0) / 8.0).abs() < 1e-9);
        for (csv, frames) in [
            (csv.as_str(), 3),
            ("h\n0,0,9,3000,20.0", 1),
            ("h\n0,0,9,x,1,1,1", 1),
        ] {
            assert!(parse_stats(csv, 25.0, frames).is_err(), "{csv}");
        }
    }

    #[test]
    fn a_loss_fails_in_its_own_row_and_a_trailer_accepts_it() {
        type Head = fn(&str, &str) -> (f64, f64);
        let run = |head: Head, accept: &str| {
            let curve = |points: &[u32; 4], (rate, chroma): (f64, f64)| -> Vec<Point> {
                let point = |&p: &u32| {
                    let kbps = f64::from(if *points == CRF { 2000 / p } else { p });
                    let psnr = 10.0 * kbps.log10();
                    (kbps * rate, [psnr, psnr + chroma])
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
            let lines = judge(&curves, &[(accept.to_owned(), 0.6, String::new())]).unwrap();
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
        let cases: [(Head, &str, &str); 8] = [
            (|_, _| (1.0, 0.0), "", ""),
            (|_, _| (0.99, 0.0), "", ""),
            (preset_8_loses, "", "crf-p8 mean Fail"),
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
    fn bd_rate_uses_the_common_range_even_for_close_points() {
        let close = [(150.0, 45.0), (165.0, 45.1), (180.0, 45.2), (205.0, 45.3)];
        let delta = bd_rate(&close, &close.map(|(r, q)| (0.99 * r, q))).unwrap();
        assert!((delta + 1.0).abs() < 1e-6, "{delta}%");
        let repeated = [(150.0, 45.0), (165.0, 48.0), (180.0, 52.0), (205.0, 52.0)];
        assert!(bd_rate(&close, &repeated).is_none());
        let exact = [close[0], close[1], close[2], (205.0, f64::INFINITY)];
        assert!(bd_rate(&close, &exact).is_none());
        let anchor = [0.0, 1.0, 2.0, 3.0].map(|x: f64| (x.exp(), x));
        let test = [1.0, 2.0, 3.0, 4.0].map(|x: f64| ((x + 0.03 * (x - 2.0).powi(2)).exp(), x));
        assert!((bd_rate(&anchor, &test).unwrap() - 0.01_f64.exp_m1() * 100.0).abs() < 1e-6);
        let anchor = [(100.0, 30.0), (200.0, 33.0), (400.0, 36.0), (800.0, 39.0)];
        let rate = bd_rate(&anchor, &anchor.map(|(r, p)| (r * 0.9, p))).unwrap();
        assert!(
            (rate + 10.0).abs() < 1e-6 && bd_rate(&anchor, &[(1.0, 50.0), (2.0, 51.0)]).is_none()
        );
    }
}
