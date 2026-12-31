// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode instruction-count gate (`cargo xtask perf --base <rev>`).

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::conformance::build_splot_binary;
use crate::util::{
    ensure_dir, os_args, run_checked, run_git, run_status, trailer_values, write_bytes, ws_args,
};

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
const ROW_FAIL_PCT: f64 = 0.10;
const NOISE_FACTOR: f64 = 5.0;
const TOTAL_FAIL_PCT: f64 = 0.05;
const WARN_PCT: f64 = 0.03;

/// Options of `cargo xtask perf`.
#[derive(clap::Args, Debug)]
pub(crate) struct PerfOptions {
    #[arg(long)]
    pub(crate) base: String,
    #[arg(long)]
    pub(crate) base_bin: Option<PathBuf>,
    /// Release head binary to use without a build.
    #[arg(long)]
    pub(crate) head_bin: Option<PathBuf>,
    #[arg(long, default_value = "target/perf-streams")]
    pub(crate) streams: PathBuf,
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
    let dr_dir = format!("-DDynamoRIO_DIR={}", home.join("cmake").display());
    let cfg = ws_args(
        "-S",
        &[
            root.join("xtask/perf-client").as_os_str(),
            OsStr::new("-B"),
            build.as_os_str(),
            OsStr::new(&dr_dir),
            OsStr::new("-DCMAKE_BUILD_TYPE=Release"),
        ],
    );
    let bld = ws_args("--build", &[build.as_os_str()]);
    for args in [&cfg, &bld] {
        run_checked("cmake", None, &[], args).context("building perf client failed")?;
    }
    Ok(build.join("libsplotinscount.so"))
}

/// A base revision: its commit, its release binary, and the rises that the commits after it accept.
pub(crate) struct Base {
    pub(crate) sha: String,
    pub(crate) bin: PathBuf,
    pub(crate) accepts: Vec<Accept>,
}

impl Base {
    /// Resolves `rev`, reads the `key` trailers for `names`, and builds the binary unless `bin` is a file.
    pub(crate) fn new(
        root: &Path,
        rev: &str,
        bin: Option<&Path>,
        head: &Path,
        key: &str,
        names: &[String],
    ) -> Result<Self> {
        let (sha, accepts) = accepted_since(root, rev, key, names)?;
        let bin = build_base(root, &sha, bin)?;
        if bin.canonicalize()? == head.canonicalize()? {
            bail!(
                "Head and base use the same binary at {}. Use separate paths.",
                head.display()
            );
        }
        Ok(Self { sha, bin, accepts })
    }
}

/// The commit of `rev`, and the rises that the `key` trailers of the commits after it accept for `names`.
pub(crate) fn accepted_since(
    root: &Path,
    rev: &str,
    key: &str,
    names: &[String],
) -> Result<(String, Vec<Accept>)> {
    let rev = format!("{rev}^{{commit}}");
    let sha = run_git(root, &["rev-parse", "--verify", &rev])?
        .trim()
        .to_owned();
    let accepts = trailer_values(root, &format!("{sha}..HEAD"), key)?
        .iter()
        .map(|v| parse_accept(v, key, names))
        .collect::<Result<_>>()?;
    Ok((sha, accepts))
}

