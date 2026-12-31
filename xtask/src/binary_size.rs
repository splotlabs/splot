// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Base-relative release size gate (`cargo xtask check-binary-size`).

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::perf::{Verdict, checkout_base_worktree};
use crate::util::{cargo_bin, run_checked, run_cmd, run_git, target_profile_dir, trailer_values};

const ACCEPT_KEY: &str = "Size-Accept";

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Artifact {
    Cli,
    Capi,
}

impl Artifact {
    /// `(trailer_key, display_label, default_growth_limit_bytes)` (absorbs 4 KiB ELF page rounding).
    const fn meta(self) -> (&'static str, &'static str, u64) {
        match self {
            Self::Cli => ("cli", "splot", 16_384),
            Self::Capi => ("capi", "libsplot_capi", 8_192),
        }
    }
}

/// Options of `cargo xtask check-binary-size`.
#[derive(clap::Args, Debug)]
pub(crate) struct BinarySizeOptions {
    #[arg(long)]
    pub(crate) artifact: Option<Artifact>,
    /// Base Git revision to compare against (e.g. `HEAD^1` or `origin/main`).
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Prebuilt base artifact path (requires `--artifact` and `--base`).
    #[arg(long)]
    pub(crate) base_bin: Option<PathBuf>,
    /// Prebuilt head artifact path (requires `--artifact`).
    #[arg(long)]
    pub(crate) head_bin: Option<PathBuf>,
    /// Report size delta without failing on growth.
    #[arg(long)]
    pub(crate) report_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    bytes: u64,
    text: Option<u64>,
    rodata: Option<u64>,
}

type Accept = (String, u64, String);
type Row = (Artifact, Stats, Stats, i64, u64, Verdict);

pub(crate) fn check_binary_size(root: &Path, opts: &BinarySizeOptions) -> Result<()> {
    if opts.artifact.is_none() && (opts.head_bin.is_some() || opts.base_bin.is_some()) {
        bail!("--head-bin and --base-bin require --artifact");
    }
    if opts.base_bin.is_some() && opts.base.is_none() {
        bail!("--base-bin requires --base");
    }
    let mut target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    if target == "x86_64-linux" && !cfg!(target_feature = "avx2") {
        target.push_str("-portable");
    }
    let artifacts: &[Artifact] = match opts.artifact {
        Some(Artifact::Cli) => &[Artifact::Cli],
        Some(Artifact::Capi) => &[Artifact::Capi],
        None => &[Artifact::Cli, Artifact::Capi],
    };
    let Some(base_rev) = opts.base.as_deref() else {
        for &art in artifacts {
            let path = opts
                .head_bin
                .clone()
                .map_or_else(|| build_artifact(root, art, None), Ok)?;
            let st = measure(&path)?;
            println!(
                "{target}: {} is {} bytes{}",
                art.meta().1,
                st.bytes,
                fmt_secs(st)
            );
        }
        return Ok(());
    };
    let sha = run_git(
        root,
        &["rev-parse", "--verify", &format!("{base_rev}^{{commit}}")],
    )?
    .trim()
    .to_owned();
    let accepts = parse_accepts(&trailer_values(root, &format!("{sha}..HEAD"), ACCEPT_KEY)?)?;
    let mut rows = Vec::with_capacity(artifacts.len());
    for &art in artifacts {
        let head_path = opts
            .head_bin
            .clone()
            .map_or_else(|| build_artifact(root, art, None), Ok)?;
        let base_path = match opts.base_bin.as_deref().filter(|p| p.is_file()) {
            Some(p) => p.to_owned(),
            None => build_artifact(&checkout_base_worktree(root, &sha)?, art, Some("../target"))?,
        };
        if head_path.canonicalize()? == base_path.canonicalize()? {
            bail!(
                "Head and base use the same binary at {}. Use separate paths.",
                head_path.display()
            );
        }
        let (base, head) = (measure(&base_path)?, measure(&head_path)?);
        let (delta, limit, verdict) =
            judge(art, base, head, accepted_bytes(&accepts, art.meta().0));
        rows.push((art, base, head, delta, limit, verdict));
    }
    let summary = format_summary(&target, &sha, &rows, &accepts);
    print!("{summary}");
    for &(art, base, _, delta, limit, verdict) in &rows {
        let level = match verdict {
            Verdict::Fail => "error",
            Verdict::Accepted | Verdict::Warn => "warning",
            Verdict::Ok => continue,
        };
        let pct = if base.bytes == 0 {
            0.0
        } else {
            delta as f64 * 100.0 / base.bytes as f64
        };
        println!(
            "::{level}::binary-size {}: {delta:+} bytes ({pct:+.2}%, limit +{limit}) ({verdict:?})",
            art.meta().1
        );
    }
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(summary.as_bytes()))
            .context("failed to append GITHUB_STEP_SUMMARY")?;
    }
    if !opts.report_only
        && let Some(&(art, _, _, delta, limit, _)) = rows.iter().find(|r| r.5 == Verdict::Fail)
    {
        let (key, label, _) = art.meta();
        bail!(
            "{target}: {label} grew by +{delta} bytes (limit +{limit}); simplify first, or add a `{ACCEPT_KEY}: {key} +{delta} <reason>` commit trailer"
        );
    }
    Ok(())
}

