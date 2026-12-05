// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Local luma BD-rate (`cargo xtask bd-rate`).
//!
//! Encodes one 8-bit or 10-bit 4:2:0 Y4M clip (default: the synthetic
//! `encode-perf` clip) at four or more QPs with the release `splot`, and the
//! same QPs with the anchor: `avmenc` (path in `AVMENC`) or, with
//! `--baseline`, another `splot` binary that takes the same `--encoder-arg`s.
//! Every stream is decoded by `splot decode`, its luma PSNR is measured
//! against the source, and the BD-rate of `splot` against the anchor is
//! printed (negative = fewer bits at equal PSNR). Local only; never in CI.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

/// Options of `cargo xtask bd-rate`.
pub(crate) struct BdRateOptions {
    /// Source clip; `None` writes the synthetic clip.
    pub(crate) clip: Option<PathBuf>,
    /// Frames to encode.
    pub(crate) frames: usize,
    /// `splot` preset.
    pub(crate) preset: u8,
    /// `avmenc --cpu-used`.
    pub(crate) cpu_used: u8,
    /// Quantizer indices, at least four.
    pub(crate) qps: Vec<u16>,
    /// Code every frame as a key frame.
    pub(crate) intra: bool,
    /// Anchor `splot` binary instead of `avmenc`.
    pub(crate) baseline: Option<PathBuf>,
    /// Extra `splot encode` arguments of both `splot` curves.
    pub(crate) encoder_args: Vec<String>,
}

/// The encoder that produces one curve.
enum Encoder<'a> {
    Splot(&'a Path),
    Avm(&'a Path),
}

/// Runs the BD-rate comparison.
///
/// # Errors
/// Returns an error for fewer than four QPs, a clip that is not 8-bit or
/// 10-bit 4:2:0, a missing anchor, encoder arguments with the `avmenc` anchor,
/// or a failed encode or decode.
pub(crate) fn run_bd_rate(root: &Path, options: &BdRateOptions) -> Result<()> {
    if options.qps.len() < 4 {
        bail!("bd-rate needs at least four --qp values");
    }
    let work = run_directory(&root.join("target").join("bd-rate"))?;
    println!("bd-rate streams in {}", work.display());
    let clip = if let Some(clip) = &options.clip {
        clip.clone()
    } else {
        let path = work.join("synthetic-352x288.y4m");
        let clip = crate::encode_perf::synthetic_y4m(352, 288, options.frames);
        std::fs::write(&path, clip).with_context(|| format!("write {}", path.display()))?;
        path
    };
    let source = std::fs::read(&clip).with_context(|| format!("read {}", clip.display()))?;
    let source = y4m_luma(&source, options.frames)?;
    let splot = crate::conformance::build_splot_binary(root, true)?;
    let avmenc = std::env::var_os("AVMENC").map(PathBuf::from);
    let anchor = match (&options.baseline, &avmenc) {
        (Some(baseline), _) => Encoder::Splot(baseline),
        (None, Some(avmenc)) => Encoder::Avm(avmenc),
        (None, None) => bail!("set AVMENC to an avmenc binary, or pass --baseline <splot>"),
    };
    if matches!(anchor, Encoder::Avm(_)) && !options.encoder_args.is_empty() {
        bail!("--encoder-arg needs a --baseline splot anchor");
    }
    let mut curves = Vec::new();
    for (name, encoder) in [("splot", Encoder::Splot(&splot)), ("anchor", anchor)] {
        let mut points = Vec::new();
        for &qp in &options.qps {
            let ivf = work.join(format!("{name}-q{qp}.ivf"));
            let status = Command::new(match encoder {
                Encoder::Splot(binary) | Encoder::Avm(binary) => binary,
            })
            .args(encode_args(&encoder, options, qp, &clip, &ivf))
            .output()
            .context("spawn encoder")?;
            if !status.status.success() {
                bail!(
                    "{name} qp {qp} failed:\n{}",
                    String::from_utf8_lossy(&status.stderr)
                );
            }
            let bytes = std::fs::metadata(&ivf)?.len();
            let decoded = Command::new(&splot)
                .args(["decode", "-o", "-"])
                .arg(&ivf)
                .output()
                .context("spawn splot decode")?;
            if !decoded.status.success() {
                bail!("decode of {} failed", ivf.display());
            }
            let psnr = luma_psnr(&source, &y4m_luma(&decoded.stdout, options.frames)?)?;
            let frames = source.planes.len();
            let kbits = bytes as f64 * 8.0 / 1000.0 / frames as f64;
            println!("{name:<6} qp {qp:>3}: {kbits:>9.2} kbit/frame  Y-PSNR {psnr:>6.2}");
            points.push((kbits, psnr));
        }
        curves.push(points);
    }
    let rate = bd_rate(&curves[1], &curves[0])
        .context("the two curves share no PSNR range; widen the QPs")?;
    println!("BD-rate splot vs anchor (luma): {rate:+.2}%");
    Ok(())
}

/// A new directory `run-<pid>` (or `run-<pid>-<n>` for the first free `n`)
/// under `parent`, created exclusively so no other run shares it.
fn run_directory(parent: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let pid = std::process::id();
    for n in 0.. {
        let name = if n == 0 {
            format!("run-{pid}")
        } else {
            format!("run-{pid}-{n}")
        };
        let path = parent.join(name);
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", path.display()));
            }
        }
    }
    bail!("no free run directory under {}", parent.display())
}

