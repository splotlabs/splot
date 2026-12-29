// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! BD-rate (`cargo xtask bd-rate`): the regression gate with `--base <rev>`, or one local clip.

use std::collections::BTreeSet;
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
/// The rise that curves without a BD-rate count as. Only a trailer with this rise accepts it.
const NO_BD_RATE: f64 = 100.0;

type Points = [u32; 5];
const CRF: Points = [20, 28, 36, 44, 52];
const KBPS: Points = [250, 500, 1000, 2000, 4000];

/// Name, source file, optional resize flags for preparing a matching scoring source, and target
/// bitrates that the clip can reach. A clip without a file is made by [`scroll_y4m`].
type Clip = (&'static str, &'static str, &'static str, Points);
const HALF: &str = "--resize-denominator 16";
const SKY: Clip = ("BlueSky", "BlueSky_360p25_v2_qp110_130f.ivf", "", KBPS);
const HALF_SKY: Clip = ("BlueSky-half", SKY.1, HALF, [60, 120, 250, 500, 1000]);
const PEOPLE: Clip = (
    "FourPeople",
    "FourPeople_480x270_60_qp110_130f.ivf",
    "",
    [125, 250, 500, 1000, 1500],
);
const HALF_PEOPLE: Clip = ("FourPeople-half", PEOPLE.1, HALF, [60, 100, 180, 300, 500]);
const SHORE: Clip = (
    "Bayshore",
    "Vertical_Bayshore_270x480_2997_qp110_130f.ivf",
    "",
    KBPS,
);
const DRIVE: Clip = (
    "DrivingPOV-10bit",
    "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf",
    HALF,
    KBPS,
);
const SCREEN: Clip = (
    "Screen",
    "SceneComposition_1_screen_qp135_130f.ivf",
    "",
    KBPS,
);
const SOURCE_FRAMES: usize = 130;
const SCROLL: Clip = ("Scroll", "", "", [48, 96, 192, 288, 384]);
const SCROLL_FRAMES: usize = 96;

type Clips = &'static [(Clip, usize)];
/// Clips with their frame counts for each preset. A slow preset has fewer frames, so that each CI
/// job of the gate stays well below its limit of ten minutes.
const PRESETS: [Clips; 11] = [
    &[(HALF_SKY, 17), (HALF_PEOPLE, 33)],
    &[(SKY, 17), (PEOPLE, 33)],
    &[(SKY, 33), (PEOPLE, 33), (SHORE, 33)],
    &[(SKY, 33), (PEOPLE, 33), (SHORE, 33), (DRIVE, 33)],
    &[(SKY, 49), (PEOPLE, 49), (SHORE, 49), (DRIVE, 49)],
    &[(SKY, 33), (PEOPLE, 33), (SHORE, 33), (DRIVE, 17)],
    &[(SKY, 33), (PEOPLE, 33), (SHORE, 33), (DRIVE, 33)],
    &[(SKY, 65), (PEOPLE, 65), (SHORE, 65), (DRIVE, 65)],
    &[(SKY, 81), (PEOPLE, 81), (SHORE, 81), (DRIVE, 81)],
    &[(SKY, 130), (PEOPLE, 130), (SHORE, 130), (DRIVE, 130)],
    &[(SKY, 130), (PEOPLE, 130), (SHORE, 130), (DRIVE, 130)],
];
/// Modes that every preset has: name and `splot encode` flags.
const MODES: [(&str, &str); 3] = [
    ("crf", "--crf"),
    ("vbr", "--rc vbr --bitrate"),
    ("cbr", "--rc cbr --bitrate"),
];
/// Rows of one preset: name, `splot encode` flags and clips.
const EXTRA: [(&str, &str, Clips); 4] = [
    (
        "two-pass-p8",
        "--preset 8 --rc vbr --two-pass --bitrate",
        PRESETS[8],
    ),
    ("screen-p9", "--preset 9 --crf", &[(SCREEN, 5)]),
    (
        "screen-vbr-p10",
        "--preset 10 --content screen --rc vbr --bitrate",
        &[(SCROLL, SCROLL_FRAMES)],
    ),
    (
        "screen-two-pass-p10",
        "--preset 10 --content screen --rc vbr --two-pass --bitrate",
        &[(SCROLL, SCROLL_FRAMES)],
    ),
];

/// Name, `splot encode` flags before the operating point, and clips with their frame counts.
struct Row {
    name: String,
    flags: String,
    clips: Clips,
}

impl Row {
    fn has_target(&self) -> bool {
        self.flags.ends_with("--bitrate")
    }

    fn points(&self, clip: &Clip) -> Points {
        if self.has_target() { clip.3 } else { CRF }
    }
}

/// Every preset in every mode, then the rows of one preset.
fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for (preset, clips) in PRESETS.into_iter().enumerate() {
        for (mode, flags) in MODES {
            rows.push(Row {
                name: format!("{mode}-p{preset}"),
                flags: format!("--preset {preset} {flags}"),
                clips,
            });
        }
    }
    rows.extend(EXTRA.map(|(name, flags, clips)| Row {
        name: name.to_owned(),
        flags: flags.to_owned(),
        clips,
    }));
    rows
}

