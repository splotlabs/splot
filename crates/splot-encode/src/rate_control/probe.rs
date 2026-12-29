// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{BitDepth, RateControlMode, first_fitting_qindex, max_qindex, step};
use crate::{Config, Error, Result};

pub(crate) struct Fixed(pub u16);

pub(crate) struct ReusedCosts {
    prior: Option<Box<super::Vbr>>,
    q: u16,
    report: bool,
}

impl ReusedCosts {
    pub(crate) fn new(config: &Config) -> Result<Option<Self>> {
        let mode = std::env::var("SPLOT_RND_ANALYSIS");
        let bad = Error::Unsupported {
            what: "lookahead test requires untraced aligned VBR with no opening model",
        };
        let price = match mode.as_deref() {
            Ok("encode") | Err(_) => return Ok(None),
            Ok("prior") => true,
            Ok("lookahead") => false,
            _ => return Err(bad),
        };
        let RateControlMode::Vbr { bitrate_kbps } = config.rate_control else {
            return Err(bad);
        };
        if std::env::var("SPLOT_RND_PLAN").as_deref() != Ok("aligned")
            || std::env::var_os("SPLOT_OBSERVE").is_some()
            || std::env::var_os("SPLOT_RND_OPEN").is_some()
        {
            return Err(bad);
        }
        Ok(Some(Self {
            q: qp(config)?,
            prior: if price {
                Some(Box::new(super::Vbr::new(bitrate_kbps, config.frame_rate)?))
            } else {
                None
            },
            report: std::env::var_os("SPLOT_RND_COST_LOG").is_some(),
        }))
    }

    pub(crate) fn weight(&self, info: &super::FramePlanInfo) -> u64 {
        let weight = self
            .prior
            .as_ref()
            .map_or(info.complexity, |vbr| vbr.predict(info, self.q))
            .clamp(1, u64::MAX - 1);
        if self.report {
            eprintln!(
                "cost display={} index={} kind={:?} layer={} screen={} complexity={} minimum={} weight={weight}",
                info.display_index,
                info.frame_index,
                info.frame_type,
                info.layer,
                info.is_screen,
                info.complexity,
                info.min_complexity
            );
        }
        weight
    }
}

impl super::RateController for Fixed {
    fn frame_qp(&mut self, _: &super::FramePlanInfo) -> u16 {
        self.0
    }
    fn window_base_qindex(&self) -> Option<u16> {
        Some(self.0)
    }
    fn update(&mut self, _: &super::FrameStats) {}
}

pub(crate) fn endpoint(config: &Config) -> Result<Option<Fixed>> {
    if config.first_pass.is_empty() {
        return Ok(None);
    }
    Ok(match std::env::var("SPLOT_RND_BOUND").as_deref() {
        Err(_) => None,
        Ok("best") => Some(Fixed(1)),
        Ok("probe") => Some(Fixed(qp(config)?)),
        Ok("worst") => Some(Fixed(max_qindex(config.bit_depth))),
        _ => {
            return Err(Error::Unsupported {
                what: "unknown quantizer bound",
            });
        }
    })
}

fn target(depth: BitDepth, size: (u32, u32), fps: (u32, u32), rate: u32, power: u32) -> u16 {
    // At equal bits per coded pixel, the probe's area cancels. Set the test
    // pivot at one bit per eight luma samples and bound travel to two octaves.
    let pivot = Config::FIRST_PASS_QP + max_qindex(depth) - max_qindex(BitDepth::Eight);
    let nominal = u128::from(step(pivot, depth)).pow(power);
    let need = u128::from(size.0) * u128::from(size.1) * u128::from(fps.0);
    let budget = 8 * 1000 * u128::from(rate) * u128::from(fps.1);
    first_fitting_qindex(pivot - 48, pivot + 48, |q| {
        budget * u128::from(step(q, depth)).pow(power) >= need.saturating_mul(nominal)
    })
}

pub(crate) fn qp(config: &Config) -> Result<u16> {
    let bad = Error::Unsupported {
        what: "invalid analysis quantizer",
    };
    let depth = config.bit_depth;
    let mode = std::env::var("SPLOT_RND_Q");
    Ok(match mode.as_deref() {
        Ok("legacy") | Err(_) => Config::FIRST_PASS_QP,
        Ok("depth") => Config::FIRST_PASS_QP + max_qindex(depth) - max_qindex(BitDepth::Eight),
        Ok(name @ ("bpp" | "damped")) => {
            let RateControlMode::Vbr { bitrate_kbps } = config.rate_control else {
                return Err(bad);
            };
            let size = config
                .resized_dimensions()
                .unwrap_or((config.width, config.height));
            target(
                depth,
                size,
                config.frame_rate,
                bitrate_kbps,
                if name == "bpp" { 1 } else { 2 },
            )
        }
        Ok(n) => n
            .parse::<u16>()
            .ok()
            .filter(|&q| (1..=max_qindex(depth)).contains(&q))
            .ok_or(bad)?,
    })
}

pub(crate) fn scale() -> Result<Option<u8>> {
    Ok(match std::env::var("SPLOT_RND_SCALE").as_deref() {
        Ok("half") | Err(_) => Some(16),
        Ok("full") => None,
        Ok(n) => Some(
            n.parse::<u8>()
                .ok()
                .filter(|d| (9..=16).contains(d))
                .ok_or(Error::Unsupported {
                    what: "invalid analysis scale",
                })?,
        ),
    })
}

pub(crate) fn size(config: &Config) -> Result<(u32, u32)> {
    let (w, h) = (config.width, config.height);
    Ok(scale()?.map_or((w, h), |d| crate::config::scale_dimensions(w, h, d)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rational_rate_sets_a_monotone_depth_relative_probe() {
        for p in [1, 2] {
            for depth in [BitDepth::Eight, BitDepth::Ten] {
                let pivot = if depth == BitDepth::Eight { 128 } else { 176 };
                assert_eq!(target(depth, (192, 128), (125, 1), 384, p), pivot);
                let mut prev = pivot + 48;
                for kbps in (1..=512).chain([1000, 1_000_000]) {
                    let q = target(depth, (193, 129), (30000, 1001), kbps, p);
                    assert!((pivot - 48..=prev).contains(&q));
                    prev = q;
                    let a = 8000u128 * u128::from(kbps) * 1001;
                    let b = 193u128 * 129 * 30000 * u128::from(step(pivot, depth)).pow(p);
                    let oracle = (pivot - 48..pivot + 48)
                        .find(|&k| a * u128::from(step(k, depth)).pow(p) >= b)
                        .unwrap_or(pivot + 48);
                    assert_eq!(q, oracle);
                }
                assert_eq!(prev, pivot - 48);
                assert_eq!(
                    target(depth, (16384, 16384), (u32::MAX, 1), 1, p),
                    pivot + 48
                );
            }
        }
    }
}