/// The encode command line for `encoder` at `qp`.
fn encode_args(
    encoder: &Encoder<'_>,
    options: &BdRateOptions,
    qp: u16,
    clip: &Path,
    ivf: &Path,
) -> Vec<OsString> {
    let frames = options.frames.to_string();
    let mut args: Vec<OsString> = Vec::new();
    match encoder {
        Encoder::Splot(_) => {
            let keyint = if options.intra { "1" } else { "30" };
            args.push("encode".into());
            args.extend(options.encoder_args.iter().map(OsString::from));
            args.extend(
                [
                    "--threads",
                    "1",
                    "--limit",
                    &frames,
                    "--keyint",
                    keyint,
                    "--preset",
                    &options.preset.to_string(),
                    "--qp",
                    &qp.to_string(),
                    "-o",
                ]
                .map(OsString::from),
            );
            args.push(ivf.into());
            args.push(clip.into());
        }
        Encoder::Avm(_) => {
            args.push(clip.into());
            args.push("-o".into());
            args.push(ivf.into());
            args.extend(
                [
                    "--ivf".to_owned(),
                    "-q".to_owned(),
                    format!("--limit={frames}"),
                    "--end-usage=q".to_owned(),
                    format!("--qp={qp}"),
                    format!("--cpu-used={}", options.cpu_used),
                    format!("--kf-max-dist={}", if options.intra { 0 } else { 30 }),
                    format!("--lag-in-frames={}", if options.intra { 0 } else { 16 }),
                ]
                .map(OsString::from),
            );
        }
    }
    args
}

/// The luma of a Y4M clip.
struct Luma {
    width: usize,
    height: usize,
    /// The largest sample value.
    max: u16,
    planes: Vec<Vec<u16>>,
}

