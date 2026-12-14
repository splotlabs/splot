// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode instruction-count gate (`cargo xtask perf --base <rev>`).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::util::{ensure_dir, run_git, write_bytes};

const STREAMS: [(&str, &str, u32); 5] = [
    ("DOTA2", "DOTA2_1920x1080_60_8bit_420_qp135_130f.ivf", 20),
    (
        "RitualDance",
        "RitualDance_1920x1080_60fps_10bit_420_qp135_600f.ivf",
        16,
    ),
    (
        "Slides1",
        "Slides1_1920x1080_30fps_8bit_420_screen_qp135_130f.ivf",
        16,
    ),
    (
        "Noise_Ocean",
        "Noise_Ocean_1920x1080_60fps_qp135_130f.ivf",
        16,
    ),
    (
        "old_town_cross",
        "old_town_cross_1080p50_tiles4x2_qp135_500f.ivf",
        10,
    ),
];
const RUNS: usize = 3;
const STREAM_FAIL_PCT: f64 = 0.10;
const NOISE_FACTOR: f64 = 5.0;
const TOTAL_FAIL_PCT: f64 = 0.05;
const WARN_PCT: f64 = 0.03;

/// Options of `cargo xtask perf`.
#[derive(clap::Args, Debug)]
pub(crate) struct PerfOptions {
    /// Base revision, for example `HEAD^1` or `origin/main`.
    #[arg(long)]
    pub(crate) base: String,
    /// Base `splot` binary; used when the file exists, else the base is built.
    #[arg(long)]
    pub(crate) base_bin: Option<PathBuf>,
    /// Directory of the sample streams; missing streams are downloaded.
    #[arg(long, default_value = "target/perf-streams")]
    pub(crate) streams: PathBuf,
    /// Print the table but never fail.
    #[arg(long)]
    pub(crate) report_only: bool,
}

/// Returns `(DYNAMORIO_HOME, drrun)` when both exist.
pub(crate) fn dynamorio() -> Option<(PathBuf, PathBuf)> {
    let home = PathBuf::from(std::env::var_os("DYNAMORIO_HOME")?);
    let drrun = home.join("bin64/drrun");
    (drrun.is_file() && home.join("cmake").is_dir()).then_some((home, drrun))
}