/// Whether `selector` is the name of the row or the end of it: `p9` selects each row of preset 9.
fn selects(selector: &str, row: &str) -> bool {
    row == selector
        || row
            .strip_suffix(selector)
            .is_some_and(|start| start.ends_with('-'))
}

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
    /// Rows that the gate runs: `crf-p0`, or `p9` for each row of preset 9; all by default.
    #[arg(long, requires = "base", value_delimiter = ',')]
    pub(crate) rows: Vec<String>,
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
    let mut rows = rows();
    let names: Vec<String> = rows
        .iter()
        .flat_map(|row| [row.name.clone(), error_row(&row.name)])
        .collect();
    if !options.rows.is_empty() {
        for selector in &options.rows {
            let known = rows.iter().any(|row| selects(selector, &row.name));
            ensure!(known, "no BD-rate row ends with `{selector}`");
        }
        rows.retain(|row| options.rows.iter().any(|s| selects(s, &row.name)));
    }
    let base_bin = options.base_bin.as_deref();
    let base = perf::Base::new(root, rev, base_bin, &head, ACCEPT_KEY, &names)?;
    let jobs = options
        .jobs
        .map_or_else(std::thread::available_parallelism, Ok)?;
    let results = run_directory(&root.join("target/bd-rate"))?;
    let (points, csv) = with_streams(&results, |work| {
        let streams = root.join("target/perf-streams");
        let used = rows.iter().flat_map(|row| row.clips).map(|(clip, _)| *clip);
        let clips: BTreeSet<Clip> = used.filter(|clip| *clip != SCROLL).collect();
        let samples: BTreeSet<_> = clips.iter().map(|clip| clip.1).collect();
        perf::fetch_streams(root, &streams, samples)?;
        let source = |clip: &str| work.join(clip).with_extension("y4m");
        parallel(jobs, &Vec::from_iter(clips), |(clip, sample, resize, _)| {
            let y4m = source(clip);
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

        write_bytes(&source(SCROLL.0), scroll_y4m())?;
        let mut encodes = Vec::new();
        for row in &rows {
            let (name, flags) = (&row.name, &row.flags);
            for &(clip, frames) in row.clips {
                let (points, clip) = (row.points(&clip), clip.0);
                for (side, bin) in [("base", &base.bin), ("head", &head)] {
                    encodes.extend(points.map(|point| {
                        let output = work.join(format!("{side}-{name}-{clip}-{point}.ivf"));
                        let flags = format!(
                            "encode --threads 1 --stats --progress off --limit {frames} {flags} {point} -o"
                        );
                        let id = format!("{name},{clip},{side},{point}");
                        let target = row.has_target().then_some(point);
                        (bin, flags, output, source(clip), frames, id, target)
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
    let curves: Vec<Curves> = rows
        .iter()
        .map(|row| row.clips.iter().map(|_| Ok([next()?, next()?])).collect())
        .collect::<Result<_>>()?;

    let (lines, detail) = judge(&rows, &curves, &base.accepts)?;
    let mut summary = format!(
        "### XPSNR BD-rate: head vs base `{}`\n\n| Row | Clip | Result | Limit | Verdict | PSNR BD-rate, not judged |\n|---|---|---|---:|---|---|\n",
        &base.sha[..base.sha.len().min(12)]
    );
    for (row, clip, result, limit, verdict, psnr) in &lines {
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
    summary.push_str(&detail);
    println!("{summary}");
    let _ = write!(
        summary,
        "\n<details><summary>Bitrate and quality of each point</summary>\n\n~~~csv\n{csv}~~~\n\n</details>\n"
    );
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        write_bytes(Path::new(&path), &summary).context("failed to write GITHUB_STEP_SUMMARY")?;
    }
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

/// BD-rates and common XPSNR ranges. A BD-rate needs strictly monotone finite points and a common
/// range of at least 50%, or equal points.
fn compare(base: &[Point], head: &[Point]) -> ([Option<f64>; 4], String) {
    let mut ranges = Vec::new();
    let rates = [0, 1, 2, 3].map(|quality| {
        let measured = plane_bd_rate(base, head, quality);
        ranges.push(match measured {
            Some((_, lo, hi)) => format!("{lo:.3}–{hi:.3}"),
            None if base == head => "equal points".to_owned(),
            None => "none".to_owned(),
        });
        measured.map_or((base == head).then_some(0.0), |(pct, ..)| Some(pct))
    });
    (rates, ranges[..2].join(" / "))
}

/// Judges each row against its base. The difference between one and two passes is diagnostic.
fn judge(rows: &[Row], all: &[Curves], accepts: &[Accept]) -> Result<(Vec<Line>, String)> {
    ensure!(all.len() == rows.len(), "incomplete BD-rate matrix");
    let mut lines = Vec::new();
    let mut detail = String::from(
        "\n| Row | Clip | Common XPSNR dB, Y / 6:1:1 | Peak absolute target error, base → head |\n|---|---|---|---|\n",
    );
    let mut modes = String::from(
        "\n### Two passes vs one, diagnostic\n\n| Row | Clip | Binary | XPSNR-Y | XPSNR 6:1:1 | Common dB, Y / 6:1:1 |\n|---|---|---|---|---|---|\n",
    );
    for (case, curves) in rows.iter().zip(all) {
        let (row, clips) = (&case.name, case.clips);
        ensure!(curves.len() == clips.len(), "{row} is missing a clip pair");
        let has_target = case.has_target();
        let one_pass = case.flags.replace("--two-pass ", "");
        let mut others = rows.iter().zip(all);
        let single =
            others.find(|(r, _)| one_pass != case.flags && r.flags == one_pass && r.clips == clips);
        let limit = if has_target { TARGET_LIMIT } else { CRF_LIMIT };
        let mut push = |row: String, clip: &'static str, result, delta, limit: f64, psnr| {
            let effective = limit.max(accepted_pct(accepts, &row));
            let verdict = verdict(delta, limit, effective);
            lines.push((row, clip, result, effective, verdict, psnr));
        };
        let mut push_rates = |clip: &'static str, rates: [Option<f64>; 4], limit| {
            let [y, yuv, psnr_y, psnr_yuv] = rates.map(|rate| rate.unwrap_or(NO_BD_RATE));
            let [result, psnr] = [(y, yuv), (psnr_y, psnr_yuv)]
                .map(|(y, yuv)| format!("{y:+.3}% Y, {yuv:+.3}% 6:1:1"));
            push(row.clone(), clip, result, y.max(yuv), limit, psnr);
        };
        let mut measured = [const { Vec::new() }; 4];
        let mut errors = [0.0; 2];
        for (i, ((clip, _), pair)) in clips.iter().zip(curves).enumerate() {
            let (points, clip) = (case.points(clip), clip.0);
            ensure!(
                pair.iter().all(|side| side.len() == points.len()),
                "{row} {clip} is missing a point"
            );
            let (rates, ranges) = compare(&pair[0], &pair[1]);
            for (all, rate) in measured.iter_mut().zip(rates) {
                all.extend(rate);
            }
            if clips.len() > 1 {
                push_rates(clip, rates, limit * CLIP_LIMIT_FACTOR);
            }
            let mut peak = [0.0f64; 2];
            for (side, name) in ["base", "head"].into_iter().enumerate() {
                if has_target {
                    for (p, target) in pair[side].iter().zip(points) {
                        let error = error_pct(p.0, target).abs();
                        peak[side] = peak[side].max(error);
                        errors[side] += error;
                    }
                }
                if let Some((_, single)) = single {
                    let one = single.get(i).context("missing one-pass clip")?;
                    let (rates, common) = compare(&one[side], &pair[side]);
                    let [y, yuv, ..] = rates.map(|rate| rate.unwrap_or(f64::NAN));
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
        let mean = measured
            .map(|all| (!all.is_empty()).then(|| all.iter().sum::<f64>() / all.len() as f64));
        push_rates("mean", mean, limit);
        if has_target {
            let [base, head] = errors.map(|sum| sum / (curves.len() * CRF.len()) as f64);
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
    let center = lo.midpoint(hi);
    let mean = |pts: &[(f64, f64)], min: f64, max: f64| -> Option<f64> {
        let scale = (center - min).max(max - center);
        let [constant, _, quadratic, _] = cubic_fit(pts, center, scale)?;
        let radius = (hi - lo) / (2.0 * scale);
        Some(constant + quadratic * radius.powi(2) / 3.0)
    };
    let rate = (mean(test, lo_t, hi_t)? - mean(anchor, lo_a, hi_a)?).exp_m1() * 100.0;
    rate.is_finite().then_some((rate, lo, hi))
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
        CRF, Clip, Curves, Point, Points, Verdict, bd_rate, bitrate, coded_bits, ivf_bytes, judge,
        parse_score, rows, run_directory, selects, with_streams,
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
            let curve = |points: Points, (rate, chroma): (f64, f64)| -> Vec<Point> {
                let point = |p: u32| {
                    let kbps = f64::from(if points == CRF { 2000 / p } else { p });
                    let xpsnr = 10.0 * kbps.log10();
                    let psnr = if rate < 1.0 { xpsnr - 1.0 } else { xpsnr };
                    (kbps * rate, [xpsnr, xpsnr + chroma, psnr, 30.0])
                };
                points.map(point).to_vec()
            };
            let rows = rows();
            let curves: Vec<Curves> = rows
                .iter()
                .map(|row| {
                    let sides = |clip: &Clip| {
                        [(1.0, 0.0), head(&row.name, clip.0)].map(|h| curve(row.points(clip), h))
                    };
                    row.clips.iter().map(|(clip, _)| sides(clip)).collect()
                })
                .collect();
            let (accept, pct) = accept.split_once(" +").unwrap_or((accept, "0.6"));
            let accepts = [(accept.to_owned(), pct.parse().unwrap(), String::new())];
            let (lines, detail) = judge(&rows, &curves, &accepts).unwrap();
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
        let no_common_range: Head = |row, clip| match (row, clip) {
            ("crf-p8", "BlueSky") => (1.0, 90.0),
            ("crf-p8", _) => (1.005, 0.0),
            _ => (1.0, 0.0),
        };
        let cases: [(Head, &str, &str); 12] = [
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
            (
                no_common_range,
                "crf-p8",
                "crf-p8 BlueSky Fail, crf-p8 mean Accepted",
            ),
            (
                no_common_range,
                "crf-p8 +100",
                "crf-p8 BlueSky Accepted, crf-p8 mean Accepted",
            ),
        ];
        for (head, accept, expected) in cases {
            assert_eq!(run(head, accept), expected);
        }
    }

    #[test]
    fn ci_runs_each_row_once() {
        let ci = include_str!("../../.github/workflows/ci.yml");
        let (_, jobs) = ci.split_once("        rows: [").unwrap();
        let (jobs, _) = jobs.split_once(']').unwrap();
        for row in rows() {
            let runs = jobs.split(',').filter(|job| selects(job.trim(), &row.name));
            assert_eq!(runs.count(), 1, "{}", row.name);
        }
    }

    #[test]
    fn incomplete_pairs_and_invalid_curves_fail() {
        let anchor = [(1.0, 30.0), (2.0, 33.0), (3.0, 36.0), (4.0, 39.0)];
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
        let rows = &rows()[..2];
        let points = vec![(1.0, [30.0; 4]); CRF.len()];
        let mut curves: Vec<_> = rows
            .iter()
            .map(|row| vec![[points.clone(), points.clone()]; row.clips.len()])
            .collect();
        let (lines, _) = judge(rows, &curves, &[]).unwrap();
        assert!(
            lines.iter().all(|line| line.4 == Verdict::Ok),
            "equal points"
        );
        curves[1][0][1].pop();
        assert!(judge(rows, &curves, &[]).is_err());
        curves[1].pop();
        assert!(judge(rows, &curves, &[]).is_err());
        curves.pop();
        assert!(judge(rows, &curves, &[]).is_err());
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
        let anchor = [0.0, 1.0, 2.0, 3.0].map(|x: f64| (x.exp(), x));
        let test = [1.0, 2.0, 3.0, 4.0].map(|x: f64| ((x + 0.03 * (x - 2.0).powi(2)).exp(), x));
        let (delta, lo, hi) = bd_rate(&anchor, &test).unwrap();
        assert_eq!((lo, hi), (1.0, 3.0));
        assert!((delta - 0.01_f64.exp_m1() * 100.0).abs() < 1e-6);
        let anchor = [(100.0, 30.0), (200.0, 33.0), (400.0, 36.0), (800.0, 39.0)];
        let (rate, _, _) = bd_rate(&anchor, &anchor.map(|(r, p)| (r * 0.9, p))).unwrap();
        assert!(
            (rate + 10.0).abs() < 1e-6 && bd_rate(&anchor, &[(1.0, 50.0), (2.0, 51.0)]).is_none()
        );
    }
}
