// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! BD-rate (`cargo xtask bd-rate`): the regression gate with `--base <rev>`, or one local clip.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, PoisonError};

use anyhow::{Context as _, Result, bail, ensure};

use crate::perf::{self, Accept, Verdict, accepted_pct, verdict};
use crate::util::{collect_files, ensure_dir, read_text, run_checked, write_bytes, ws_args};

const ACCEPT_KEY: &str = "Bd-Rate-Accept";
const CRF_LIMIT: f64 = 0.3;
const TARGET_LIMIT: f64 = 1.0;
const CLIP_LIMIT_FACTOR: f64 = 3.0;
const RATE_ERROR_LIMIT: f64 = 2.0;
/// The rise that curves without a BD-rate count as. Only a trailer with this rise accepts it.
const NO_BD_RATE: f64 = 100.0;

type Points = [u32; 5];
const CRF: Points = [28, 34, 40, 46, 52];
const SLOW_CRF: Points = [36, 40, 44, 48, 52];
const HD_KBPS: Points = [300, 600, 1200, 2400, 4800];

/// Name, uncompressed source file in `tests/conformance/aom-ctc.toml`, CRF values, and target
/// bitrates that the clip can reach. A clip without a file is made by [`scroll_y4m`].
type Clip = (&'static str, &'static str, Points, Points);
/// The cheap points of [`JOHNNY`]. One encode at preset 0 and 2400 kbit/s takes more than
/// 25 minutes of CPU time.
const JOHNNY_SLOW: Clip = (JOHNNY.0, JOHNNY.1, SLOW_CRF, [100, 150, 250, 400, 600]);
const JOHNNY: Clip = (
    "Johnny-720p",
    "Johnny_1280x720_60.y4m",
    CRF,
    [100, 200, 400, 800, 1600],
);
const BURN: Clip = (
    "ControlledBurn-720p",
    "ControlledBurn_1280x720p30_420.y4m",
    CRF,
    HD_KBPS,
);
const WIND: Clip = (
    "WestWindEasy-720p",
    "WestWindEasy_1280x720p30_420.y4m",
    CRF,
    [1000, 2000, 4000, 8000, 16000],
);
const DRIVE: Clip = (
    "DrivingPOV-720p-10bit",
    "DrivingPOV_1280x720p_5994_10bit_420.y4m",
    CRF,
    HD_KBPS,
);
const AREA: Clip = (
    "PedestrianArea-1080p",
    "PedestrianArea_1920x1080p25.y4m",
    CRF,
    HD_KBPS,
);
const NEON: Clip = (
    "Neon1224-4K-10bit",
    "Neon1224_3840x2160_2997fps.y4m",
    CRF,
    [1000, 2000, 4000, 8000, 16000],
);
const SCREEN: Clip = ("Screen-1080p", "SceneComposition_1.y4m", CRF, HD_KBPS);
const SCROLL: Clip = ("Scroll-720p", "", CRF, [750, 1500, 2500, 4000, 6000]);
const SCROLL_FRAMES: usize = 96;
const LONG: Clip = (
    "Long-352x288",
    "synthetic-long.y4m",
    CRF,
    [60, 120, 200, 320, 480],
);
const LONG_FRAMES: usize = 260;