/// Builds the counting client in `xtask/perf-client` against `home` and returns its library path.
pub(crate) fn build_client(root: &Path, home: &Path, build: &Path) -> Result<PathBuf> {
    let mut configure = Command::new("cmake");
    configure
        .arg("-S")
        .arg(root.join("xtask/perf-client"))
        .arg("-B")
        .arg(build)
        .arg(format!("-DDynamoRIO_DIR={}", home.join("cmake").display()))
        .arg("-DCMAKE_BUILD_TYPE=Release");
    let mut compile = Command::new("cmake");
    compile.arg("--build").arg(build);
    for cmd in [&mut configure, &mut compile] {
        let out = cmd
            .output()
            .context("failed to run cmake for the perf client")?;
        if !out.status.success() {
            bail!(
                "building the perf client failed ({}):\n{}{}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    Ok(build.join("libsplotinscount.so"))
}

/// Runs the decode instruction-count gate comparing head against `options.base`.
pub(crate) fn run_perf(root: &Path, options: &PerfOptions) -> Result<()> {
    let Some((home, drrun)) = dynamorio() else {
        bail!(
            "perf needs Linux with DynamoRIO: set DYNAMORIO_HOME to a DynamoRIO release \
             (the `perf` CI job installs a pinned one)"
        );
    };
    let base_sha = run_git(
        root,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", options.base),
        ],
    )?
    .trim()
    .to_owned();
    let log = run_git(
        root,
        &[
            "log",
            "--format=%(trailers:key=Perf-Accept,valueonly,unfold)",
            &format!("{base_sha}..HEAD"),
        ],
    )?;
    let accepts: Vec<Accept> = log
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(parse_accept)
        .collect::<Result<_>>()?;
    let streams = root.join(&options.streams);
    fetch_streams(root, &streams)?;
    let head = crate::conformance::build_splot_binary(root, true)?;
    let base = match &options.base_bin {
        Some(path) if path.is_file() => path.clone(),
        _ => build_base(root, &base_sha)?,
    };
    if base == head {
        bail!(
            "head and base builds wrote the same binary {}; unset CARGO_TARGET_DIR",
            head.display()
        );
    }
    let client = build_client(root, &home, &root.join("target/perf-client"))?;
    let mut rows = Vec::new();
    for (name, file, frames) in STREAMS {
        let mut args: Vec<OsString> = [
            "decode",
            "--threads",
            "1",
            "--frame-delay",
            "1",
            "--output-format",
            "null",
            "--limit",
        ]
        .map(Into::into)
        .into();
        args.extend([frames.to_string().into(), streams.join(file).into()]);
        let (base_runs, head_runs) = (
            measure_runs(&drrun, &client, &base, &args)?,
            measure_runs(&drrun, &client, &head, &args)?,
        );
        rows.push(Row {
            name,
            frames,
            base: min(&base_runs)?,
            head: min(&head_runs)?,
            aa_pct: spread_pct(&base_runs)?,
        });
        eprintln!("perf: {name}: base {base_runs:?}, head {head_runs:?}");
    }
    let lines = judge(&rows, &accepts);
    let mut summary = format!(
        "### Decode instructions: head vs base `{}`\n\n\
         | Stream | Frames | Base | Head | Change | A/A spread | Limit | Verdict |\n\
         |---|---:|---:|---:|---:|---:|---:|---|\n",
        &base_sha[..base_sha.len().min(12)]
    );
    for l in &lines {
        let delta = delta_pct(l.base, l.head);
        let _ = writeln!(
            summary,
            "| {} | {} | {} | {} | {delta:+.3}% | {} | {:.2}% | {:?} |",
            l.name,
            l.frames.map_or(String::new(), |f| f.to_string()),
            l.base,
            l.head,
            l.aa_pct.map_or(String::new(), |a| format!("{a:.4}%")),
            l.limit,
            l.verdict
        );
        let ann = match l.verdict {
            Verdict::Fail => "error",
            Verdict::Warn | Verdict::Accepted => "warning",
            Verdict::Ok => continue,
        };
        println!(
            "::{ann}::perf {}: {delta:+.3}% instructions ({:?})",
            l.name, l.verdict
        );
    }
    for a in &accepts {
        let _ = writeln!(
            summary,
            "\nPerf-Accept: {} +{}% {}",
            a.stream, a.pct, a.reason
        );
    }
    println!("{summary}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        write_bytes(Path::new(&path), &summary).context("failed to write GITHUB_STEP_SUMMARY")?;
    }
    if !options.report_only && lines.iter().any(|l| l.verdict == Verdict::Fail) {
        bail!(
            "decode instruction count rose above the limit; see the table, or add a `Perf-Accept:` trailer"
        );
    }
    Ok(())
}

fn fetch_streams(root: &Path, dir: &Path) -> Result<()> {
    ensure_dir(dir)?;
    let mut cmd = Command::new("python3");
    cmd.arg(root.join("scripts/check-external-vectors.py"))
        .arg("ewouth-av2")
        .arg(dir);
    for (_, file, _) in STREAMS {
        cmd.args(["--fetch", file]);
    }
    let status = cmd
        .status()
        .context("failed to run python3 scripts/check-external-vectors.py")?;
    if !status.success() {
        bail!("fetching or verifying the perf streams failed ({status})");
    }
    Ok(())
}

fn build_base(root: &Path, sha: &str) -> Result<PathBuf> {
    let tree = root.join("target/perf-base");
    if tree.exists() {
        run_git(&tree, &["checkout", "--quiet", "--force", "--detach", sha])?;
    } else {
        run_git(root, &["worktree", "prune"])?;
        run_git(
            root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &tree.to_string_lossy(),
                sha,
            ],
        )?;
    }
    crate::conformance::build_splot_binary(&tree, true)
}

fn allowed_cpus() -> Result<Vec<usize>> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let list = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .context("Missing Linux CPU affinity list")?;
    parse_cpus(list.trim())
}

