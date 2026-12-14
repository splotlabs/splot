// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder speed harness (`cargo xtask encode-perf`).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::perf;
use crate::util::{ensure_dir, load_toml, read_bytes, sha256_hex, write_bytes};

const BASELINE_REL: &str = "tests/perf/encode-baseline.toml";
const BASELINE_HEADER: &str = "\
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#
# Encode instruction-count baselines (DynamoRIO inscount, smallest of three
# runs) for `cargo xtask encode-perf`. Rows with ir_stable = 0 are unrecorded
# and only print. Re-bless on a Linux runner with DynamoRIO after a toolchain
# bump or an intended encoder change: `cargo xtask encode-perf --bless`.
";
const TOLERANCE_PCT: f64 = 0.5;

type Clip = (&'static str, usize, usize, usize, &'static [u8]);
const CLIPS: [Clip; 3] = [
    ("inter-128x96", 128, 96, 4, &[6, 10]),
    ("intra-176x144", 176, 144, 1, &[6, 10]),
    ("intra-64x64", 64, 64, 1, &[0]),
];
const COVERAGE_CLIP: Clip = ("coverage-352x288", 352, 288, 8, &[6]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Simd,
    Scalar,
}

const SIMD_KERNELS: &[&str] = &[
    "SimdKernels",
    "distortion::sad_simd",
    "distortion::sad_kernel",
    "distortion::sad_row_kernel",
    "distortion::sse_simd",
    "distortion::sse_row_kernel",
    "distortion::satd_simd",
    "distortion::satd_kernel",
    "distortion::residual_simd",
    "forward_transform::forward_simd",
    "forward_transform::forward_lanes",
    "forward_transform::pair_sum_simd",
    "quantize::quantize_simd",
    "inverse_transform::inverse_transform_1d",
    "inverse_transform_2d_8bit::",
    "subpel_mc::",
    "dequant_process::dequantize_block",
    "cfl::reconstruct_cfl_planes",
    "cfl::cfl_predict_rows",
    "sample_range::u16_samples_exceed",
    "intra_directional_angle::predict_intra_directional_angle_rect_one_sided_idif_mrl_into",
    "intra_directional_angle::predict_intra_directional_angle_rect_one_sided_idif_into",
    "intra_directional_angle::write_bilinear_lines",
    "intra_directional_angle::write_middle_bilinear_lines",
    "intra_directional_angle::write_one_sided_idif_lines",
    "intra_directional_angle::write_middle_idif_lines",
    "intra_directional_angle::lines::",
    "LineSample",
    "intra_ibp_angular::blend_rows_lanes",
    "intra_smooth::predict_smooth_u8",
    "intra_smooth::smooth_lanes",
    "reconstruct::add_residual_u16",
];
const SCALAR_KERNELS: &[&str] = &[
    "distortion::",
    "forward_transform::",
    "ForwardTransform2d::input",
    "quantize::",
    "inverse_transform::",
    "cfl::",
    "intra_directional_angle::",
    "intra_directional::",
    "intra_ibp_angular::",
    "intra_ibp_dc::",
    "smooth::predict_intra_smooth_over_available_edges_into",
];

