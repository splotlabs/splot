// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder speed harness (`cargo xtask encode-perf`).

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::conformance::build_splot_binary;
use crate::perf;
use crate::util::{
    ensure_dir, os_args, read_bytes, read_text, run_checked, run_cmd, sha256_hex, write_bytes,
    ws_args,
};

const ACCEPT_KEY: &str = "Encode-Perf-Accept";

type Clip = (&'static str, usize, usize, usize, &'static [u8]);
const CLIPS: [Clip; 3] = [
    ("inter-128x96", 128, 96, 4, &[6, 10]),
    ("intra-176x144", 176, 144, 1, &[6, 10]),
    ("intra-64x64", 64, 64, 1, &[0]),
];
const COVERAGE_CLIP: Clip = ("coverage-352x288", 352, 288, 8, &[6]);

const SIMD_KERNELS: &str = "SimdKernels distortion::sad_simd distortion::sad_kernel distortion::sad_row_kernel distortion::sse_simd distortion::sse_row_kernel distortion::satd_simd distortion::satd_kernel distortion::residual_simd forward_transform::forward_simd forward_transform::forward_lanes forward_transform::pair_sum_simd quantize::quantize_simd inverse_transform::inverse_transform_1d inverse_transform_2d_8bit:: subpel_mc:: dequant_process::dequantize_block cfl::reconstruct_cfl_planes cfl::cfl_predict_rows sample_range::u16_samples_exceed intra_directional_angle::predict_intra_directional_angle_rect_one_sided_idif_mrl_into intra_directional_angle::predict_intra_directional_angle_rect_one_sided_idif_into intra_directional_angle::write_bilinear_lines intra_directional_angle::write_middle_bilinear_lines intra_directional_angle::write_one_sided_idif_lines intra_directional_angle::write_middle_idif_lines intra_directional_angle::lines:: LineSample intra_ibp_angular::blend_rows_lanes intra_smooth::predict_smooth_u8 intra_smooth::smooth_lanes reconstruct::add_residual_u16";
const SCALAR_KERNELS: &str = "distortion:: forward_transform:: ForwardTransform2d::input quantize:: inverse_transform:: cfl:: intra_directional_angle:: intra_directional:: intra_ibp_angular:: intra_ibp_dc:: smooth::predict_intra_smooth_over_available_edges_into";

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