/// The first `limit` luma planes of an 8-bit or 10-bit 4:2:0 Y4M clip.
fn y4m_luma(data: &[u8], limit: usize) -> Result<Luma> {
    let header_end = data
        .iter()
        .position(|&b| b == b'\n')
        .context("Y4M header has no newline")?;
    let header = std::str::from_utf8(&data[..header_end]).context("Y4M header is not UTF-8")?;
    let field = |tag: char| {
        header
            .split_whitespace()
            .find_map(|field| field.strip_prefix(tag))
    };
    let width: usize = field('W').context("Y4M W")?.parse()?;
    let height: usize = field('H').context("Y4M H")?.parse()?;
    let colour = field('C')
        .or_else(|| {
            header
                .split_whitespace()
                .find_map(|field| field.strip_prefix("XYSCSS="))
        })
        .map(str::to_ascii_lowercase);
    let bytes: usize = match colour.as_deref() {
        None | Some("420" | "420jpeg" | "420mpeg2" | "420paldv") => 1,
        Some("420p10") => 2,
        Some(c) => bail!("bd-rate measures 8-bit and 10-bit 4:2:0 clips only, not {c}"),
    };
    let too_large = || anyhow::anyhow!("Y4M frame size {width}x{height} overflows");
    let luma_bytes = width
        .checked_mul(height)
        .and_then(|samples| samples.checked_mul(bytes))
        .ok_or_else(too_large)?;
    let frame = width
        .div_ceil(2)
        .checked_mul(height.div_ceil(2))
        .and_then(|chroma| chroma.checked_mul(2 * bytes))
        .and_then(|chroma| chroma.checked_add(luma_bytes))
        .ok_or_else(too_large)?;
    let mut pos = header_end + 1;
    let mut planes = Vec::new();
    while planes.len() < limit && pos < data.len() {
        let line = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .context("Y4M frame header has no newline")?;
        pos += line + 1;
        let luma = pos
            .checked_add(luma_bytes)
            .and_then(|end| data.get(pos..end))
            .context("Y4M frame is truncated")?;
        planes.push(match bytes {
            1 => luma.iter().map(|&b| u16::from(b)).collect(),
            _ => luma
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect(),
        });
        pos = pos.saturating_add(frame);
    }
    if planes.is_empty() {
        bail!("Y4M clip has no frames");
    }
    Ok(Luma {
        width,
        height,
        max: if bytes == 1 { 255 } else { 1023 },
        planes,
    })
}

/// The mean per-frame luma PSNR of `decoded` against `source`.
fn luma_psnr(source: &Luma, decoded: &Luma) -> Result<f64> {
    if (decoded.width, decoded.height, decoded.max) != (source.width, source.height, source.max) {
        bail!("decoded stream has another size or bit depth than the source");
    }
    if decoded.planes.len() < source.planes.len() {
        bail!("decoded stream has fewer frames than the source");
    }
    let peak = f64::from(source.max).powi(2);
    let mut sum = 0.0;
    for (src, out) in source.planes.iter().zip(&decoded.planes) {
        let sse: u64 = src
            .iter()
            .zip(out)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
            .sum();
        let mse = sse as f64 / (source.width * source.height) as f64;
        sum += if mse == 0.0 {
            100.0
        } else {
            10.0 * (peak / mse).log10()
        };
    }
    Ok(sum / source.planes.len() as f64)
}

/// The Bjontegaard rate difference of `test` against `anchor` in percent:
/// a least-squares cubic of log rate over PSNR per curve, averaged over the
/// shared PSNR range. Points are `(rate, psnr)`; `None` without overlap.
fn bd_rate(anchor: &[(f64, f64)], test: &[(f64, f64)]) -> Option<f64> {
    let range = |points: &[(f64, f64)]| {
        points
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), &(_, p)| {
                (lo.min(p), hi.max(p))
            })
    };
    let ((lo_a, hi_a), (lo_t, hi_t)) = (range(anchor), range(test));
    let (lo, hi) = (lo_a.max(lo_t), hi_a.min(hi_t));
    if hi <= lo {
        return None;
    }
    let integral = |points: &[(f64, f64)]| -> Option<f64> {
        let c = cubic_fit(points)?;
        let antiderivative = |x: f64| {
            (0..4)
                .map(|k| c[k] * x.powi(k as i32 + 1) / (k + 1) as f64)
                .sum::<f64>()
        };
        Some(antiderivative(hi) - antiderivative(lo))
    };
    let diff = (integral(test)? - integral(anchor)?) / (hi - lo);
    Some((diff.exp() - 1.0) * 100.0)
}

