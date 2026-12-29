// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{FramePlanInfo, Vbr, first_fitting_qindex};

pub(super) fn prices(vbr: &Vbr, window: &[FramePlanInfo], max: u16) -> Vec<u128> {
    (1..=max)
        .map(|base| {
            window
                .iter()
                .zip(vbr.plan_sizes(base, window))
                .map(|(frame, bits)| u128::from(vbr.charge(window, frame, bits)))
                .sum()
        })
        .collect()
}

pub(super) fn audit(vbr: &Vbr, window: &[FramePlanInfo], budget: u64, max: u16, picked: u16) {
    let Some(first) = window.first().filter(|f| f.frame_index < 32_768) else {
        return;
    };
    let costs = prices(vbr, window, max);
    let price = |q: u16| costs[usize::from(q - 1)];
    let answer = first_fitting_qindex(1, max, |q| price(q) <= u128::from(budget));
    assert_eq!(answer, picked);
    let exact = (1..=max).find(|&q| price(q) <= u128::from(budget));
    let mut jumps = 0;
    let mut ties = 0;
    let mut peak = 0;
    let mut misses = 0;
    let mut skipped = 0;
    let mut low = u128::MAX;
    for q in 1..=max {
        let cost = price(q);
        if q > 1 {
            let last = price(q - 1);
            jumps += u16::from(cost > last);
            ties += u16::from(cost == last);
            peak = peak.max(cost.saturating_sub(last));
        }
        if cost < low && cost <= u128::from(u64::MAX) {
            let trial = first_fitting_qindex(1, max, |j| price(j) <= cost);
            misses += u16::from(trial != q);
            skipped = skipped.max(trial - q);
        }
        low = low.min(cost);
    }
    let best = exact.unwrap_or(max);
    eprintln!(
        "domain index={} display={} count={} max={max} budget={budget} base={picked} best={best} feasible={} selected={} best_bits={} low={low} jumps={jumps} ties={ties} peak={peak} misses={misses} skipped={skipped}",
        first.frame_index,
        first.display_index,
        window.len(),
        u8::from(exact.is_some()),
        price(picked),
        price(best)
    );
}
