// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{Error, Result};

#[derive(Default)]
pub(super) struct Tail {
    previous: Option<usize>,
    last: Option<usize>,
    invalid: bool,
    root: bool,
}

impl Tail {
    pub(super) fn trial(estimated: bool) -> Result<Option<Self>> {
        let root = match std::env::var("SPLOT_RND_END_KEY").as_deref() {
            Ok("stock") | Err(_) => return Ok(None),
            Ok("linear") if !estimated => false,
            Ok("root") if !estimated => true,
            _ => {
                return Err(Error::Unsupported {
                    what: "expected a coded terminal key trial",
                });
            }
        };
        Ok(Some(Self {
            root,
            ..Self::default()
        }))
    }

    pub(super) fn key(&mut self, display: u64, closed: bool) {
        let Ok(at) = usize::try_from(display) else {
            self.invalid = true;
            return;
        };
        self.invalid |= !closed || self.last.map_or(at != 0, |prev| prev >= at);
        self.previous = self.last.replace(at);
    }

    pub(super) fn apply(&self, weights: &mut [u64]) -> Option<(usize, u64)> {
        let start = self.last?;
        let period = start.checked_sub(self.previous?)?;
        let count = weights.len().checked_sub(start)?;
        if self.invalid || count == 0 || count >= period || weights[start] == 0 {
            return None;
        }
        let sum = |items: &[u64]| items.iter().map(|&v| u128::from(v)).sum::<u128>();
        let prefix = sum(&weights[..start]);
        let n = start as u128;
        let m = count as u128;
        let horizon = period as u128;
        let expected = prefix / n * m + prefix % n * m / n;
        let excess = sum(&weights[start..]).saturating_sub(expected);
        let room = u128::from(weights[start]).saturating_sub(prefix.div_ceil(n));
        let retained = if self.root {
            ((m << 64) / horizon).isqrt()
        } else {
            (m << 32) / horizon
        };
        let discount = (room.min(excess) * ((1 << 32) - retained)) >> 32;
        if discount == 0 {
            return None;
        }
        weights[start] -= discount as u64;
        Some((start, weights[start]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(events: &[u64], root: bool) -> Tail {
        let mut tail = Tail {
            root,
            ..Tail::default()
        };
        for &idx in events {
            tail.key(idx, true);
        }
        tail
    }

    #[test]
    fn only_a_short_closed_key_above_the_mean_can_change() {
        let full = [40, 0, 0, 0, 90];
        for (root, after) in [(false, 30), (true, 50)] {
            let mut weights = full;
            let adjusted = trial(&[0, 4], root).apply(&mut weights);
            assert_eq!(adjusted, Some((4, after)));
            assert_eq!(weights, [40, 0, 0, 0, after]);
        }
        let mut forced = full;
        assert_eq!(trial(&[0, 2, 4], false).apply(&mut forced), Some((4, 50)));
        for keys in [
            &[0][..],
            &[0, 1],
            &[0, 2, 3],
            &[0, 4, 4],
            &[0, 4, 3],
            &[0, 5],
            &[0, 6],
            &[1, 4],
            &[],
        ] {
            let mut weights = full;
            assert_eq!(trial(keys, false).apply(&mut weights), None);
            assert_eq!(weights, full);
        }
        let mut open = trial(&[0], false);
        open.key(4, false);
        let mut weights = full;
        assert_eq!(open.apply(&mut weights), None);
        assert_eq!(weights, full);
    }

    #[test]
    fn the_discount_respects_the_terminal_excess_and_the_prefix_mean() {
        for (last, expected) in [
            (0, None),
            (10, None),
            (15, None),
            (20, None),
            (22, Some((4, 21))),
        ] {
            let mut weights = [20, 10, 5, 5, last, 0];
            assert_eq!(trial(&[0, 4], false).apply(&mut weights), expected);
        }
        let mut weights = [21, 10, 5, 5, 15, 1000];
        assert_eq!(trial(&[0, 4], false).apply(&mut weights), Some((4, 13)));
        assert_eq!(weights, [21, 10, 5, 5, 13, 1000]);
        let mut zero = [0; 16];
        assert_eq!(trial(&[0, 12], true).apply(&mut zero), None);
    }

    #[test]
    fn extremes_preserve_positive_mass_and_unchanged_inter_weights() {
        const BIG: u64 = u64::MAX;
        for root in [false, true] {
            let trial = trial(&[0, 7], root);
            let mut equal = [BIG; 10];
            assert_eq!(trial.apply(&mut equal), None);
            let mut weights = [BIG, 0, 0, BIG, 0, 0, BIG, BIG, BIG, BIG];
            let mut expected = weights;
            let (at, mass) = trial.apply(&mut weights).expect("missing discount");
            assert_eq!(at, 7);
            assert!((BIG / 3..BIG).contains(&mass));
            expected[7] = mass;
            assert_eq!(weights, expected);
        }
    }
}