/// Least-squares `ln(rate) = c0 + c1 p + c2 p^2 + c3 p^3` over `(rate, p)`.
fn cubic_fit(points: &[(f64, f64)]) -> Option<[f64; 4]> {
    let mut m = [[0.0f64; 5]; 4];
    for &(rate, p) in points {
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
                let factor = m[row][col] / m[col][col];
                let pivot_row = m[col];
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
    use super::{Luma, bd_rate, luma_psnr, run_directory, y4m_luma};

    #[test]
    fn each_run_gets_a_new_directory() {
        let parent = std::env::temp_dir().join(format!("splot-bd-rate-{}", std::process::id()));
        let first = run_directory(&parent).unwrap();
        let second = run_directory(&parent).unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    /// A Y4M clip of `colour`, `width x height`, with `frames` of
    /// `bytes_per_sample`-byte samples: luma `k` of frame `f` is `f * 100 + k`
    /// and chroma is `7`.
    fn y4m(colour: &str, (width, height): (usize, usize), frames: usize, bytes: usize) -> Vec<u8> {
        let mut data = format!("YUV4MPEG2 W{width} H{height} F25:1 C{colour}\n").into_bytes();
        let chroma = 2 * width.div_ceil(2) * height.div_ceil(2);
        for frame in 0..frames {
            data.extend_from_slice(b"FRAME\n");
            let samples = (0..width * height)
                .map(|k| (frame * 100 + k) as u16)
                .chain(core::iter::repeat_n(7, chroma));
            for sample in samples {
                data.extend_from_slice(&sample.to_le_bytes()[..bytes]);
            }
        }
        data
    }

    #[test]
    fn ten_bit_clips_read_and_measure_at_their_peak() {
        let clip = y4m("420p10", (3, 3), 2, 2);
        let luma = y4m_luma(&clip, 8).unwrap();
        assert_eq!((luma.width, luma.height, luma.max), (3, 3, 1023));
        let expected: Vec<Vec<u16>> = (0..2)
            .map(|f| (0..9).map(|k| f * 100 + k).collect())
            .collect();
        assert_eq!(luma.planes, expected);
        let mut decoded = Luma {
            planes: luma.planes.clone(),
            ..luma
        };
        let source = y4m_luma(&clip, 8).unwrap();
        for plane in &mut decoded.planes {
            plane[4] += 10;
        }
        let psnr = luma_psnr(&source, &decoded).unwrap();
        let expected = 10.0 * (1023.0f64 * 1023.0 * 9.0 / 100.0).log10();
        assert!((psnr - expected).abs() < 1e-9, "{psnr} {expected}");
        assert!(y4m_luma(&y4m("420p12", (3, 3), 1, 2), 8).is_err());
        assert!(y4m_luma(&y4m("422", (3, 3), 1, 1), 8).is_err());
        assert!(y4m_luma(&y4m("420p9", (3, 3), 1, 2), 8).is_err());
        let mut cut = y4m("420p10", (3, 3), 1, 2);
        cut.truncate(cut.iter().rposition(|&b| b == b'\n').unwrap() + 2);
        assert!(
            y4m_luma(&cut, 8).is_err(),
            "a frame cut inside a luma sample"
        );
        let extension =
            String::from_utf8(clip.clone())
                .unwrap()
                .replacen(" C420p10", " XYSCSS=420P10", 1);
        assert_eq!(
            y4m_luma(extension.as_bytes(), 8).unwrap().planes,
            source.planes
        );
        let paldv = y4m_luma(&y4m("420paldv", (3, 3), 2, 1), 8).unwrap();
        assert_eq!((paldv.max, paldv.planes.len()), (255, 2));
        assert_eq!(paldv.planes[1], (100..109).collect::<Vec<u16>>());
    }

    #[test]
    fn bd_rate_of_a_scaled_curve_is_the_scale() {
        let anchor = [(100.0, 30.0), (200.0, 33.0), (400.0, 36.0), (800.0, 39.0)];
        let test = anchor.map(|(rate, psnr)| (rate * 0.9, psnr));
        let rate = bd_rate(&anchor, &test).unwrap_or(f64::NAN);
        assert!((rate + 10.0).abs() < 1e-6, "{rate}");
        assert_eq!(bd_rate(&anchor, &[(1.0, 50.0), (2.0, 51.0)]), None);
    }
}
