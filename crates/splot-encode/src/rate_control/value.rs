// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{Error, Result};

struct Group {
    start: usize,
    units: u64,
}

pub(super) struct Value {
    groups: Vec<Group>,
    next: usize,
    quality: bool,
    invalid: bool,
    trace: bool,
}

fn units(db: f64) -> Option<u64> {
    if db == f64::INFINITY {
        return Some(0);
    }
    if !db.is_finite() || db < 0.0 {
        return None;
    }
    let quarter = (db * 4.0).round().min(480.0) as u32;
    Some(u64::from(48 - quarter % 24) << (20 - quarter / 24))
}

impl Value {
    pub(super) fn trial(conflict: bool) -> Result<Option<Self>> {
        let quality = match std::env::var("SPLOT_RND_GROUP").as_deref() {
            Err(_) | Ok("off") => return Ok(None),
            Ok("time") if !conflict => false,
            Ok("error") if !conflict => true,
            _ => {
                return Err(Error::Unsupported {
                    what: "expected one group mass trial with a coded probe",
                });
            }
        };
        Ok(Some(Self::new(
            quality,
            std::env::var_os("SPLOT_OBSERVE").is_some(),
        )))
    }

    fn new(quality: bool, trace: bool) -> Self {
        Self {
            groups: Vec::new(),
            next: 0,
            quality,
            invalid: false,
            trace,
        }
    }

    pub(super) fn key(&mut self, display: u64, closed: bool) {
        if self.invalid
            || !closed
            || display != self.next as u64
            || self.groups.last().is_some_and(|g| g.start >= self.next)
        {
            self.invalid = true;
            return;
        }
        self.groups.push(Group {
            start: self.next,
            units: 0,
        });
    }

    pub(super) fn sample(&mut self, display: usize, db: f64, duplicate: bool) {
        let Some(group) = self.groups.last_mut() else {
            self.invalid = true;
            return;
        };
        self.invalid |= duplicate || display < group.start;
        self.next = self.next.max(display.saturating_add(1));
        let cost = if self.quality { units(db) } else { Some(1) };
        if self.trace {
            eprintln!(
                "group-error display={display} y={db} units={}",
                cost.unwrap_or(u64::MAX)
            );
        }
        if let Some(total) = cost.and_then(|v| group.units.checked_add(v)) {
            group.units = total;
        } else {
            self.invalid = true;
        }
    }

    pub(super) fn apply(mut self, weights: &mut [u64]) -> bool {
        if self.invalid
            || self.groups.len() < 2
            || self.next != weights.len()
            || weights.contains(&0)
        {
            return false;
        }
        let mut end = weights.len();
        for group in self.groups.iter_mut().rev() {
            let Some(frames) = weights.get(group.start..end) else {
                return false;
            };
            let sum = frames.iter().map(|&v| u128::from(v)).sum::<u128>();
            let Some(ratio) = (u128::from(group.units) << 48).checked_div(sum) else {
                return false;
            };
            let factor = ratio.isqrt() as u64;
            if factor == 0 || frames.iter().any(|b| b.checked_mul(factor).is_none()) {
                return false;
            }
            group.units = factor;
            end = group.start;
        }
        end = weights.len();
        for group in self.groups.iter().rev() {
            for b in &mut weights[group.start..end] {
                *b *= group.units;
            }
            if self.trace {
                eprintln!(
                    "group-price start={} end={end} factor={}",
                    group.start, group.units
                );
            }
            end = group.start;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(quality: bool) -> Value {
        let mut g = Value::new(quality, false);
        g.key(0, true);
        for i in [0, 2, 1] {
            g.sample(i, 30.0, false);
        }
        g.key(3, true);
        g.sample(3, 18.0, false);
        g
    }

    #[test]
    fn mass_changes_only_at_a_closed_boundary() {
        let mut bits = [1, 2, 9, 16];
        assert!(trial(false).apply(&mut bits));
        assert_eq!(bits, [1 << 23, 2 << 23, 9 << 23, 16 << 22]);
        let mut bits = [1, 2, 9, 16];
        assert!(trial(true).apply(&mut bits));
        assert_eq!(bits[1], 2 * bits[0]);
        assert_eq!(bits[2], 9 * bits[0]);
        assert_eq!(bits[3], 16 * bits[0]);
    }

    #[test]
    fn invalid_or_missing_data_cannot_partially_replace_a_group() {
        let mut bad = trial(true);
        bad.key(4, false);
        let mut late = trial(true);
        late.sample(2, 20.0, false);
        let mut missing = trial(true);
        missing.sample(3, f64::NAN, false);
        let mut duplicate = trial(false);
        duplicate.sample(3, 0.0, true);
        let mut absent = Value::new(true, false);
        absent.sample(0, 20.0, false);
        for trial in [bad, late, missing, duplicate, absent] {
            let mut bits = [1, 2, 9, 16];
            assert!(!trial.apply(&mut bits));
            assert_eq!(bits, [1, 2, 9, 16]);
        }
        for input in [
            [1, 2, 0, 16],
            [u64::MAX, u64::MAX, u64::MAX, 25],
            [1, 1, 1, 0],
        ] {
            let mut bits = input;
            assert!(!trial(false).apply(&mut bits));
            assert_eq!(bits, input);
        }
        let mut single = Value::new(true, false);
        single.key(0, true);
        single.sample(0, 20.0, false);
        let mut bits = [100];
        assert!(!single.apply(&mut bits));
        assert_eq!(bits, [100]);
    }

    #[test]
    fn quarter_db_grid_is_monotone_and_finite() {
        for bin in 0..=480 {
            let db = f64::from(bin) / 4.0;
            assert!(units(db) >= units(db + 0.25));
            if db <= 114.0 && bin % 24 == 0 {
                assert_eq!(units(db), units(db + 6.0).map(|v| v * 2));
            }
        }
        assert_eq!(units(f64::INFINITY), Some(0));
        assert_eq!(units(f64::NEG_INFINITY), None);
        assert_eq!(units(f64::NAN), None);
    }
}