fn kernel_matches(symbol: &str, key: &str) -> bool {
    if symbol.contains(key) {
        return true;
    }
    let mut mangled = String::new();
    for seg in key.split("::").filter(|s| !s.is_empty()) {
        let _ = write!(mangled, "{}{seg}", seg.len());
    }
    symbol.match_indices(&mangled).any(|(at, found)| {
        let rest = &symbol[at + found.len()..];
        let legacy_hash = rest.strip_prefix("17h").is_some_and(|h| {
            h.len() > 16
                && h.as_bytes()[..16].iter().all(u8::is_ascii_hexdigit)
                && h.as_bytes()[16] == b'E'
        });
        !key.ends_with("::") || (rest.starts_with(|c: char| c.is_ascii_digit()) && !legacy_hash)
    })
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    row: Vec<Row>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Row {
    clip: String,
    preset: u8,
    ir_stable: u64,
}

/// Generates a deterministic 8-bit 4:2:0 Y4M clip.
pub(crate) fn synthetic_y4m(width: usize, height: usize, frames: usize) -> Vec<u8> {
    let tri = |v: usize| {
        let v = v % 512;
        u8::try_from(if v < 256 { v } else { 511 - v }).unwrap_or(u8::MAX)
    };
    let tex = |x: usize, y: usize| {
        let h = ((x as u32).wrapping_mul(7919) ^ (y as u32).wrapping_mul(104_729))
            .wrapping_mul(2_654_435_761);
        (h >> 13) as usize & 31
    };
    let mut out = format!("YUV4MPEG2 W{width} H{height} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
    for t in 0..frames {
        out.extend_from_slice(b"FRAME\n");
        for y in 0..height {
            for x in 0..width {
                let (mx, my) = (x + 2 * t, y + t);
                out.push(tri((3 * mx + 2 * my) / 2 + tex(mx, my)).clamp(16, 235));
            }
        }
        for plane in 0..2 {
            for y in 0..height / 2 {
                for x in 0..width / 2 {
                    out.push(tri(2 * x + y + 64 * plane + 3 * t) / 2 + 64);
                }
            }
        }
    }
    out
}

fn encode_args(preset: u8, input: &Path, output: &Path) -> Vec<OsString> {
    vec![
        "encode".into(),
        "--threads".into(),
        "1".into(),
        "--preset".into(),
        preset.to_string().into(),
        "--qp".into(),
        "80".into(),
        input.into(),
        "-o".into(),
        output.into(),
    ]
}

fn timed_run(splot: &Path, args: &[OsString]) -> Result<(Duration, Option<u64>)> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/time");
        c.arg("-l").arg(splot);
        c
    } else {
        Command::new(splot)
    };
    let start = Instant::now();
    let out = cmd
        .args(args)
        .output()
        .context("failed to spawn splot encode")?;
    let wall = start.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("splot {args:?} failed ({}):\n{stderr}", out.status);
    }
    let retired = stderr.lines().find_map(|l| {
        l.trim()
            .strip_suffix("instructions retired")?
            .trim()
            .parse()
            .ok()
    });
    Ok((wall, retired))
}

/// Options of `cargo xtask encode-perf`.
#[derive(clap::Args, Debug)]
pub(crate) struct EncodePerfOptions {
    /// Rewrite `tests/perf/encode-baseline.toml` from DynamoRIO counts.
    #[arg(long)]
    pub(crate) bless: bool,
    /// Sample a release encode and print the SIMD share of kernel samples.
    #[arg(long)]
    pub(crate) coverage: bool,
    /// Run the three DynamoRIO samples on separate CPUs.
    #[arg(long, conflicts_with_all = ["coverage", "bless"])]
    pub(crate) parallel: bool,
    /// Wall-time runs per row; the fastest is kept.
    #[arg(long, default_value_t = 3)]
    pub(crate) runs: usize,
}