/// Runs the decode instruction-count gate comparing head against `options.base`.
pub(crate) fn run_perf(root: &Path, options: &PerfOptions) -> Result<()> {
    let Some((home, drrun)) = dynamorio() else {
        bail!("perf needs Linux with DYNAMORIO_HOME set");
    };
    let streams = root.join(&options.streams);
    fetch_streams(
        root,
        "ewouth-av2",
        &streams,
        STREAMS.map(|(_, file, _)| file),
    )?;
    let head = options
        .head_bin
        .clone()
        .map_or_else(|| build_splot_binary(root, &["--release"]), Ok)?;
    let names = STREAMS.map(|(name, ..)| name.to_owned());
    let base_bin = options.base_bin.as_deref();
    let base = Base::new(root, &options.base, base_bin, &head, "Perf-Accept", &names)?;
    eprintln!("perf: head {}, base {}", head.display(), base.bin.display());
    let client = build_client(root, &home, &root.join("target/perf-client"))?;
    let mut rows = Vec::new();
    for (name, file, frames) in STREAMS {
        let args = ws_args(
            &format!("decode --threads 1 --frame-delay 1 --output-format null --limit {frames}"),
            &[streams.join(file).as_os_str()],
        );
        let (base_runs, head_runs) = (
            measure_runs(&drrun, &client, &base.bin, &args)?,
            measure_runs(&drrun, &client, &head, &args)?,
        );
        rows.push((
            name,
            frames,
            min(&base_runs)?,
            min(&head_runs)?,
            spread_pct(&base_runs)?,
        ));
        eprintln!("perf: {name}: base {base_runs:?}, head {head_runs:?}");
    }
    let lines = judge(&rows, &base.accepts);
    let mut summary = format!(
        "### Decode instructions: head vs base `{}`\n\n| Stream | Frames | Base | Head | Change | A/A spread | Limit | Verdict |\n|---|---:|---:|---:|---:|---:|---:|---|\n",
        &base.sha[..base.sha.len().min(12)]
    );
    for &(name, frames, base, head, aa_pct, limit, verdict) in &lines {
        let delta = delta_pct(base, head);
        let _ = writeln!(
            summary,
            "| {name} | {} | {base} | {head} | {delta:+.3}% | {} | {limit:.2}% | {verdict:?} |",
            frames.map_or(String::new(), |f| f.to_string()),
            aa_pct.map_or(String::new(), |a| format!("{a:.4}%")),
        );
        annotate("perf", name, delta, verdict);
    }
    for (stream, pct, reason) in &base.accepts {
        let _ = writeln!(summary, "\nPerf-Accept: {stream} +{pct}% {reason}");
    }
    println!("{summary}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        write_bytes(Path::new(&path), &summary).context("failed to write GITHUB_STEP_SUMMARY")?;
    }
    if !options.report_only && lines.iter().any(|l| l.6 == Verdict::Fail) {
        bail!(
            "decode instruction count rose above the limit; see the table, or add a `Perf-Accept:` trailer"
        );
    }
    Ok(())
}

/// Downloads the pinned files of `corpus` that `dir` does not have.
pub(crate) fn fetch_streams(
    root: &Path,
    corpus: &str,
    dir: &Path,
    files: impl IntoIterator<Item = &'static str>,
) -> Result<()> {
    ensure_dir(dir)?;
    let mut args = os_args(
        &[],
        &[
            root.join("scripts/check-external-vectors.py").as_os_str(),
            OsStr::new(corpus),
            dir.as_os_str(),
        ],
    );
    for file in files {
        args.extend([OsString::from("--fetch"), OsString::from(file)]);
    }
    run_status("python3", &[], &args).with_context(|| format!("fetching the {corpus} files failed"))
}

pub(crate) fn checkout_base_worktree(root: &Path, sha: &str) -> Result<PathBuf> {
    let tree = root.join("target/perf-base/source");
    if tree.join(".git").is_file() {
        run_git(&tree, &["checkout", "--quiet", "--force", "--detach", sha])?;
    } else {
        run_git(root, &["worktree", "prune"])?;
        let t = tree.to_string_lossy();
        run_git(root, &["worktree", "add", "--quiet", "--detach", &t, sha])?;
    }
    Ok(tree)
}

fn build_base(root: &Path, sha: &str, cached: Option<&Path>) -> Result<PathBuf> {
    if let Some(bin) = cached.filter(|p| p.is_file()) {
        return Ok(bin.to_owned());
    }
    let tree = checkout_base_worktree(root, sha)?;
    build_splot_binary(&tree, &["--release", "--target-dir", "../target"])
}

