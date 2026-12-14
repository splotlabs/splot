// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Local luma BD-rate (`cargo xtask bd-rate`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use crate::util::{ensure_dir, read_bytes, write_bytes};

/// Options of `cargo xtask bd-rate`.
#[derive(clap::Args, Debug)]
pub(crate) struct BdRateOptions {
    /// 8-bit 4:2:0 Y4M source; default is the synthetic 352x288 clip.
    #[arg(long)]
    pub(crate) clip: Option<PathBuf>,
    /// Frames to encode.
    #[arg(long, default_value_t = 8)]
    pub(crate) frames: usize,
    /// `splot` preset.
    #[arg(long, default_value_t = 6)]
    pub(crate) preset: u8,
    /// `avmenc --cpu-used` of the AVM anchor.
    #[arg(long, default_value_t = 6)]
    pub(crate) cpu_used: u8,
    /// Quantizer indices (at least four).
    #[arg(long = "qp", value_delimiter = ',', default_values_t = [60u16, 90, 120, 150])]
    pub(crate) qps: Vec<u16>,
    /// Code every frame as a key frame.
    #[arg(long)]
    pub(crate) intra: bool,
    /// Anchor `splot` binary instead of `avmenc`.
    #[arg(long)]
    pub(crate) baseline: Option<PathBuf>,
    /// Extra `splot encode` argument of both `splot` curves; repeat for more (needs `--baseline`).
    #[arg(long = "encoder-arg", allow_hyphen_values = true)]
    pub(crate) encoder_args: Vec<String>,
}