fn parse_cpus(list: &str) -> Result<Vec<usize>> {
    let mut cpus = Vec::new();
    for range in list.split(',') {
        let (start, end) = range.split_once('-').unwrap_or((range, range));
        cpus.extend(start.parse::<usize>()?..=end.parse()?);
    }
    if cpus.is_empty() {
        bail!("No CPUs are available for the instruction counter.");
    }
    Ok(cpus)
}

/// Runs [`RUNS`] sequential instruction-count samples pinned to one CPU.
pub(crate) fn measure_runs(
    drrun: &Path,
    client: &Path,
    splot: &Path,
    args: &[OsString],
) -> Result<Vec<u64>> {
    let cpu = allowed_cpus()?[0];
    (0..RUNS)
        .map(|_| {
            instruction_count(
                &count_command(drrun, client, splot, args, cpu).output()?,
                args,
            )
        })
        .collect()
}

/// Runs [`RUNS`] instruction-count samples across separate CPUs and returns the lowest count.
pub(crate) fn measure_parallel(
    drrun: &Path,
    client: &Path,
    splot: &Path,
    args_for_run: impl Fn(usize) -> Vec<OsString>,
) -> Result<u64> {
    let cpus = allowed_cpus()?;
    if cpus.len() < RUNS {
        return min(&measure_runs(drrun, client, splot, &args_for_run(cpus[0]))?);
    }
    let children: Vec<_> = cpus
        .into_iter()
        .rev()
        .take(RUNS)
        .map(|cpu| {
            let args = args_for_run(cpu);
            let child = count_command(drrun, client, splot, &args, cpu)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            (args, child)
        })
        .collect();
    let results: Vec<u64> = children
        .into_iter()
        .map(|(args, c)| {
            instruction_count(
                &c.context("failed to spawn taskset with drrun")?
                    .wait_with_output()?,
                &args,
            )
        })
        .collect::<Result<_>>()?;
    min(&results)
}

fn count_command(
    drrun: &Path,
    client: &Path,
    splot: &Path,
    args: &[OsString],
    cpu: usize,
) -> Command {
    let mut cmd = Command::new("taskset");
    cmd.args(["--cpu-list", &cpu.to_string()])
        .arg(drrun)
        .args(["-thread_private", "-c"])
        .arg(client)
        .arg("--")
        .arg(splot)
        .args(args);
    cmd
}

fn instruction_count(output: &Output, args: &[OsString]) -> Result<u64> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<&str> = stderr.lines().collect();
        let tail = lines[lines.len().saturating_sub(40)..].join("\n");
        bail!(
            "DynamoRIO run failed for {args:?} ({}):\n{tail}",
            output.status
        );
    }
    let count = parse_inscount(&String::from_utf8_lossy(&output.stdout))
        .with_context(|| format!("inscount output for {args:?}"))?;
    if count == 0 {
        bail!("DynamoRIO counted 0 instructions for {args:?}");
    }
    Ok(count)
}

/// Returns the smallest count in `counts`.
pub(crate) fn min(counts: &[u64]) -> Result<u64> {
    counts
        .iter()
        .copied()
        .min()
        .ok_or_else(|| anyhow!("no DynamoRIO runs"))
}

fn spread_pct(counts: &[u64]) -> Result<f64> {
    let low = min(counts)?;
    Ok(delta_pct(low, counts.iter().copied().max().unwrap_or(low)))
}

/// Percentage change from `base` to `head`.
pub(crate) fn delta_pct(base: u64, head: u64) -> f64 {
    (head as f64 - base as f64) / base as f64 * 100.0
}