fn allowed_cpus() -> Result<Vec<usize>> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    parse_cpus(
        status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .context("Missing Linux CPU affinity list")?
            .trim(),
    )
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
fn measure_runs(drrun: &Path, client: &Path, splot: &Path, args: &[OsString]) -> Result<Vec<u64>> {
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

/// Runs [`RUNS`] instruction-count samples across separate CPUs and returns the lowest count and the spread in percent.
pub(crate) fn measure_parallel(
    drrun: &Path,
    client: &Path,
    splot: &Path,
    args_for_run: impl Fn(usize) -> Vec<OsString>,
) -> Result<(u64, f64)> {
    let lowest = |runs: &[u64]| Ok((min(runs)?, spread_pct(runs)?));
    let cpus = allowed_cpus()?;
    if cpus.len() < RUNS {
        return lowest(&measure_runs(drrun, client, splot, &args_for_run(cpus[0]))?);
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
    lowest(&results)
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
        bail!(
            "DynamoRIO run failed for {args:?} ({}):\n{}",
            output.status,
            lines[lines.len().saturating_sub(40)..].join("\n")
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
fn min(counts: &[u64]) -> Result<u64> {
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

/// Row name or `all`, accepted rise in percent, and reason.
pub(crate) type Accept = (String, f64, String);
type Row = (&'static str, u32, u64, u64, f64);
type Line = (
    &'static str,
    Option<u32>,
    u64,
    u64,
    Option<f64>,
    f64,
    Verdict,
);

fn parse_accept(value: &str, key: &str, names: &[String]) -> Result<Accept> {
    let malformed = || anyhow!("malformed `{key}: {value}`; expected `<name|all> +X% <reason>`");
    let mut words = value.split_whitespace();
    let name = words.next().ok_or_else(malformed)?;
    let pct = words
        .next()
        .and_then(|w| w.strip_prefix('+')?.strip_suffix('%')?.parse::<f64>().ok())
        .filter(|p| p.is_finite() && *p > 0.0)
        .ok_or_else(malformed)?;
    let reason = words.collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err(malformed());
    }
    if name != "all" && !names.iter().any(|known| known == name) {
        bail!("`{key}` names unknown {name}; known: {names:?}");
    }
    Ok((name.to_owned(), pct, reason))
}

/// The largest rise in percent that `accepts` allows for `name`, or 0.
pub(crate) fn accepted_pct(accepts: &[Accept], name: &str) -> f64 {
    let matching = accepts.iter().filter(|a| a.0 == name || a.0 == "all");
    matching.map(|a| a.1).fold(0.0, f64::max)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Verdict {
    Ok,
    Warn,
    Accepted,
    Fail,
}

/// Compares a rise with its limit and with the larger limit that a trailer accepts.
pub(crate) fn verdict(delta: f64, limit: f64, effective: f64) -> Verdict {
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

/// Returns the limit and the verdict of one row, from the spread of its base runs and its accepted rise.
pub(crate) fn judge_row(delta: f64, aa_pct: f64, accept: f64) -> (f64, Verdict) {
    let limit = ROW_FAIL_PCT.max(NOISE_FACTOR * aa_pct);
    let effective = limit.max(accept);
    (effective, verdict(delta, limit, effective))
}

/// Prints a GitHub annotation for a row that is not [`Verdict::Ok`].
pub(crate) fn annotate(gate: &str, row: &str, delta: f64, verdict: Verdict) {
    let level = match verdict {
        Verdict::Fail => "error",
        Verdict::Warn | Verdict::Accepted => "warning",
        Verdict::Ok => return,
    };
    println!("::{level}::{gate} {row}: {delta:+.3}% instructions ({verdict:?})");
}

fn judge(rows: &[Row], accepts: &[Accept]) -> Vec<Line> {
    let (base_total, head_total): (u64, u64) = (
        rows.iter().map(|r| r.2).sum(),
        rows.iter().map(|r| r.3).sum(),
    );
    let mut allowance = 0.0;
    let mut lines: Vec<Line> = rows
        .iter()
        .map(|&(name, frames, base, head, aa_pct)| {
            let accept = accepted_pct(accepts, name);
            allowance += accept * base as f64 / base_total as f64;
            let (limit, verdict) = judge_row(delta_pct(base, head), aa_pct, accept);
            (name, Some(frames), base, head, Some(aa_pct), limit, verdict)
        })
        .collect();
    let effective = TOTAL_FAIL_PCT + allowance;
    lines.push((
        "Total",
        None,
        base_total,
        head_total,
        None,
        effective,
        verdict(delta_pct(base_total, head_total), TOTAL_FAIL_PCT, effective),
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::{Verdict, judge, parse_accept, parse_cpus, parse_inscount, spread_pct};

    #[test]
    fn missing_base_binary_preserves_both_revisions() -> anyhow::Result<()> {
        use crate::conformance::build_splot_binary;
        use crate::util::{TestDir, cargo_bin, run_checked, run_git};

        let root = TestDir::new("perf", &[]);
        let git = |args: &[&str]| run_git(&root, args);
        git(&["init", "--quiet", "--template="])?;
        git(&["config", "user.name", "Test"])?;
        git(&["config", "user.email", "test@example.com"])?;
        root.write(
            "Cargo.toml",
            "[package]\nname='splot-cli'\nversion='0.1.0'\n[workspace]",
        );
        root.write(
            "src/bin/splot.rs",
            r#"fn main() { print!("{}", include_str!("revision")) }"#,
        );
        run_checked(cargo_bin(), Some(&root), &[], ["generate-lockfile"])?;
        for revision in ["base", "head"] {
            root.write("src/bin/revision", revision);
            git(&["add", "src", "Cargo.toml", "Cargo.lock"])?;
            git(&["commit", "--no-gpg-sign", "-m", revision])?;
        }
        let sha = git(&["rev-parse", "HEAD^"])?;
        root.write(".cargo/config.toml", "[build]\ntarget-dir='target'");
        root.write("target/perf-base/target/release/incremental/cache", "");
        let head = build_splot_binary(&root, &["--release", "--target-dir", "target"])?;
        let cache = root.join("cached-splot");
        let base = super::build_base(&root, sha.trim(), Some(&cache))?;
        assert_eq!(git(&["log", "-1", "--format=%s"])?.trim(), "head");
        assert_ne!(base.canonicalize()?, head.canonicalize()?);
        let target = root.join("target/perf-base/target").canonicalize()?;
        assert!(base.canonicalize()?.starts_with(target));
        std::fs::copy(&base, &cache)?;
        assert_eq!(super::build_base(&root, sha.trim(), Some(&cache))?, cache);
        for (bin, want) in [(head, "head"), (base, "base")] {
            let out = run_checked(bin, None, &[], [] as [&str; 0])?;
            assert_eq!(out.stdout, want.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn cpus_inscount_spread_and_trailers() {
        assert_eq!(parse_cpus("2,4-6,9").unwrap(), [2, 4, 5, 6, 9]);
        assert_eq!(parse_cpus("5").unwrap(), [5]);
        assert!(parse_cpus("").is_err() && spread_pct(&[]).is_err());
        let output = "frame.hash: abc\nInstrumentation results: 21219322 instructions executed\n";
        assert_eq!(parse_inscount(output).unwrap(), 21_219_322);
        assert!(parse_inscount("frame.hash: abc\n").is_err());
        assert!(parse_inscount("Instrumentation results: many\n").is_err());
        assert!((spread_pct(&[1000, 1001, 1000]).unwrap() - 0.1).abs() < 1e-9);
        let parse_accept = |v| parse_accept(v, "Perf-Accept", &["RitualDance".to_owned()]);
        assert_eq!(
            parse_accept("RitualDance +0.6% exact CDEF  rounding").unwrap(),
            ("RitualDance".into(), 0.6, "exact CDEF rounding".into())
        );
        assert_eq!(parse_accept(" all +2% toolchain bump").unwrap().1, 2.0);
        for bad in [
            "",
            "all",
            "all +0.5%",
            "all 0.5% no plus",
            "all +0.5 no percent",
            "all +0% zero",
            "all +-1% neg",
            "all +nan% nan",
            "all +inf% inf",
            "Unknown +0.5% bad",
            "ritualdance +0.5% case",
        ] {
            assert!(parse_accept(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn judge_limits_totals_and_accepts() {
        use Verdict::{Accepted, Fail, Ok, Warn};
        let accept = |stream: &str, pct| Some((stream.to_owned(), pct, "r".to_owned()));
        let accepted = [Accepted, Ok, Accepted];
        let exceeded = [Fail, Ok, Accepted];
        let steady = (100_000, 100_000);
        for (h1, aa1, (b2, h2), acc, want) in [
            (100_005, 0.0, (1_000_000, 1_000_000), None, [Ok, Ok, Ok]),
            (100_050, 0.0, (10_000_000, 10_000_000), None, [Warn, Ok, Ok]),
            (100_150, 0.0, (10_000_000, 10_000_000), None, [Fail, Ok, Ok]),
            (100_150, 0.1, (10_000_000, 10_000_000), None, [Warn, Ok, Ok]),
            (100_060, 0.0, (100_000, 100_060), None, [Warn, Warn, Fail]),
            (100_500, 0.0, steady, accept("DOTA2", 0.6), accepted),
            (100_500, 0.0, steady, accept("DOTA2", 0.4), exceeded),
            (100_500, 0.0, steady, accept("Slides1", 0.6), exceeded),
            (100_500, 0.0, steady, accept("all", 0.6), accepted),
        ] {
            let rows = [("DOTA2", 1, 100_000, h1, aa1), ("Slides1", 1, b2, h2, 0.0)];
            let lines = judge(&rows, acc.as_slice());
            assert_eq!(lines.iter().map(|l| l.6).collect::<Vec<_>>(), want);
        }
    }
}