enum Encoder<'a> {
    Splot(&'a Path),
    Avm(&'a Path),
}

/// Runs the BD-rate comparison.
pub(crate) fn run_bd_rate(root: &Path, options: &BdRateOptions) -> Result<()> {
    if options.qps.len() < 4 {
        bail!("bd-rate needs at least four --qp values");
    }
    let work = run_directory(&root.join("target/bd-rate"))?;
    println!("bd-rate streams in {}", work.display());
    let clip = if let Some(clip) = &options.clip {
        clip.clone()
    } else {
        let path = work.join("synthetic-352x288.y4m");
        write_bytes(
            &path,
            crate::encode_perf::synthetic_y4m(352, 288, options.frames),
        )?;
        path
    };
    let source = y4m_luma(&read_bytes(&clip)?, options.frames)?;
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
            let binary = match encoder {
                Encoder::Splot(b) | Encoder::Avm(b) => b,
            };
            let status = Command::new(binary)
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
            let kbits = bytes as f64 * 8.0 / 1000.0 / source.planes.len() as f64;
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
    encoder: &Encoder<'_>,
    options: &BdRateOptions,
    qp: u16,
    clip: &Path,
    ivf: &Path,
) -> Vec<OsString> {
    let frames = options.frames.to_string();
    match encoder {
        Encoder::Splot(_) => {
            let mut args: Vec<OsString> = vec!["encode".into()];
            args.extend(options.encoder_args.iter().map(OsString::from));
            args.extend(
                [
                    "--threads",
                    "1",
                    "--limit",
                    &frames,
                    "--keyint",
                    if options.intra { "1" } else { "30" },
                    "--preset",
                    &options.preset.to_string(),
                    "--qp",
                    &qp.to_string(),
                    "-o",
                ]
                .map(OsString::from),
            );
            args.extend([ivf.into(), clip.into()]);
            args
        }
        Encoder::Avm(_) => {
            let mut args: Vec<OsString> = vec![clip.into(), "-o".into(), ivf.into()];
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
            args
        }
    }
}

struct Luma {
    width: usize,
    height: usize,
    max: u16,
    planes: Vec<Vec<u16>>,
}

fn y4m_luma(data: &[u8], limit: usize) -> Result<Luma> {
    let header_end = data
        .iter()
        .position(|&b| b == b'\n')
        .context("Y4M header has no newline")?;
    let header = std::str::from_utf8(&data[..header_end]).context("Y4M header is not UTF-8")?;
    let field = |tag: &str| header.split_whitespace().find_map(|f| f.strip_prefix(tag));
    let width: usize = field("W").context("Y4M W")?.parse()?;
    let height: usize = field("H").context("Y4M H")?.parse()?;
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
        planes.push(match bytes {
            1 => luma.iter().map(|&b| u16::from(b)).collect(),
            _ => luma
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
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

fn luma_psnr(source: &Luma, decoded: &Luma) -> Result<f64> {
    if (decoded.width, decoded.height, decoded.max) != (source.width, source.height, source.max) {
        bail!("decoded stream has another size or bit depth than the source");
    }
    if decoded.planes.len() < source.planes.len() {
        bail!("decoded stream has fewer frames than the source");
    }
    let peak = f64::from(source.max).powi(2);
    let sum: f64 = source
        .planes
        .iter()
        .zip(&decoded.planes)
        .map(|(src, out)| {
            let sse: u64 = src
                .iter()
                .zip(out)
                .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
                .sum();
            let mse = sse as f64 / (source.width * source.height) as f64;
            if mse == 0.0 {
                100.0
            } else {
                10.0 * (peak / mse).log10()
            }
        })
        .sum();
    Ok(sum / source.planes.len() as f64)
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
    let integral = |pts: &[(f64, f64)]| -> Option<f64> {
        let c = cubic_fit(pts)?;
        let anti = |x: f64| {
            (0..4)
                .map(|k| c[k] * x.powi(k as i32 + 1) / (k + 1) as f64)
                .sum::<f64>()
        };
        Some(anti(hi) - anti(lo))
    };
    Some((((integral(test)? - integral(anchor)?) / (hi - lo)).exp() - 1.0) * 100.0)
}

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
    fn run_dir_y4m_psnr_and_bd_rate() {
        let parent = std::env::temp_dir().join(format!("splot-bd-rate-{}", std::process::id()));
        let (first, second) = (
            run_directory(&parent).unwrap(),
            run_directory(&parent).unwrap(),
        );
        assert!(first != second && first.is_dir() && second.is_dir());
        std::fs::remove_dir_all(&parent).unwrap();

        let clip = y4m("420p10", (3, 3), 2, 2);
        let luma = y4m_luma(&clip, 8).unwrap();
        assert_eq!((luma.width, luma.height, luma.max), (3, 3, 1023));
        assert_eq!(
            luma.planes,
            (0..2)
                .map(|f| (0..9).map(|k| f * 100 + k).collect::<Vec<u16>>())
                .collect::<Vec<_>>()
        );
        let mut decoded = Luma {
            planes: luma.planes.clone(),
            ..luma
        };
        let source = y4m_luma(&clip, 8).unwrap();
        for plane in &mut decoded.planes {
            plane[4] += 10;
        }
        let psnr = luma_psnr(&source, &decoded).unwrap();
        assert!((psnr - 10.0 * (1023.0f64 * 1023.0 * 9.0 / 100.0).log10()).abs() < 1e-9);
        for (c, b) in [("420p12", 2), ("422", 1), ("420p9", 2)] {
            assert!(y4m_luma(&y4m(c, (3, 3), 1, b), 8).is_err());
        }
        let mut cut = y4m("420p10", (3, 3), 1, 2);
        cut.truncate(cut.iter().rposition(|&b| b == b'\n').unwrap() + 2);
        assert!(y4m_luma(&cut, 8).is_err());
        let ext = String::from_utf8(clip)
            .unwrap()
            .replacen(" C420p10", " XYSCSS=420P10", 1);
        assert_eq!(y4m_luma(ext.as_bytes(), 8).unwrap().planes, source.planes);
        let paldv = y4m_luma(&y4m("420paldv", (3, 3), 2, 1), 8).unwrap();
        assert_eq!(
            (paldv.max, paldv.planes.len(), &paldv.planes[1][..]),
            (255, 2, &(100..109).collect::<Vec<u16>>()[..])
        );

        let anchor = [(100.0, 30.0), (200.0, 33.0), (400.0, 36.0), (800.0, 39.0)];
        let rate = bd_rate(&anchor, &anchor.map(|(r, p)| (r * 0.9, p))).unwrap_or(f64::NAN);
        assert!((rate + 10.0).abs() < 1e-6, "{rate}");
        assert_eq!(bd_rate(&anchor, &[(1.0, 50.0), (2.0, 51.0)]), None);
    }
}