/// Runs the encoder speed harness.
pub(crate) fn run_encode_perf(root: &Path, options: &EncodePerfOptions) -> Result<()> {
    let work = root.join("target/encode-perf");
    ensure_dir(&work)?;
    let splot = crate::conformance::build_splot_binary(root, true)?;
    if options.coverage {
        return run_coverage(&splot, &work);
    }
    let baseline_path = root.join(BASELINE_REL);
    let mut baseline: Baseline = load_toml(&baseline_path)?;
    let dr = perf::dynamorio();
    if options.parallel && dr.is_none() {
        bail!("encode-perf --parallel requires DynamoRIO. Set DYNAMORIO_HOME to a release.");
    }
    if options.bless && dr.is_none() {
        bail!("encode-perf --bless requires DynamoRIO; set DYNAMORIO_HOME to a release");
    }
    let client = match &dr {
        Some((home, drrun)) => Some((
            drrun.clone(),
            perf::build_client(root, home, &work.join("perf-client"))?,
        )),
        None => None,
    };
    let mut regressions = Vec::new();
    println!(
        "{:<15} {:>6} {:>9} {:>15} {:>15} {:>8}  sha256",
        "clip", "preset", "fps", "instructions", "baseline", "delta%"
    );
    for &(name, width, height, frames, presets) in &CLIPS {
        let input = work.join(format!("{name}.y4m"));
        write_bytes(&input, synthetic_y4m(width, height, frames))?;
        for &preset in presets {
            let output = work.join(format!("{name}-p{preset}.ivf"));
            let args = encode_args(preset, &input, &output);
            let (mut best, mut retired) = (Duration::MAX, None::<u64>);
            for _ in 0..options.runs.max(1) {
                let (wall, count) = timed_run(&splot, &args)?;
                best = best.min(wall);
                retired = match (retired, count) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            let fps = frames as f64 / best.as_secs_f64();
            let sha = sha256_hex(&read_bytes(&output)?);
            let row = baseline
                .row
                .iter_mut()
                .find(|r| r.clip == name && r.preset == preset);
            let base = row.as_ref().map_or(0, |r| r.ir_stable);
            let (count, delta) = match &client {
                Some((drrun, lib)) => {
                    let m = if options.parallel {
                        perf::measure_parallel(drrun, lib, &splot, |cpu| {
                            encode_args(
                                preset,
                                &input,
                                &output.with_extension(format!("{cpu}.ivf")),
                            )
                        })?
                    } else {
                        perf::min(&perf::measure_runs(drrun, lib, &splot, &args)?)?
                    };
                    (Some(m), (base != 0).then(|| perf::delta_pct(base, m)))
                }
                None => (retired, None),
            };
            let shown = count.map_or_else(|| "-".to_owned(), |c| c.to_string());
            let d_str = delta.map_or_else(|| "-".to_owned(), |d| format!("{d:+.3}"));
            println!("{name:<15} {preset:>6} {fps:>9.3} {shown:>15} {base:>15} {d_str:>8}  {sha}");
            match (options.bless, row, count) {
                (true, Some(r), Some(m)) => r.ir_stable = m,
                (true, None, Some(m)) => baseline.row.push(Row {
                    clip: name.to_owned(),
                    preset,
                    ir_stable: m,
                }),
                _ => {}
            }
            if let Some(d) = delta
                && d > TOLERANCE_PCT
            {
                regressions.push(format!("{name} p{preset}: {d:+.3}%"));
            }
        }
    }
    if client.is_none() {
        println!("encode-perf: instruction counts are informational (no DynamoRIO)");
    }
    if options.bless {
        let body = toml::to_string(&baseline).context("serialize encode baseline")?;
        write_bytes(&baseline_path, format!("{BASELINE_HEADER}\n{body}"))?;
        println!("encode-perf: blessed {BASELINE_REL}");
        return Ok(());
    }
    if !regressions.is_empty() {
        bail!(
            "encode instruction count regressed beyond {TOLERANCE_PCT}%: {}",
            regressions.join(", ")
        );
    }
    Ok(())
}

fn run_coverage(splot: &Path, work: &Path) -> Result<()> {
    let (name, width, height, frames, _) = COVERAGE_CLIP;
    let input = work.join(format!("{name}.y4m"));
    write_bytes(&input, synthetic_y4m(width, height, frames))?;
    let args = encode_args(6, &input, &work.join(format!("{name}.ivf")));
    let profile = if cfg!(target_os = "macos") {
        sample_macos(splot, &args, &work.join("coverage.sample.txt"))?
    } else {
        sample_perf(splot, &args, &work.join("coverage.perf.data"))?
    };
    let total: f64 = profile.iter().map(|(_, w)| w).sum();
    let (mut simd, mut scalar, mut rows) = (0.0, 0.0, Vec::new());
    for (sym, w) in &profile {
        let kind = if SIMD_KERNELS.iter().any(|k| kernel_matches(sym, k)) {
            Kind::Simd
        } else if SCALAR_KERNELS.iter().any(|k| kernel_matches(sym, k)) {
            Kind::Scalar
        } else {
            continue;
        };
        if kind == Kind::Simd {
            simd += w;
        } else {
            scalar += w;
        }
        rows.push((sym.as_str(), *w, kind));
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (sym, w, kind) in rows.iter().take(25) {
        println!("{:>7.2}%  {kind:?}  {sym}", w / total * 100.0);
    }
    let kernel = simd + scalar;
    if kernel == 0.0 {
        bail!(
            "no allow-listed kernel symbol in the profile; the release profile strips \
             symbols, so run with CARGO_PROFILE_RELEASE_STRIP=false"
        );
    }
    println!(
        "kernel samples {:.1}% of all; SIMD share {:.1}% of kernel samples",
        kernel / total * 100.0,
        simd / kernel * 100.0
    );
    Ok(())
}

fn sample_macos(splot: &Path, args: &[OsString], report: &Path) -> Result<Vec<(String, f64)>> {
    let mut child = Command::new(splot)
        .args(args)
        .spawn()
        .context("spawn splot encode")?;
    let status = Command::new("/usr/bin/sample")
        .arg(child.id().to_string())
        .args(["120", "1", "-mayDie", "-file"])
        .arg(report)
        .output()
        .context("spawn sample")?;
    if !child.wait().context("wait for splot encode")?.success() || !status.status.success() {
        bail!("coverage encode or sample failed");
    }
    let text = std::fs::read_to_string(report)?;
    let (_, section) = text
        .split_once("Sort by top of stack")
        .context("sample report has no top-of-stack section")?;
    Ok(section
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let (sym, count) = l.trim().rsplit_once(char::is_whitespace)?;
            Some((sym.trim().to_owned(), count.parse().ok()?))
        })
        .collect())
}

