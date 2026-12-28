// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{first_fitting_qindex, max_qindex, step};
use crate::{Config, Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Opening {
    #[default]
    Legacy,
    Shared,
    Credit,
    Charge,
    Step(u16),
    Guard(u16),
}

impl Opening {
    pub(super) fn from_source(config: &Config, frame_bits: u64) -> Result<Self> {
        let q = || {
            let depth = config.bit_depth;
            let source = (config.width, config.height);
            let final_size = config.resized_dimensions().unwrap_or(source);
            let probe = crate::config::scale_dimensions(source.0, source.1, 16);
            let area = |(w, h): (u32, u32)| u128::from(w) * u128::from(h);
            let mass = config
                .first_pass
                .iter()
                .fold(0u128, |v, &x| v + u128::from(x));
            let Some(demand) = mass
                .checked_mul(area(final_size))
                .and_then(|n| n.checked_mul(u128::from(step(Config::FIRST_PASS_QP, depth))))
            else {
                return max_qindex(depth);
            };
            let funds = u128::from(frame_bits)
                .saturating_mul(config.first_pass.len() as u128)
                .saturating_mul(area(probe));
            first_fitting_qindex(1, max_qindex(depth), |b| {
                funds.saturating_mul(u128::from(step(b, depth))) >= demand
            })
        };
        Ok(match std::env::var("SPLOT_RND_OPEN").as_deref() {
            Ok("legacy") | Err(_) => Self::Legacy,
            Ok("single") => Self::Shared,
            Ok("credit") => Self::Credit,
            Ok("charge") => Self::Charge,
            Ok("step") => Self::Step(q()),
            Ok("guard") => Self::Guard(q()),
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown opening experiment",
                });
            }
        })
    }

    pub(super) fn lower_bound(self, change: bool) -> u16 {
        match self {
            Self::Step(q) if change => q,
            Self::Guard(q) => q,
            _ => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step_equivalence_and_endpoints() {
        for d in [crate::BitDepth::Eight, crate::BitDepth::Ten] {
            let mut last = 0;
            for q in 1..=max_qindex(d) {
                let value = step(q, d);
                assert!(value > 0 && value >= last);
                assert_eq!(
                    step(
                        first_fitting_qindex(1, max_qindex(d), |n| step(n, d) >= value),
                        d
                    ),
                    value
                );
                last = value;
            }
        }
        assert_eq!(
            4 * step(128, crate::BitDepth::Eight),
            step(176, crate::BitDepth::Ten)
        );
    }
}