fn parse_inscount(text: &str) -> Result<u64> {
    let line = text
        .lines()
        .find(|l| l.trim().starts_with("Instrumentation results:"))
        .ok_or_else(|| anyhow!("no `Instrumentation results:` line in inscount output"))?;
    line.trim()
        .strip_prefix("Instrumentation results:")
        .and_then(|r| r.split_whitespace().next()?.parse().ok())
        .ok_or_else(|| anyhow!("could not parse inscount line: {line}"))
}

#[derive(Debug, PartialEq)]
struct Accept {
    stream: String,
    pct: f64,
    reason: String,
}

fn parse_accept(value: &str) -> Result<Accept> {
    let malformed = || {
        anyhow!(
            "malformed `Perf-Accept: {value}`; expected `Perf-Accept: <stream|all> +X% <reason>`"
        )
    };
    let mut words = value.split_whitespace();
    let stream = words.next().ok_or_else(malformed)?;
    let pct = words
        .next()
        .and_then(|w| w.strip_prefix('+')?.strip_suffix('%')?.parse::<f64>().ok())
        .filter(|p| p.is_finite() && *p > 0.0)
        .ok_or_else(malformed)?;
    let reason = words.collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err(malformed());
    }
    if stream != "all" && !STREAMS.iter().any(|(name, ..)| *name == stream) {
        bail!("`Perf-Accept` names the unknown stream {stream}; use `all` or one of {STREAMS:?}");
    }
    Ok(Accept {
        stream: stream.to_owned(),
        pct,
        reason,
    })
}

struct Row {
    name: &'static str,
    frames: u32,
    base: u64,
    head: u64,
    aa_pct: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Ok,
    Warn,
    Accepted,
    Fail,
}

struct Line {
    name: &'static str,
    frames: Option<u32>,
    base: u64,
    head: u64,
    aa_pct: Option<f64>,
    limit: f64,
    verdict: Verdict,
}

fn verdict(delta: f64, limit: f64, effective: f64) -> Verdict {
    if delta > effective {
        Verdict::Fail
    } else if delta > limit {
        Verdict::Accepted
    } else if delta > WARN_PCT {
        Verdict::Warn
    } else {
        Verdict::Ok
    }
}

fn judge(rows: &[Row], accepts: &[Accept]) -> Vec<Line> {
    let (base_total, head_total): (u64, u64) = (
        rows.iter().map(|r| r.base).sum(),
        rows.iter().map(|r| r.head).sum(),
    );
    let mut allowance = 0.0;
    let mut lines: Vec<Line> = rows
        .iter()
        .map(|row| {
            let limit = STREAM_FAIL_PCT.max(NOISE_FACTOR * row.aa_pct);
            let accept = accepts
                .iter()
                .filter(|a| a.stream == row.name || a.stream == "all")
                .map(|a| a.pct)
                .reduce(f64::max);
            allowance += accept.unwrap_or(0.0) * row.base as f64 / base_total as f64;
            let effective = accept.map_or(limit, |p| limit.max(p));
            Line {
                name: row.name,
                frames: Some(row.frames),
                base: row.base,
                head: row.head,
                aa_pct: Some(row.aa_pct),
                limit: effective,
                verdict: verdict(delta_pct(row.base, row.head), limit, effective),
            }
        })
        .collect();
    let effective = TOTAL_FAIL_PCT + allowance;
    lines.push(Line {
        name: "Total",
        frames: None,
        base: base_total,
        head: head_total,
        aa_pct: None,
        limit: effective,
        verdict: verdict(delta_pct(base_total, head_total), TOTAL_FAIL_PCT, effective),
    });
    lines
}

#[cfg(test)]
mod tests {
    use super::{
        Accept, Row, Verdict, judge, parse_accept, parse_cpus, parse_inscount, spread_pct,
    };

