// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Local luma BD-rate (`cargo xtask bd-rate`).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::util::{ensure_dir, read_bytes, run_checked, write_bytes, ws_args};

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
    Some((mean(test, lo_t, hi_t)? - mean(anchor, lo_a, hi_a)?).exp_m1() * 100.0)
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
    use super::{bd_rate, luma_psnr, run_directory, y4m_luma};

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
    fn bd_rate_uses_the_common_range_even_for_close_points() {
        let close = [(150.0, 45.0), (165.0, 45.1), (180.0, 45.2), (205.0, 45.3)];
        let delta = bd_rate(&close, &close.map(|(r, q)| (0.99 * r, q))).unwrap();
        assert!((delta + 1.0).abs() < 1e-6, "{delta}%");
        let repeated = [(150.0, 45.0), (165.0, 48.0), (180.0, 52.0), (205.0, 52.0)];
        assert!(bd_rate(&close, &repeated).is_none());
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