fn build_artifact(dir: &Path, art: Artifact, target_dir: Option<&str>) -> Result<PathBuf> {
    let extra: Vec<&str> = target_dir.map_or_else(Vec::new, |td| vec!["--target-dir", td]);
    match art {
        Artifact::Cli => {
            let mut flags = vec!["--release"];
            flags.extend_from_slice(&extra);
            crate::conformance::build_splot_binary(dir, &flags)
        }
        Artifact::Capi => {
            let mut args = vec!["build", "--release", "-p", "splot-capi", "--locked"];
            args.extend_from_slice(&extra);
            run_checked(cargo_bin(), Some(dir), &[], args)?;
            let base = target_dir.map_or_else(
                || target_profile_dir(dir, "release"),
                |td| dir.join(td).join("release"),
            );
            Ok(base.join(format!(
                "{}splot_capi{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            )))
        }
    }
}

fn measure(path: &Path) -> Result<Stats> {
    let bytes = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let (text, rodata) = run_cmd("readelf", None, &[], [OsStr::new("-SW"), path.as_os_str()])
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or((None, None), |s| parse_elf_sections(&s));
    Ok(Stats {
        bytes,
        text,
        rodata,
    })
}

fn parse_accepts(values: &[String]) -> Result<Vec<Accept>> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let mut parts = value.split_whitespace();
        let target = parts.next();
        let bytes = parts
            .next()
            .and_then(|w| w.strip_prefix('+')?.parse::<u64>().ok());
        let reason = parts.collect::<Vec<_>>().join(" ");
        let (Some(target @ ("cli" | "capi" | "all")), Some(bytes)) = (target, bytes) else {
            bail!("malformed `{ACCEPT_KEY}: {value}`; expected `<cli|capi|all> +<bytes> <reason>`");
        };
        if reason.is_empty() {
            bail!("malformed `{ACCEPT_KEY}: {value}`; expected `<cli|capi|all> +<bytes> <reason>`");
        }
        out.push((target.to_owned(), bytes, reason));
    }
    Ok(out)
}

fn accepted_bytes(accepts: &[Accept], key: &str) -> u64 {
    accepts
        .iter()
        .filter(|(t, _, _)| t == "all" || t == key)
        .map(|(_, b, _)| *b)
        .max()
        .unwrap_or(0)
}

fn judge(art: Artifact, base: Stats, head: Stats, accepted: u64) -> (i64, u64, Verdict) {
    let (delta, default) = (head.bytes as i64 - base.bytes as i64, art.meta().2);
    let limit = default.max(accepted);
    let verdict = if delta > limit as i64 {
        Verdict::Fail
    } else if delta > default as i64 {
        Verdict::Accepted
    } else {
        Verdict::Ok
    };
    (delta, limit, verdict)
}

fn fmt_secs(st: Stats) -> String {
    match (st.text, st.rodata) {
        (Some(t), Some(r)) => format!(" (.text {t}, .rodata {r})"),
        (Some(t), None) => format!(" (.text {t})"),
        (None, Some(r)) => format!(" (.rodata {r})"),
        (None, None) => String::new(),
    }
}

fn fmt_opt_delta(base: Option<u64>, head: Option<u64>) -> String {
    match (base, head) {
        (Some(b), Some(h)) => format!("{:+}", h as i64 - b as i64),
        _ => String::from("-"),
    }
}

fn format_summary(target: &str, sha: &str, rows: &[Row], accepts: &[Accept]) -> String {
    let mut s = format!(
        "### Binary size ({target}): head vs base `{}`\n\n| Artifact | Base | Head | Delta | `.text` | `.rodata` | Limit | Verdict |\n|---|---:|---:|---:|---:|---:|---:|---|\n",
        &sha[..sha.len().min(12)]
    );
    for &(art, base, head, delta, limit, verdict) in rows {
        let pct = if base.bytes == 0 {
            0.0
        } else {
            delta as f64 * 100.0 / base.bytes as f64
        };
        let label = art.meta().1;
        let _ = writeln!(
            s,
            "| {label} | {} | {} | {delta:+} ({pct:+.2}%) | {} | {} | +{limit} | {verdict:?} |",
            base.bytes,
            head.bytes,
            fmt_opt_delta(base.text, head.text),
            fmt_opt_delta(base.rodata, head.rodata),
        );
    }
    for (t, b, r) in accepts {
        let _ = writeln!(s, "\n{ACCEPT_KEY}: {t} +{b} {r}");
    }
    s
}

fn parse_elf_sections(output: &str) -> (Option<u64>, Option<u64>) {
    let (mut text, mut rodata) = (None, None);
    for line in output.lines() {
        let Some((_, after)) = line.split_once(']') else {
            continue;
        };
        let mut cols = after.split_whitespace();
        let Some(name @ (".text" | ".rodata")) = cols.next() else {
            continue;
        };
        if let Some(sz) = cols.nth(3).and_then(|h| u64::from_str_radix(h, 16).ok()) {
            *(if name == ".text" {
                &mut text
            } else {
                &mut rodata
            }) = Some(sz);
        }
    }
    (text, rodata)
}

#[cfg(test)]
mod tests {
    use super::{Artifact, Stats, accepted_bytes, judge, parse_accepts, parse_elf_sections};
    use crate::perf::Verdict;

    #[test]
    fn trailers_verdicts_and_readelf_parsing() {
        let acc =
            parse_accepts(&["cli +32768 new tool".into(), "all +12000 shared".into()]).unwrap();
        assert_eq!(
            (accepted_bytes(&acc, "cli"), accepted_bytes(&acc, "capi")),
            (32_768, 12_000)
        );
        for bad in ["cli 100 r", "cli +100", "foo +100 r", "cli +abc r"] {
            assert!(parse_accepts(&[bad.to_owned()]).is_err(), "{bad}");
        }
        let s = |bytes| Stats {
            bytes,
            text: None,
            rodata: None,
        };
        assert_eq!(judge(Artifact::Cli, s(1000), s(900), 0).2, Verdict::Ok);
        assert_eq!(judge(Artifact::Cli, s(1000), s(17_384), 0).2, Verdict::Ok);
        assert_eq!(judge(Artifact::Cli, s(1000), s(17_385), 0).2, Verdict::Fail);
        assert_eq!(
            judge(Artifact::Cli, s(1000), s(25_000), 32_768).2,
            Verdict::Accepted
        );
        assert_eq!(judge(Artifact::Capi, s(1000), s(9_193), 0).2, Verdict::Fail);
        let sample = "  [ 0] NULL 0 0 0 0 0 0 0\n  [10] .rodata PROGBITS 00001e40 001e40 1378cc 00 AMS 0 0 32\n  [16] .text PROGBITS 0018bc50 18ac50 64f863 00 AX 0 0 16\n";
        assert_eq!(
            parse_elf_sections(sample),
            (Some(6_617_187), Some(1_276_108))
        );
    }
}
