// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{Error, Result};

fn mix(weights: &[u64], quarters: u32) -> Vec<u64> {
    let total = weights.iter().map(|&x| u128::from(x)).sum::<u128>();
    if quarters == 0 || total == 0 {
        return vec![1; weights.len()];
    }
    if quarters == 4 {
        return weights.to_vec();
    }
    let factor = u128::from(quarters) * weights.len() as u128;
    let flat = u128::from(4 - quarters) * total;
    let weighted = |&w: &u64| u128::from(w) * factor + flat;
    let largest = weights.iter().map(weighted).max().unwrap_or_default();
    let shift = largest.ilog2().saturating_sub(63);
    weights
        .iter()
        .map(|w| ((weighted(w) >> shift) as u64).max(1))
        .collect()
}

pub(super) fn experiment(weights: &[u64]) -> Result<Option<Vec<u64>>> {
    Ok(match std::env::var("SPLOT_RND_WEIGHTS").as_deref() {
        Ok("uniform" | "0") => Some(mix(weights, 0)),
        Ok("1") => Some(mix(weights, 1)),
        Ok("2") => Some(mix(weights, 2)),
        Ok("3") => Some(mix(weights, 3)),
        Ok("4") => Some(mix(weights, 4)),
        Ok("probe") | Err(_) => None,
        _ => {
            return Err(Error::Unsupported {
                what: "unknown weight blend",
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalized_blend_is_additive() {
        for n in 0..=4 {
            assert_eq!(mix(&[], n), []);
            assert_eq!(mix(&[0; 2], n), [1, 1]);
            assert_eq!(
                mix(&[7; 3], n).windows(2).filter(|s| s[0] != s[1]).count(),
                0
            );
            let a = mix(&[1, 9], n);
            let b = mix(&[9, 1], n);
            let c = mix(&[128, 1152], n);
            assert_eq!(a, [b[1], b[0]]);
            assert_eq!(a[0] * c[1], a[1] * c[0]);
            assert_eq!(a[0] * 10, (a[0] + a[1]) * (5 - u64::from(n)));
            assert_eq!(a.iter().sum::<u64>(), b.iter().sum::<u64>());
            let w = mix(&[u64::MAX, u64::MAX - 1, 0, 0], n);
            assert!(w[0] >= w[1] && w[1] >= w[2] && w[2] == w[3]);
            assert_eq!(w[2] == 0, n == 4);
        }
    }
}