type Clips = &'static [(Clip, usize)];
/// Clips with their frame counts for each preset. The clips have 130 frames, more than the 120 of
/// a default GOP. Preset 0 is too slow for that: it codes a key frame and 32 frames, the longest
/// mini-GOP.
const PRESETS: [Clips; 11] = [
    &[(JOHNNY_SLOW, 33)],
    &[(JOHNNY, 130)],
    &[(JOHNNY, 130)],
    &[(JOHNNY, 130), (BURN, 130)],
    &[(JOHNNY, 130), (BURN, 130)],
    MEDIUM,
    MEDIUM,
    MEDIUM,
    &[(JOHNNY, 130), (BURN, 130), (DRIVE, 130), (AREA, 130)],
    FAST,
    FAST,
];
const MEDIUM: Clips = &[(JOHNNY, 130), (BURN, 130), (DRIVE, 130)];
const FAST: Clips = &[
    (JOHNNY, 130),
    (BURN, 130),
    (WIND, 130),
    (DRIVE, 130),
    (AREA, 130),
    (NEON, 130),
];
/// Modes that every preset has: name and `splot encode` flags.
const MODES: [(&str, &str); 3] = [
    ("crf", "--crf"),
    ("vbr", "--rc vbr --bitrate"),
    ("cbr", "--rc cbr --bitrate"),
];
/// Rows of one preset: name, preset index, `splot encode` flags and clips.
const EXTRA: [(&str, u8, &str, Clips); 7] = [
    (
        "two-pass-p8",
        8,
        "--preset 8 --rc vbr --two-pass --bitrate",
        PRESETS[8],
    ),
    ("screen-p9", 9, "--preset 9 --crf", &[(SCREEN, 130)]),
    (
        "screen-vbr-p8",
        8,
        "--preset 8 --content screen --rc vbr --bitrate",
        &[(SCREEN, 130)],
    ),
    (
        "screen-two-pass-p8",
        8,
        "--preset 8 --content screen --rc vbr --two-pass --bitrate",
        &[(SCREEN, 130)],
    ),
    (
        "screen-vbr-p10",
        10,
        "--preset 10 --content screen --rc vbr --bitrate",
        &[(SCROLL, SCROLL_FRAMES)],
    ),
    (
        "screen-two-pass-p10",
        10,
        "--preset 10 --content screen --rc vbr --two-pass --bitrate",
        &[(SCROLL, SCROLL_FRAMES)],
    ),
    (
        "long-vbr-p6",
        6,
        "--preset 6 --rc vbr --bitrate",
        &[(LONG, LONG_FRAMES)],
    ),
];

const PRESET_WEIGHTS: [u64; 11] = [2120, 235, 178, 140, 85, 53, 45, 35, 16, 12, 10];
const POINT_WEIGHTS: [u64; 5] = [4, 6, 9, 14, 22];

/// Name, preset index, `splot encode` flags before the operating point, and clips with their frame counts.
struct Row {
    name: String,
    preset: u8,
    flags: String,
    clips: Clips,
}

impl Row {
    fn has_target(&self) -> bool {
        self.flags.ends_with("--bitrate")
    }

    fn points(&self, clip: &Clip) -> Points {
        if self.has_target() { clip.3 } else { clip.2 }
    }

    fn weight(&self, clip: &Clip, frames: usize, point_index: usize) -> u64 {
        let mode = match (self.name.starts_with("screen-"), self.flags.as_str()) {
            (true, f) if f.contains("--two-pass") => 35,
            (true, f) if f.contains("--rc vbr") => 25,
            (true, _) => 30,
            (false, f) if f.contains("--two-pass") => 17,
            (false, f) if f.contains("--rc cbr") => 16,
            (false, f) if f.contains("--rc vbr") => 14,
            (false, _) => 10,
        };
        let clip_w = match clip.0 {
            "Johnny-720p" | "Scroll-720p" => 10,
            "WestWindEasy-720p" => 20,
            "ControlledBurn-720p" => 22,
            "PedestrianArea-1080p" | "Screen-1080p" => 25,
            "Neon1224-4K-10bit" => 90,
            _ => 15,
        };
        let dear = if self.has_target() {
            point_index
        } else {
            CRF.len() - 1 - point_index
        };
        let preset_w = PRESET_WEIGHTS[usize::from(self.preset)];
        (preset_w * mode * clip_w * frames as u64 * POINT_WEIGHTS[dear] / 100_000).max(1)
    }
}