    fn accept(stream: &str, pct: f64) -> Accept {
        Accept {
            stream: stream.to_owned(),
            pct,
            reason: "r".to_owned(),
        }
    }

    fn row(name: &'static str, base: u64, head: u64, aa_pct: f64) -> Row {
        Row {
            name,
            frames: 1,
            base,
            head,
            aa_pct,
        }
    }

    #[test]
    fn cpus_inscount_spread_and_trailers() {
        assert_eq!(parse_cpus("2,4-6,9").unwrap(), [2, 4, 5, 6, 9]);
        assert_eq!(parse_cpus("5").unwrap(), [5]);
        assert!(parse_cpus("").is_err());
        assert_eq!(
            parse_inscount(
                "frame.hash: abc\nInstrumentation results: 21219322 instructions executed\n"
            )
            .unwrap(),
            21_219_322
        );
        assert!(parse_inscount("frame.hash: abc\n").is_err());
        assert!(parse_inscount("Instrumentation results: many instructions executed\n").is_err());
        assert!((spread_pct(&[1000, 1001, 1000]).unwrap() - 0.1).abs() < 1e-9);
        assert!(spread_pct(&[]).is_err());
        assert_eq!(
            parse_accept("RitualDance +0.6% exact CDEF  rounding").unwrap(),
            Accept {
                stream: "RitualDance".to_owned(),
                pct: 0.6,
                reason: "exact CDEF rounding".to_owned()
            }
        );
        assert_eq!(parse_accept(" all +2% toolchain bump").unwrap().pct, 2.0);
        for bad in [
            "",
            "all",
            "all +0.5%",
            "all 0.5% no plus",
            "all +0.5 no percent",
            "all +0% zero",
            "all +-1% negative",
            "all +nan% not a number",
            "all +inf% infinite",
            "Unknown +0.5% not a stream",
            "ritualdance +0.5% wrong case",
        ] {
            assert!(parse_accept(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn judge_limits_totals_and_accepts() {
        use Verdict::{Accepted, Fail, Ok, Warn};
        for (rows, accepts, expected) in [
            (
                [
                    row("DOTA2", 100_000, 100_005, 0.0),
                    row("Slides1", 1_000_000, 1_000_000, 0.0),
                ],
                vec![],
                [Ok, Ok, Ok],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_050, 0.0),
                    row("Slides1", 10_000_000, 10_000_000, 0.0),
                ],
                vec![],
                [Warn, Ok, Ok],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_150, 0.0),
                    row("Slides1", 10_000_000, 10_000_000, 0.0),
                ],
                vec![],
                [Fail, Ok, Ok],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_150, 0.1),
                    row("Slides1", 10_000_000, 10_000_000, 0.0),
                ],
                vec![],
                [Warn, Ok, Ok],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_060, 0.0),
                    row("Slides1", 100_000, 100_060, 0.0),
                ],
                vec![],
                [Warn, Warn, Fail],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_500, 0.0),
                    row("Slides1", 100_000, 100_000, 0.0),
                ],
                vec![accept("DOTA2", 0.6)],
                [Accepted, Ok, Accepted],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_500, 0.0),
                    row("Slides1", 100_000, 100_000, 0.0),
                ],
                vec![accept("DOTA2", 0.4)],
                [Fail, Ok, Accepted],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_500, 0.0),
                    row("Slides1", 100_000, 100_000, 0.0),
                ],
                vec![accept("Slides1", 0.6)],
                [Fail, Ok, Accepted],
            ),
            (
                [
                    row("DOTA2", 100_000, 100_500, 0.0),
                    row("Slides1", 100_000, 100_000, 0.0),
                ],
                vec![accept("all", 0.6)],
                [Accepted, Ok, Accepted],
            ),
        ] {
            let got: Vec<_> = judge(&rows, &accepts).iter().map(|l| l.verdict).collect();
            assert_eq!(got, expected);
        }
    }
}
