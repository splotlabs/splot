// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{first_fitting_qindex, max_qindex, step};
use crate::{Config, Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Carry {
    #[default]
    Bounded,
    Credit,
    Signed,
}

impl Carry {
    pub(super) fn trial(clock: bool) -> Result<Self> {
        match std::env::var("SPLOT_RND_CARRY").as_deref() {
            Ok("bounded") | Err(_) => Ok(Self::Bounded),
            Ok("credit") if clock => Ok(Self::Credit),
            Ok("signed") if clock => Ok(Self::Signed),
            _ => Err(Error::Unsupported {
                what: "balance trial requires screen duration weights",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Page {
    #[default]
    None,
    Limit,
    Forecast,
    Both,
    Settle,
}

impl Page {
    pub(super) fn trial() -> Result<Self> {
        Ok(match std::env::var("SPLOT_RND_PAGE").as_deref() {
            Ok("stock") | Err(_) => Self::None,
            Ok("limit") => Self::Limit,
            Ok("forecast") => Self::Forecast,
            Ok("both") => Self::Both,
            Ok("settle") => Self::Settle,
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown page trial",
                });
            }
        })
    }

    pub(super) fn caps(
        self,
        mean: u64,
        grant: u64,
        changing: bool,
        frames: u64,
        funds: u64,
    ) -> (u64, u64) {
        if self == Self::None || frames == 0 {
            return (u64::MAX, u64::MAX);
        }
        let stretch = if changing {
            super::OPENING_FRAMES as u64
        } else {
            super::SCREEN_KEY_HORIZON_FRAMES
        };
        let horizon = mean.saturating_mul(frames.min(stretch));
        let extra = mean.saturating_mul(super::VBR_HORIZON_FRAMES as u64);
        let room = horizon.min(grant.saturating_add(extra)).min(funds);
        let price = if self == Self::Limit {
            u64::MAX
        } else {
            grant.max(mean).min(room)
        };
        let limit = if self == Self::Forecast {
            u64::MAX
        } else {
            room
        };
        (price, limit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Opening {
    #[default]
    Legacy,
    Shared,
    Charge,
    Step(u16),
    Guard(u16),
    Motion(u16),
    Residual,
    Transition,
    Run(u64),
    Warm(u16),
    Forward,
}

fn pressure(mass: u128, budget: u128, probe: u64, coded: u64) -> bool {
    if probe == 0 || probe > coded {
        return false;
    }
    let (a, b) = (u128::from(probe), u128::from(coded));
    mass > budget / b * a + budget % b * a / b
}

fn equivalent(probe: u64, trial: u64, elastic: bool) -> u64 {
    if elastic && trial < probe {
        (trial * probe).isqrt()
    } else {
        trial
    }
}

impl Opening {
    pub(super) fn from_source(config: &Config, frame_bits: u64) -> Result<Self> {
        let probe = super::probe::size(config)?;
        let qp = super::probe::qp(config)?;
        let source = (config.width, config.height);
        let final_size = config.resized_dimensions().unwrap_or(source);
        let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
        let mass = || {
            config
                .first_pass
                .iter()
                .map(|&x| u128::from(x))
                .sum::<u128>()
        };
        let budget = u128::from(frame_bits) * config.first_pass.len() as u128;
        let q = |elastic: bool| {
            let depth = config.bit_depth;
            let Some(demand) = mass()
                .checked_mul(u128::from(area(final_size)))
                .and_then(|n| n.checked_mul(u128::from(step(qp, depth))))
            else {
                return max_qindex(depth);
            };
            let funds = budget.saturating_mul(u128::from(area(probe)));
            first_fitting_qindex(1, max_qindex(depth), |b| {
                let effective = equivalent(step(qp, depth), step(b, depth), elastic);
                funds.saturating_mul(u128::from(effective)) >= demand
            })
        };
        Ok(match std::env::var("SPLOT_RND_OPEN").as_deref() {
            Ok("legacy") | Err(_) => Self::Legacy,
            Ok("single") => Self::Shared,
            Ok("charge") => Self::Charge,
            Ok("step") => Self::Step(q(false)),
            Ok("guard") => Self::Guard(q(false)),
            Ok("elastic") => Self::Guard(q(true)),
            Ok("motion") => Self::Motion(q(false)),
            Ok("joint") => Self::Motion(q(true)),
            Ok("residual") => Self::Residual,
            Ok("transition") => Self::Transition,
            Ok("run") => Self::Run(super::VBR_HORIZON_FRAMES as u64),
            Ok("pair") => Self::Run(2),
            Ok("warm") => Self::Warm(q(false)),
            Ok("forward") => Self::Forward,
            Ok("pressure") => {
                if pressure(mass(), budget, area(probe), area(final_size)) {
                    Self::Forward
                } else {
                    Self::Residual
                }
            }
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown opening experiment",
                });
            }
        })
    }

    pub(super) fn sampling(self) -> bool {
        matches!(
            self,
            Self::Forward | Self::Transition | Self::Run(_) | Self::Warm(_)
        )
    }

    pub(super) fn span(self) -> u64 {
        match self {
            Self::Run(span) => span,
            Self::Warm(_) => super::VBR_HORIZON_FRAMES as u64,
            _ => u64::MAX,
        }
    }

    pub(super) fn start(self) -> u16 {
        if let Self::Warm(q) = self { q } else { 1 }
    }

    pub(super) fn lower_bound(self, change: bool, observed: bool, counted: bool) -> u16 {
        match self {
            Self::Step(q) if change && !counted => q,
            Self::Guard(q) if !counted => q,
            Self::Motion(q) if change && !observed => q,
            _ => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_pressure_compares_sample_rates_without_rounding_or_overflow() {
        for (budget, probe, coded) in [(400, 1, 4), (403, 1, 4), (397, 8, 15), (220, 9, 9)] {
            let floor = budget * u128::from(probe) / u128::from(coded);
            assert!(!pressure(floor, budget, probe, coded));
            assert!(pressure(floor + 1, budget, probe, coded));
        }
        assert!(!pressure(u128::MAX, u128::MAX, u64::MAX, u64::MAX));
        assert!(pressure(u128::MAX, u128::MAX, u64::MAX - 1, u64::MAX));
        assert!(!pressure(1, 0, 0, 0));
        assert!(!pressure(1, 0, 3, 2));
    }
    #[test]
    fn movement_follows_committed_detail_only() {
        for change in [false, true] {
            for counted in [false, true] {
                for observed in [false, true] {
                    let floor = |o: Opening| o.lower_bound(change, observed, counted);
                    assert_eq!(floor(Opening::Legacy), 1);
                    assert_eq!(floor(Opening::Guard(123)), if counted { 1 } else { 123 });
                    assert_eq!(
                        floor(Opening::Step(123)),
                        if change && !counted { 123 } else { 1 }
                    );
                    assert_eq!(
                        floor(Opening::Motion(123)),
                        if change && !observed { 123 } else { 1 }
                    );
                }
            }
        }
    }

    #[test]
    fn elastic_estimate_is_monotone_and_joins_at_the_probe() {
        for d in [crate::BitDepth::Eight, crate::BitDepth::Ten] {
            for qp in 1..=max_qindex(d) {
                let mut last = 0;
                let p = step(qp, d);
                for q in 1..=max_qindex(d) {
                    let trial = step(q, d);
                    let value = equivalent(p, trial, true);
                    assert!(value >= last && value >= trial && value <= p.max(trial));
                    assert_eq!(equivalent(p, trial, false), trial);
                    if trial < p {
                        assert!(value * value <= trial * p);
                        assert!((value + 1).pow(2) > trial * p);
                    } else {
                        assert_eq!(value, trial);
                    }
                    last = value;
                }
            }
        }
    }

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

    #[test]
    fn price_and_recode_caps_are_independent() {
        let trial = |p: Page| p.caps(100, 400, true, 120, 4000);
        assert_eq!(trial(Page::None), (u64::MAX, u64::MAX));
        assert_eq!(trial(Page::Limit), (u64::MAX, 1200));
        assert_eq!(trial(Page::Forecast), (400, u64::MAX));
        assert_eq!(trial(Page::Both), (400, 1200));
        assert_eq!(Page::Settle.caps(100, 400, true, 1, 4000), (100, 100));
        assert_eq!(Page::Both.caps(100, 0, true, 120, 4000), (100, 800));
        assert_eq!(Page::Both.caps(100, 4000, true, 120, 4000), (2400, 2400));
        assert_eq!(Page::Both.caps(100, 4000, false, 120, 4000), (4000, 4000));
        assert_eq!(Page::Both.caps(100, u64::MAX, false, 120, 0), (0, 0));
        assert_eq!(
            Page::Both.caps(u64::MAX, u64::MAX, false, 120, 500),
            (500, 500)
        );
    }
}