/// Every preset in every mode, then the rows of one preset.
fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for (preset, clips) in PRESETS.into_iter().enumerate() {
        for (mode, flags) in MODES {
            rows.push(Row {
                name: format!("{mode}-p{preset}"),
                preset: preset as u8,
                flags: format!("--preset {preset} {flags}"),
                clips,
            });
        }
    }
    rows.extend(EXTRA.map(|(name, preset, flags, clips)| Row {
        name: name.to_owned(),
        preset,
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
    let mut out = b"YUV4MPEG2 W1280 H720 F30:1 Ip A1:1 C420jpeg\n".to_vec();
    for t in 0..SCROLL_FRAMES {
        out.extend_from_slice(b"FRAME\n");
        for (step, color) in [(1, 1), (2, 3), (2, 5)] {
            for y in (0..720).step_by(step) {
                let sy = y + t.saturating_sub(16) * 3;
                for x in (0..1280).step_by(step) {
                    let tile = if y < 48 {
                        x / 16
                    } else if x >= 960 {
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
    /// Clip pool to encode (`hd` for non-4K clips, `4k` for 4K clips); all clips by default.
    #[arg(long, requires = "base", conflicts_with = "points", value_enum)]
    pub(crate) pool: Option<ClipPool>,
    /// Encode only the head side when cached base points are merged by the verdict job.
    #[arg(long, requires = "shard", conflicts_with = "points")]
    pub(crate) head_only: bool,
    /// Part of the encodes to run, `2/3` for the second of three. It writes the points and does not judge them.
    #[arg(long, requires = "base", conflicts_with = "points", value_parser = parse_shard)]
    pub(crate) shard: Option<Shard>,
    /// Judge the `points.csv` of each directory in this one, and encode nothing.
    #[arg(long, requires = "base")]
    pub(crate) points: Option<PathBuf>,
    /// Write the validated head points as `base` points CSV for the next commit's cache.
    #[arg(long, requires = "points")]
    pub(crate) write_base_points: Option<PathBuf>,
}

/// Clip resolution pool so 4K clips are only restored by the 4K shards.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipPool {
    Hd,
    #[value(name = "4k")]
    Uhd,
}

impl ClipPool {
    fn matches(self, clip: &Clip) -> bool {
        let is_4k = clip.1.contains("_3840x2160_");
        matches!((self, is_4k), (Self::Uhd, true) | (Self::Hd, false))
    }
}

/// Part of the encodes, from 1, and the number of parts.
type Shard = (usize, usize);

fn parse_shard(value: &str) -> Result<Shard> {
    let shard = value
        .split_once('/')
        .and_then(|(part, of)| Some((part.parse().ok()?, of.parse().ok()?)));
    shard
        .filter(|(part, of)| (1..=*of).contains(part))
        .with_context(|| format!("`{value}` is not a part such as 2/3"))
}

/// Sorts weighted items heaviest-first and keeps those placed in `shard` by LPT bin-packing.
fn select_shard<T>(mut items: Vec<(u64, T)>, shard: Option<Shard>) -> Vec<(u64, T)> {
    items.sort_by_key(|item| std::cmp::Reverse(item.0));
    let Some((part, of)) = shard else {
        return items;
    };
    let mut loads = vec![0u64; of];
    let mut chosen = Vec::new();
    for (weight, item) in items {
        let bin = (0..of).min_by_key(|&i| loads[i]).unwrap_or(0);
        loads[bin] = loads[bin].saturating_add(weight);
        if bin + 1 == part {
            chosen.push((weight, item));
        }
    }
    chosen
}

/// Worker threads for one encode: single-threaded when many points fill all cores, wider for
/// dominant points or the final tail so no core sits idle.
fn task_threads(
    weight: u64,
    total_weight: u64,
    remaining: usize,
    free: usize,
    cpus: usize,
) -> usize {
    let by_weight = (weight.saturating_mul(cpus as u64)).div_ceil(total_weight.max(1)) as usize;
    let by_tail = if remaining < free {
        free / remaining.max(1)
    } else {
        1
    };
    by_weight.max(by_tail).clamp(1, cpus)
}

/// Rewrites validated `head` CSV lines to `base` lines for caching across commits.
fn head_to_base_csv(csv: &str) -> String {
    let mut out = format!("{CSV_HEADER}\n");
    for line in csv.lines() {
        let mut fields: Vec<_> = line.split(',').collect();
        if fields.get(2).copied() == Some("head") {
            fields[2] = "base";
            out.push_str(&fields.join(","));
            out.push('\n');
        }
    }
    out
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
            let (frames, quality) = score(&splot, &clip, &ivf, 1)?;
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

/// Fails when head has a worse XPSNR BD-rate or target accuracy than `rev`. With a shard it only
/// writes its points, and a run with `points` judges the points of all shards.
fn run_gate(root: &Path, rev: &str, options: &BdRateOptions) -> Result<()> {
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
    let (csv, (sha, accepts)) = if let Some(dir) = &options.points {
        let mut csv = String::new();
        for file in collect_files(dir, &["csv"])? {
            for line in read_text(&file)?.lines().skip(1) {
                csv.push_str(line);
                csv.push('\n');
            }
        }
        (csv, perf::accepted_since(root, rev, ACCEPT_KEY, &names)?)
    } else {
        let head = options.head_bin.clone().map_or_else(
            || crate::conformance::build_splot_binary(root, &["--release"]),
            Ok,
        )?;
        if options.head_only {
            let _ = measure(root, &rows, None, &head, options.pool, options.shard)?;
            return Ok(());
        }
        let base_bin = options.base_bin.as_deref();
        let base = perf::Base::new(root, rev, base_bin, &head, ACCEPT_KEY, &names)?;
        let csv = measure(
            root,
            &rows,
            Some(&base.bin),
            &head,
            options.pool,
            options.shard,
        )?;
        (csv, (base.sha, base.accepts))
    };
    if options.shard.is_some() {
        return Ok(());
    }
    let curves = curves(&rows, &csv)?;
    if let Some(path) = &options.write_base_points {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_dir(parent)?;
        }
        write_bytes(path, head_to_base_csv(&csv))?;
    }

    let (lines, detail) = judge(&rows, &curves, &accepts)?;
    let mut summary = format!(
        "### XPSNR BD-rate: head vs base `{}`\n\n| Row | Clip | Result | Limit | Verdict | PSNR BD-rate, not judged |\n|---|---|---|---:|---|---|\n",
        &sha[..sha.len().min(12)]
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
    for (row, pct, reason) in &accepts {
        let _ = writeln!(summary, "\n{ACCEPT_KEY}: {row} +{pct}% {reason}");
    }
    summary.push_str(&detail);
    println!("{summary}");
    let _ = write!(
        summary,
        "\n<details><summary>Bitrate and quality of each point</summary>\n\n~~~csv\n{CSV_HEADER}\n{csv}~~~\n\n</details>\n"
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

const CSV_HEADER: &str = "row,clip,side,point,frames,fps_num,fps_den,payload_bytes,coded_bits,kbps,error_pct,abs_error_pct,xpsnr_y,xpsnr_611,psnr_y,psnr_611";

/// Encodes each point of `rows`, or those of one pool/shard, with the configured binaries, and
/// returns a CSV line for each. Points run concurrently across a runner's cores with an adaptive
/// per-encode thread budget so every core stays saturated without blowing up tail latency.
fn measure(
    root: &Path,
    rows: &[Row],
    base: Option<&Path>,
    head: &Path,
    pool: Option<ClipPool>,
    shard: Option<Shard>,
) -> Result<String> {
    let cpus = std::thread::available_parallelism()?.get().max(1);
    let mut encodes = Vec::new();
    for row in rows {
        for &(clip, frames) in row.clips {
            if !pool.is_none_or(|p| p.matches(&clip)) {
                continue;
            }
            for (i, point) in row.points(&clip).into_iter().enumerate() {
                let weight = row.weight(&clip, frames, i);
                if let Some(bin) = base {
                    encodes.push((weight, (row, clip, frames, point, "base", bin)));
                }
                encodes.push((weight, (row, clip, frames, point, "head", head)));
            }
        }
    }
    let selected = select_shard(encodes, shard);
    let results = run_directory(&root.join("target/bd-rate"))?;
    let csv = with_streams(&results, |work| {
        let clips = root.join("target/ctc-clips");
        let mut files: BTreeSet<_> = selected.iter().map(|(_, (_, clip, ..))| clip.1).collect();
        let scroll = work.join("scroll.y4m");
        if files.remove(SCROLL.1) {
            write_bytes(&scroll, scroll_y4m())?;
        }
        let long = work.join("long.y4m");
        if files.remove(LONG.1) {
            write_bytes(
                &long,
                crate::encode_perf::synthetic_y4m(352, 288, LONG_FRAMES),
            )?;
        }
        if !files.is_empty() {
            perf::fetch_streams(root, "aom-ctc", &clips, files)?;
        }
        let lines = run_pool(
            selected,
            cpus,
            |(row, clip, frames, point, side, bin), threads| {
                let source = if clip == SCROLL {
                    scroll.clone()
                } else if clip == LONG {
                    long.clone()
                } else {
                    clips.join(clip.1)
                };
                let (name, flags, clip_name) = (&row.name, &row.flags, clip.0);
                let output = work.join(format!("{side}-{name}-{clip_name}-{point}.ivf"));
                let flags = format!(
                    "encode --threads {threads} --stats --progress off --limit {frames} {flags} {point} -o"
                );
                let args = ws_args(&flags, &[output.as_os_str(), source.as_os_str()]);
                let stats = run_checked(bin, None, &[], args)?.stdout;
                let coded = coded_bits(&String::from_utf8(stats)?)
                    .with_context(|| format!("--stats of {}", output.display()))?;
                let (num, den) = y4m_frame_rate(&source)?;
                let bytes = payload(&output, (num, den), frames, true)?;
                let kbps = bitrate(bytes, (num, den), frames);
                let (count, [xy, xyuv, y, yuv]) = score(head, &source, &output, threads)?;
                let _ = std::fs::remove_file(&output);
                ensure!(
                    count == frames,
                    "{} has {count} displayed frames, expected {frames}",
                    output.display()
                );
                let errors = if row.has_target() {
                    let error = error_pct(kbps, point);
                    format!("{error},{}", error.abs())
                } else {
                    ",".to_owned()
                };
                Ok(format!(
                    "{name},{clip_name},{side},{point},{frames},{num},{den},{bytes},{coded},{kbps},{errors},{xy},{xyuv},{y},{yuv}\n"
                ))
            },
        )?;
        Ok(lines.concat())
    })?;
    let path = results.join("points.csv");
    write_bytes(&path, format!("{CSV_HEADER}\n{csv}"))?;
    println!("BD-rate points in {}\n{CSV_HEADER}\n{csv}", path.display());
    Ok(csv)
}

/// Runs weighted tasks in parallel within a `cpus`-thread budget, returning results in input order.
fn run_pool<T: Send, R: Send>(
    tasks: Vec<(u64, T)>,
    cpus: usize,
    run: impl Fn(T, usize) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    struct State<T, R> {
        queue: VecDeque<(usize, u64, T)>,
        free: usize,
        out: Vec<(usize, R)>,
        err: Option<anyhow::Error>,
    }
    let cpus = cpus.max(1);
    let total_weight: u64 = tasks.iter().map(|t| t.0).sum::<u64>().max(1);
    let workers = cpus.min(tasks.len());
    let queue = tasks
        .into_iter()
        .enumerate()
        .map(|(i, (w, t))| (i, w, t))
        .collect();
    let state = Mutex::new(State {
        queue,
        free: cpus,
        out: Vec::new(),
        err: None,
    });
    let ready = Condvar::new();
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let (idx, task, threads) = {
                        let mut st = lock();
                        loop {
                            if st.err.is_some() {
                                return;
                            }
                            let Some(&(_, weight, _)) = st.queue.front() else {
                                return;
                            };
                            let want =
                                task_threads(weight, total_weight, st.queue.len(), st.free, cpus);
                            if st.free >= want {
                                let Some((idx, _, task)) = st.queue.pop_front() else {
                                    return;
                                };
                                st.free -= want;
                                break (idx, task, want);
                            }
                            st = ready.wait(st).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    let result = run(task, threads);
                    let mut st = lock();
                    st.free += threads;
                    match result {
                        Ok(value) => st.out.push((idx, value)),
                        Err(err) => {
                            st.err.get_or_insert(err);
                        }
                    }
                    ready.notify_all();
                }
            });
        }
    });
    let mut st = state.into_inner().unwrap_or_else(PoisonError::into_inner);
    if let Some(err) = st.err {
        return Err(err);
    }
    st.out.sort_by_key(|(idx, _)| *idx);
    Ok(st.out.into_iter().map(|(_, value)| value).collect())
}

/// Reads the curves of each row from the lines of [`measure`]. Each point must be there once.
fn curves(rows: &[Row], csv: &str) -> Result<Vec<Curves>> {
    let mut points = BTreeMap::new();
    for line in csv.lines() {
        let fields: Vec<_> = line.split(',').collect();
        let [row, clip, side, point, .., kbps, _, _, xy, xyuv, y, yuv] = fields[..] else {
            bail!("`{line}` is not a BD-rate point");
        };
        let values = [kbps, xy, xyuv, y, yuv].map(str::parse::<f64>);
        let [Ok(kbps), Ok(xy), Ok(xyuv), Ok(y), Ok(yuv)] = values else {
            bail!("`{line}` has a value that is not a number");
        };
        let id = [row, clip, side, point].join(",");
        let first = points.insert(id, (kbps, [xy, xyuv, y, yuv])).is_none();
        ensure!(first, "`{line}` repeats a BD-rate point");
    }
    let mut curve = |row: &Row, clip: &Clip, side: &str| -> Result<Vec<Point>> {
        let ids = row
            .points(clip)
            .map(|point| format!("{},{},{side},{point}", row.name, clip.0));
        ids.iter()
            .map(|id| {
                points
                    .remove(id)
                    .with_context(|| format!("no BD-rate point {id}"))
            })
            .collect()
    };
    rows.iter()
        .map(|row| {
            let clips = row.clips.iter();
            clips
                .map(|(clip, _)| Ok([curve(row, clip, "base")?, curve(row, clip, "head")?]))
                .collect()
        })
        .collect()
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
fn score(splot: &Path, source: &Path, stream: &Path, threads: usize) -> Result<(usize, Quality)> {
    let threads = threads.max(1).to_string();
    let mut decoder = Command::new(splot)
        .args([
            "decode",
            "--threads",
            &threads,
            "--output-format",
            "y4m",
            "-o",
            "-",
        ])
        .arg(stream)
        .stdout(Stdio::piped())
        .spawn()?;
    let pictures = decoder.stdout.take().context("the decoder has no output")?;
    let compared = Command::new(splot)
        .arg("xpsnr")
        .arg(source)
        .arg("/dev/stdin")
        .stdin(pictures)
        .stderr(Stdio::inherit())
        .output()?;
    let decoded = decoder.wait()?;
    ensure!(
        decoded.success() && compared.status.success(),
        "scoring {} failed: decode {decoded}, xpsnr {}",
        stream.display(),
        compared.status
    );
    parse_score(&String::from_utf8(compared.stdout)?)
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
        let (mut abs_errors, mut signed_errors, mut worst_clip) = ([0.0; 2], [0.0; 2], 0.0f64);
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
            let (mut peak, mut clip_abs) = ([0.0f64; 2], [0.0f64; 2]);
            for (side, name) in ["base", "head"].into_iter().enumerate() {
                if has_target {
                    for (p, target) in pair[side].iter().zip(points) {
                        let signed = error_pct(p.0, target);
                        let abs = signed.abs();
                        peak[side] = peak[side].max(abs);
                        clip_abs[side] += abs;
                        abs_errors[side] += abs;
                        signed_errors[side] += signed;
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
            if has_target {
                worst_clip = worst_clip
                    .max((clip_abs[1] - clip_abs[0]) / points.len() as f64)
                    .max(peak[1] - peak[0]);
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
            let count = (curves.len() * CRF.len()) as f64;
            let ([base, head], [base_s, head_s]) = (
                abs_errors.map(|s| s / count),
                signed_errors.map(|s| s / count),
            );
            let delta = (head - base)
                .max(head_s.abs() - base_s.abs())
                .max(worst_clip / CLIP_LIMIT_FACTOR);
            let result = format!(
                "{base:.3}% → {head:.3}% from the target (signed {base_s:+.3}% → {head_s:+.3}%)"
            );
            push(
                error_row(row),
                "mean",
                result,
                delta,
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
        CRF, Clip, ClipPool, Curves, Point, Points, Verdict, bd_rate, bitrate, coded_bits, curves,
        head_to_base_csv, ivf_bytes, judge, parse_score, parse_shard, rows, run_directory,
        run_pool, select_shard, task_threads, with_streams,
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
            assert!(detail.contains("screen-two-pass-p8 | Screen-1080p | head |"));
            assert!(detail.contains("screen-two-pass-p10 | Scroll-720p | head |"));
            assert!(detail.contains("two-pass-p8 | Johnny-720p | head |"));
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
            ("crf-p8", "Johnny-720p") => (1.0, 90.0),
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
                    ("crf-p8", "Johnny-720p") => (1.02, 0.0),
                    ("crf-p8", _) => (0.98, 0.0),
                    _ => (1.0, 0.0),
                },
                "",
                "crf-p8 Johnny-720p Fail",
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
                "crf-p8 Johnny-720p Fail, crf-p8 mean Accepted",
            ),
            (
                no_common_range,
                "crf-p8 +100",
                "crf-p8 Johnny-720p Accepted, crf-p8 mean Accepted",
            ),
        ];
        for (head, accept, expected) in cases {
            assert_eq!(run(head, accept), expected);
        }
    }

    #[test]
    fn ci_runs_each_part_of_each_row_once() {
        let ci = include_str!("../../.github/workflows/ci.yml");
        let (_, jobs) = ci.split_once("        part: [").unwrap();
        let (jobs, _) = jobs.split_once(']').unwrap();
        let jobs: Vec<_> = jobs
            .split(',')
            .filter_map(|job| job.trim().split_once(' '))
            .map(|(pool, shard)| {
                let pool = match pool {
                    "hd" => ClipPool::Hd,
                    "4k" => ClipPool::Uhd,
                    other => panic!("unknown BD-rate pool `{other}`"),
                };
                (pool, parse_shard(shard).unwrap())
            })
            .collect();
        let all_rows = rows();
        let mut expected = std::collections::BTreeSet::new();
        for row in &all_rows {
            for &(clip, _) in row.clips {
                for point in row.points(&clip) {
                    assert!(expected.insert((row.name.clone(), clip.0, point)));
                }
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for (pool, shard) in jobs {
            let mut items = Vec::new();
            for row in &all_rows {
                for &(clip, frames) in row.clips {
                    if !pool.matches(&clip) {
                        continue;
                    }
                    for (i, point) in row.points(&clip).into_iter().enumerate() {
                        items.push((
                            row.weight(&clip, frames, i),
                            (row.name.clone(), clip.0, point),
                        ));
                    }
                }
            }
            for (_, key) in select_shard(items, Some(shard)) {
                assert!(seen.insert(key.clone()), "duplicate CI point {key:?}");
            }
        }
        assert_eq!(seen, expected);
    }

    #[test]
    fn shards_balance_weights_and_pool_scales_threads() {
        let items: Vec<_> = [100u64, 90, 80, 70, 60, 50, 40, 30, 20, 10]
            .into_iter()
            .enumerate()
            .map(|(i, w)| (w, i))
            .collect();
        let loads: Vec<u64> = (1..=3)
            .map(|p| {
                select_shard(items.clone(), Some((p, 3)))
                    .into_iter()
                    .map(|(w, _)| w)
                    .sum()
            })
            .collect();
        assert_eq!(loads.iter().sum::<u64>(), 550);
        assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 20);
        assert_eq!(select_shard(items, Some((1, 1))).len(), 10);
        for bad in ["", "1", "0/3", "4/3", "1/0", "a/3"] {
            assert!(parse_shard(bad).is_err(), "{bad}");
        }
        assert_eq!(task_threads(200, 1600, 10, 4, 4), 1);
        assert_eq!(task_threads(700, 1600, 10, 4, 4), 2);
        assert_eq!(task_threads(1150, 1600, 10, 4, 4), 3);
        assert_eq!(task_threads(100, 1600, 1, 4, 4), 4);
        let out = run_pool(vec![(100, 10), (50, 20), (10, 30)], 4, |v, t| Ok((v, t))).unwrap();
        assert_eq!(
            out.iter().map(|&(v, _)| v).collect::<Vec<_>>(),
            [10, 20, 30]
        );
        assert!(out.iter().all(|&(_, t)| (1..=4).contains(&t)));
        let err = run_pool(vec![(50, true), (50, false)], 2, |fail, _| {
            if fail {
                anyhow::bail!("boom")
            }
            Ok(())
        });
        assert!(err.is_err());
    }

    #[test]
    fn curves_need_each_point_of_the_shards_once() {
        let rows = &rows()[3..4];
        let (clip, _) = rows[0].clips[0];
        let line = |side: &str, point: u32| {
            let id = format!("{},{},{side},{point}", rows[0].name, clip.0);
            format!("{id},33,60,1,9,72,{point}.5,,,30,31,32,inf\n")
        };
        let base: String = CRF.map(|point| line("base", point)).concat();
        let head: String = CRF.map(|point| line("head", point)).concat();
        let cached = head_to_base_csv(&format!("{base}{head}"));
        let cached_base = cached.split_once('\n').map_or("", |(_, body)| body);
        assert_eq!(cached_base, base);
        let all = curves(rows, &format!("{head}{cached_base}")).unwrap();
        assert_eq!(all[0][0][0], all[0][0][1]);
        assert_eq!(all[0][0][0][1], (34.5, [30.0, 31.0, 32.0, f64::INFINITY]));
        for bad in [
            base.clone(),
            format!("{base}{head}{}", line("head", CRF[0])),
            format!("{base}{head}x\n"),
            format!("{base}{}", head.replace(",30,", ",x,")),
        ] {
            assert!(curves(rows, &bad).is_err(), "{bad}");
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

    #[test]
    fn rate_error_and_chroma_failure_gates_trip_without_mean_masking() {
        type Synth = fn(&str, usize, usize, u32) -> (f64, super::Quality);
        fn q(y: f64, yuv: f64) -> super::Quality {
            [y, yuv, y, yuv]
        }
        let rows: Vec<_> = rows().into_iter().filter(|r| r.name == "vbr-p8").collect();
        let make = |f: Synth| -> Vec<Curves> {
            let row = &rows[0];
            vec![
                row.clips
                    .iter()
                    .map(|(clip, _)| {
                        [0usize, 1].map(|side| {
                            row.points(clip)
                                .into_iter()
                                .enumerate()
                                .map(|(pi, t)| {
                                    let (scale, q) = f(clip.0, side, pi, t);
                                    (f64::from(t) * scale, q)
                                })
                                .collect()
                        })
                    })
                    .collect(),
            ]
        };
        let fail_labels = |curves: Vec<Curves>| -> Vec<String> {
            judge(&rows, &curves, &[])
                .unwrap()
                .0
                .into_iter()
                .filter(|l| l.4 == Verdict::Fail)
                .map(|l| format!("{} {}", l.0, l.1))
                .collect()
        };
        let outlier_curves = make(|clip, side, pi, t| {
            let scale = match (side, clip, pi) {
                (0, "Johnny-720p" | "ControlledBurn-720p" | "DrivingPOV-720p-10bit", _) => 1.02,
                (1, "PedestrianArea-1080p", 4) => 1.08,
                _ => 1.0,
            };
            let y = 10.0 * (f64::from(t) * scale).log10();
            (scale, q(y, y))
        });
        assert_eq!(fail_labels(outlier_curves), ["vbr-p8-error mean"]);

        let signed_shift = make(|clip, side, _, t| {
            let scale = match (side, clip) {
                (0, "Johnny-720p" | "ControlledBurn-720p") => 0.96,
                (0, _) => 1.04,
                (1, _) => 1.045,
                _ => 1.0,
            };
            let y = 10.0 * (f64::from(t) * scale).log10();
            (scale, q(y, y))
        });
        assert_eq!(fail_labels(signed_shift), ["vbr-p8-error mean"]);

        let same_target_diff_achieved = make(|_, side, _, t| {
            let scale = if side == 1 { 0.85 } else { 1.0 };
            let y = 10.0 * (f64::from(t) * scale).log10();
            (scale, q(y, y))
        });
        assert_eq!(
            fail_labels(same_target_diff_achieved),
            ["vbr-p8-error mean"]
        );

        for chroma in [
            make(|_, side, pi, t| {
                let y = 10.0 * f64::from(t).log10();
                let yuv = if side == 1 && pi == 3 {
                    10.0 * f64::from(t / 2).log10()
                } else {
                    y
                };
                (1.0, q(y, yuv))
            }),
            make(|_, side, pi, t| {
                let y = 10.0 * f64::from(t).log10();
                let yuv = if side == 1 && pi == 2 { f64::NAN } else { y };
                (1.0, q(y, yuv))
            }),
        ] {
            let fails = fail_labels(chroma);
            assert!(fails.contains(&"vbr-p8 mean".to_owned()), "{fails:?}");
        }
    }
}