/// Generates a deterministic 8-bit 4:2:0 Y4M clip.
pub(crate) fn synthetic_y4m(width: usize, height: usize, frames: usize) -> Vec<u8> {
    let tri = |v: usize| {
        let m = v % 512;
        u8::try_from(if m < 256 { m } else { 511 - m }).unwrap_or(u8::MAX)
    };
    let tex = |x: usize, y: usize| {
        ((((x as u32).wrapping_mul(7919) ^ (y as u32).wrapping_mul(104_729))
            .wrapping_mul(2_654_435_761))
            >> 13) as usize
            & 31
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
    ws_args(
        &format!("encode --threads 1 --preset {preset} --qp 80"),
        &[input.as_os_str(), OsStr::new("-o"), output.as_os_str()],
    )
}

fn timed_run(splot: &Path, args: &[OsString]) -> Result<(Duration, Option<u64>)> {
    let start = Instant::now();
    let out = if cfg!(target_os = "macos") {
        let mut full = os_args(&["-l"], &[splot.as_os_str()]);
        full.extend(args.iter().cloned());
        run_checked("/usr/bin/time", None, &[], &full)?
    } else {
        run_checked(splot, None, &[], args)?
    };
    let (wall, stderr) = (start.elapsed(), String::from_utf8_lossy(&out.stderr));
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
    /// Revision to compare with. Without it, the counts are only printed.
    #[arg(long)]
    pub(crate) base: Option<String>,
    /// Release binary of the base revision to use without a build.
    #[arg(long, requires = "base")]
    pub(crate) base_bin: Option<PathBuf>,
    #[arg(long, requires = "base")]
    pub(crate) report_only: bool,
    #[arg(long, conflicts_with = "base")]
    pub(crate) coverage: bool,
    #[arg(long, default_value_t = 3)]
    pub(crate) runs: usize,
    /// Release binary to use without a build.
    #[arg(long)]
    pub(crate) head_bin: Option<PathBuf>,
}

fn row_name(clip: &str, preset: u8) -> String {
    format!("{clip}-p{preset}")
}

/// Runs the encoder speed harness.
pub(crate) fn run_encode_perf(root: &Path, options: &EncodePerfOptions) -> Result<()> {
    let work = root.join("target/encode-perf");
    ensure_dir(&work)?;
    let dr = perf::dynamorio();
    if options.base.is_some() && dr.is_none() {
        bail!("encode-perf --base requires DynamoRIO (set DYNAMORIO_HOME)");
    }
    let splot = options
        .head_bin
        .clone()
        .map_or_else(|| build_splot_binary(root, &["--release"]), Ok)?;
    if options.coverage {
        return run_coverage(&splot, &work);
    }
    let client = dr
        .map(|(h, d)| perf::build_client(root, &h, &work.join("perf-client")).map(|lib| (d, lib)))
        .transpose()?;
    let rows: Vec<String> = CLIPS
        .iter()
        .flat_map(|&(name, .., presets)| presets.iter().map(move |&p| row_name(name, p)))
        .collect();
    let base_bin = options.base_bin.as_deref();
    let base = options
        .base
        .as_ref()
        .map(|rev| perf::Base::new(root, rev, base_bin, &splot, ACCEPT_KEY, &rows))
        .transpose()?;
    println!(
        "encode-perf: base {}",
        base.as_ref()
            .map_or("none, the counts are informational", |b| &b.sha)
    );
    println!(
        "{:<15} {:>6} {:>9} {:>15} {:>15} {:>8} {:>8} {:>7} {:>8}  sha256",
        "clip", "preset", "fps", "head", "base", "delta%", "spread%", "limit%", "verdict"
    );
    let shown = |count: Option<u64>| count.map_or_else(|| "-".to_owned(), |c| c.to_string());
    let mut failed = false;
    for &(name, width, height, frames, presets) in &CLIPS {
        let input = work.join(format!("{name}.y4m"));
        write_bytes(&input, synthetic_y4m(width, height, frames))?;
        for &preset in presets {
            let row = row_name(name, preset);
            let output = work.join(format!("{row}.ivf"));
            let args = encode_args(preset, &input, &output);
            let (mut best, mut retired) = (Duration::MAX, None::<u64>);
            for _ in 0..options.runs.max(1) {
                let (wall, count) = timed_run(&splot, &args)?;
                best = best.min(wall);
                retired = retired.into_iter().chain(count).min();
            }
            let (fps, sha) = (
                frames as f64 / best.as_secs_f64(),
                sha256_hex(&read_bytes(&output)?),
            );
            let measure = |bin: &Path| {
                client.as_ref().map(|(drrun, lib)| {
                    perf::measure_parallel(drrun, lib, bin, |cpu| {
                        encode_args(preset, &input, &output.with_extension(format!("{cpu}.ivf")))
                    })
                })
            };
            let head = measure(&splot).transpose()?.map(|m| m.0).or(retired);
            print!("{name:<15} {preset:>6} {fps:>9.3} {:>15} ", shown(head));
            let base_run = base.as_ref().and_then(|b| Some((b, measure(&b.bin)?)));
            let (Some((base, base_run)), Some(head)) = (base_run, head) else {
                println!("{0:>15} {0:>8} {0:>8} {0:>7} {0:>8}  {sha}", "-");
                continue;
            };
            let (count, spread) = base_run?;
            let delta = perf::delta_pct(count, head);
            let accept = perf::accepted_pct(&base.accepts, &row);
            let (limit, verdict) = perf::judge_row(delta, spread, accept);
            let result = format!("{verdict:?}");
            println!("{count:>15} {delta:>+8.3} {spread:>8.4} {limit:>7.2} {result:>8}  {sha}");
            perf::annotate("encode-perf", &row, delta, verdict);
            failed |= verdict == perf::Verdict::Fail;
        }
    }
    for (row, pct, reason) in base.iter().flat_map(|b| &b.accepts) {
        println!("{ACCEPT_KEY}: {row} +{pct}% {reason}");
    }
    if failed && !options.report_only {
        bail!("encode instructions rose; see the table, or add an `{ACCEPT_KEY}:` trailer");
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
        let kind = if SIMD_KERNELS.split(' ').any(|k| kernel_matches(sym, k)) {
            simd += w;
            "Simd"
        } else if SCALAR_KERNELS.split(' ').any(|k| kernel_matches(sym, k)) {
            scalar += w;
            "Scalar"
        } else {
            continue;
        };
        rows.push((sym.as_str(), *w, kind));
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (sym, w, kind) in rows.iter().take(25) {
        println!("{:>7.2}%  {kind}  {sym}", w / total * 100.0);
    }
    let kernel = simd + scalar;
    if kernel == 0.0 {
        bail!(
            "no allow-listed kernel symbol in profile (run with CARGO_PROFILE_RELEASE_STRIP=false)"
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
    let sample_args = ws_args(
        &format!("{} 120 1 -mayDie -file", child.id()),
        &[report.as_os_str()],
    );
    let status = run_cmd("/usr/bin/sample", None, &[], &sample_args)?;
    if !child.wait().context("wait splot encode")?.success() || !status.status.success() {
        bail!("coverage encode or sample failed");
    }
    let text = read_text(report)?;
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
    let mut rec = ws_args(
        "record -o",
        &[data.as_os_str(), OsStr::new("--"), splot.as_os_str()],
    );
    rec.extend(args.iter().cloned());
    run_checked("perf", None, &[], &rec)?;
    let rep = run_cmd(
        "perf",
        None,
        &[],
        ws_args(
            "report --stdio --no-children --sort symbol -i",
            &[data.as_os_str()],
        ),
    )?;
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
        let dm = "splot_recon::intra_directional_angle::write_middle";
        assert!(
            kernel_matches(v0, "forward_transform::forward_simd")
                && kernel_matches(v0, "forward_transform::")
                && !kernel_matches(v0, "forward_transform::forward_lanes")
                && kernel_matches(dm, "intra_directional_angle::")
                && !kernel_matches(dm, "intra_directional::")
                && !kernel_matches(
                    "_RNvCs1_11splot_recon23intra_directional_angle",
                    "intra_directional::"
                )
        );
        for (sym, want) in [
            (
                "_RNvNtNtCs1_12splot_encode7kernels8quantize13quantize_simd",
                true,
            ),
            (
                "_ZN12splot_encode7kernels8quantize13quantize_simd17h0123456789abcdefE",
                true,
            ),
            (
                "_RNvMs5_NtCs1_12splot_encode11intra_frameNtB5_19SourceResidualCoder8quantize",
                false,
            ),
            (
                "_RNvXs_NtCs1_12splot_encode7kernelsNtB4_11SimdKernelsNtB4_14EncoderKernels8quantize",
                false,
            ),
            (
                "_ZN12splot_encode11intra_frame19SourceResidualCoder8quantize17h0123456789abcdefE",
                false,
            ),
        ] {
            assert_eq!(kernel_matches(sym, "quantize::"), want, "{sym}");
        }
        let clip = synthetic_y4m(16, 8, 2);
        let header = b"YUV4MPEG2 W16 H8 F30:1 Ip A1:1 C420jpeg\n";
        assert!(clip.starts_with(header) && clip.len() == header.len() + 2 * (6 + 16 * 8 * 3 / 2));
    }
}