fn sample_perf(splot: &Path, args: &[OsString], data: &Path) -> Result<Vec<(String, f64)>> {
    let rec = Command::new("perf")
        .args(["record", "-o"])
        .arg(data)
        .arg("--")
        .arg(splot)
        .args(args)
        .output()
        .context("spawn perf record")?;
    if !rec.status.success() {
        bail!(
            "perf record failed: {}",
            String::from_utf8_lossy(&rec.stderr)
        );
    }
    let rep = Command::new("perf")
        .args([
            "report",
            "--stdio",
            "--no-children",
            "--sort",
            "symbol",
            "-i",
        ])
        .arg(data)
        .output()
        .context("spawn perf report")?;
    Ok(String::from_utf8_lossy(&rep.stdout)
        .lines()
        .filter_map(|l| {
            let (pct, sym) = l.trim().split_once('%')?;
            Some((
                sym.trim().strip_prefix("[.]")?.trim().to_owned(),
                pct.trim().parse().ok()?,
            ))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{kernel_matches, synthetic_y4m};

    #[test]
    fn kernel_matching_and_synthetic_y4m() {
        let v0 = "_RNvNtNtCs1_12splot_encode7kernels17forward_transform12forward_simd";
        assert!(kernel_matches(v0, "forward_transform::forward_simd"));
        assert!(kernel_matches(v0, "forward_transform::"));
        assert!(!kernel_matches(v0, "forward_transform::forward_lanes"));
        let dm = "splot_recon::intra_directional_angle::write_middle";
        assert!(kernel_matches(dm, "intra_directional_angle::"));
        assert!(!kernel_matches(dm, "intra_directional::"));
        assert!(!kernel_matches(
            "_RNvCs1_11splot_recon23intra_directional_angle",
            "intra_directional::"
        ));
        for sym in [
            "_RNvNtNtCs1_12splot_encode7kernels8quantize13quantize_simd",
            "_ZN12splot_encode7kernels8quantize13quantize_simd17h0123456789abcdefE",
        ] {
            assert!(kernel_matches(sym, "quantize::"), "{sym}");
        }
        for sym in [
            "_RNvMs5_NtCs1_12splot_encode11intra_frameNtB5_19SourceResidualCoder8quantize",
            "_RNvXs_NtCs1_12splot_encode7kernelsNtB4_11SimdKernelsNtB4_14EncoderKernels8quantize",
            "_ZN12splot_encode11intra_frame19SourceResidualCoder8quantize17h0123456789abcdefE",
        ] {
            assert!(!kernel_matches(sym, "quantize::"), "{sym}");
        }
        let clip = synthetic_y4m(16, 8, 2);
        let header = b"YUV4MPEG2 W16 H8 F30:1 Ip A1:1 C420jpeg\n";
        assert!(clip.starts_with(header));
        assert_eq!(clip.len(), header.len() + 2 * (6 + 16 * 8 * 3 / 2));
    }
}
