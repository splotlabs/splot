// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::qsearch::{
    PrefixFit, SearchError, check_reservoir_prefixes, first_feasible, nearest_feasible,
};
use super::*;

fn choose_table(
    table: &[(u16, &[u64])],
    preferred: u16,
    target: Option<u64>,
    reservoir: Option<(u64, u64, &[u64])>,
) -> core::result::Result<u16, SearchError> {
    let start = table
        .iter()
        .map(|&(q, _)| q)
        .filter(|&q| q >= preferred)
        .min()
        .ok_or(SearchError::Infeasible)?;
    let end = table.iter().map(|&(q, _)| q).max().unwrap_or(start);
    let eval = |q: u16| -> Option<u64> {
        let sizes = table.iter().find(|&&(k, _)| k == q).map(|&(_, s)| s)?;
        if let Some((cap, init, refills)) = reservoir {
            assert_eq!(sizes.len(), refills.len());
            let fit = check_reservoir_prefixes(
                cap,
                init,
                1,
                (1, 1),
                sizes
                    .iter()
                    .copied()
                    .zip(refills.iter().copied())
                    .map(|(bits, tick)| (bits, true, tick)),
                |_, _| false,
            );
            if fit == PrefixFit::TooSmall {
                return None;
            }
        }
        Some(sizes.iter().sum())
    };
    match target {
        None => {
            let best = first_feasible(start..=end, |q| eval(q).is_some());
            eval(best).map(|_| best).ok_or(SearchError::Infeasible)
        }
        Some(t) => nearest_feasible(start..=end, t, eval),
    }
}

#[test]
fn qsearch_modes_on_the_same_plan() {
    let grid: [(u16, &[u64]); 4] = [
        (80, &[600, 200]),
        (81, &[470, 200]),
        (82, &[400, 200]),
        (83, &[300, 180]),
    ];
    assert_eq!(choose_table(&grid, 81, None, None), Ok(81));
    assert_eq!(
        choose_table(&grid, 81, None, Some((999, 900, &[0, 0]))),
        Ok(81)
    );
    assert_eq!(
        choose_table(&grid, 81, None, Some((999, 420, &[400, 400]))),
        Ok(82)
    );
    assert_eq!(choose_table(&grid, 0, Some(785), None), Ok(80));
    assert_eq!(
        choose_table(&grid, 0, Some(785), Some((999, 490, &[100, 100]))),
        Ok(83)
    );
    assert_eq!(
        choose_table(&grid, 0, Some(785), Some((999, 500, &[100, 100]))),
        Ok(82)
    );
}

#[test]
fn qsearch_short_prefix_beats_total() {
    let grid: [(u16, &[u64]); 2] = [(110, &[410, 10]), (111, &[380, 30])];
    assert_eq!(
        choose_table(&grid, 0, Some(420), Some((600, 400, &[100, 100]))),
        Ok(111)
    );
    assert_eq!(
        choose_table(&grid, 0, Some(420), Some((600, 300, &[500, 500]))),
        Err(SearchError::Infeasible)
    );
}

#[test]
fn qsearch_saturated_credit_does_not_bank() {
    let grid: [(u16, &[u64]); 2] = [(40, &[10, 550]), (41, &[10, 470])];
    assert_eq!(
        choose_table(&grid, 0, None, Some((500, 500, &[200, 200]))),
        Ok(41)
    );
}

#[test]
fn qsearch_nonmonotonic_cost() {
    let grid: [(u16, &[u64]); 4] = [(100, &[100]), (101, &[80]), (102, &[83]), (103, &[65])];
    assert_eq!(choose_table(&grid, 0, Some(83), None), Ok(102));
}

#[test]
fn nonmonotone_moving_reference_matches_first_fit_3218() {
    for (shift, max_q) in [(0u16, 255u16), (48u16, 303u16)] {
        let base0 = 129 + shift;
        let cost = |q: u16| -> u64 {
            match q.checked_sub(base0) {
                None => 1040 + u64::from(base0 - q) * 10,
                Some(0 | 1) => 1005,
                Some(2) => 1006,
                Some(3) => 1007,
                Some(4) => 974,
                Some(d) => 974u64.saturating_sub(u64::from(d - 4) * 10).max(100),
            }
        };
        let naive_first_fit = {
            let (mut lo, mut hi) = (1u16, max_q);
            while lo < hi {
                let mid = lo.midpoint(hi);
                if cost(mid) <= 1005 {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            lo
        };
        assert_eq!(naive_first_fit, 133 + shift);
        assert_eq!(first_feasible(1..=max_q, |q| cost(q) <= 1005), base0);
        assert_eq!(
            nearest_feasible(1..=max_q, 1005, |q| Some(cost(q))),
            Ok(base0)
        );
    }

    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut vbr = Vbr::new(300, (30, 1)).unwrap();
        let window = [
            FramePlanInfo {
                bit_depth: depth,
                complexity: 8_000,
                intra_complexity: 20_000,
                ..plan(0, FrameType::Inter, -8)
            },
            FramePlanInfo {
                bit_depth: depth,
                layer: 1,
                complexity: 8_000,
                intra_complexity: 20_000,
                ..plan(1, FrameType::Inter, -24)
            },
        ];
        vbr.base_reference = Some(100 + u16::from(depth.bits() - 8) * 24);
        let max = highest_base(&window, depth);
        let totals: Vec<(u16, u64)> = (1..=max)
            .map(|b| (b, vbr.plan_sizes(b, &window).sum::<u64>()))
            .collect();
        for &(_, target) in &totals {
            let expected = totals
                .iter()
                .find(|&&(_, bits)| bits <= target)
                .map_or(max, |&(b, _)| b);
            assert_eq!(vbr.fit_window(&window, target, max), expected);
        }
    }
}

#[test]
fn qsearch_matches_exhaustive_monotone_and_crf_bounds() {
    for max_q in [255u16, 303u16] {
        let cost = |q: u16| -> u64 { u64::from(max_q + 20 - q) * 100 };
        for cap in [500u64, 2_000, 12_345, 30_000] {
            let exhaustive = (1..=max_q).find(|&q| cost(q) <= cap).unwrap_or(max_q);
            assert_eq!(first_feasible(1..=max_q, |q| cost(q) <= cap), exhaustive);
            let nearest = (1..=max_q)
                .min_by_key(|&q| (cost(q).abs_diff(cap), cost(q), q))
                .unwrap();
            assert_eq!(
                nearest_feasible(1..=max_q, cap, |q| Some(cost(q))),
                Ok(nearest)
            );
        }
    }

    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let depth_add = u16::from(depth.bits() - 8) * 24;
        for crf in 0..=Crf::MAX {
            let expected = (4 * u16::from(crf) + depth_add).min(max_qindex(depth));
            let mut ctrl = Crf { crf };
            let info = FramePlanInfo {
                bit_depth: depth,
                ..plan(0, FrameType::Inter, 0)
            };
            assert_eq!(ctrl.base_qindex(depth), expected);
            assert_eq!(ctrl.frame_qp(&info), expected.max(1));
        }
    }
}

#[test]
fn crf_fast_path_skips_ledger_map_and_capped_crf_recovers_deterministically() {
    let mut crf_cfg = Config::new(128, 96);
    crf_cfg.preset = Preset::new(9).unwrap();
    crf_cfg.preset_overrides = tool_overrides(9);
    crf_cfg.rate_control = RateControlMode::Crf { crf: 28 };
    let mut crf_enc = Encoder::new(crf_cfg.clone()).unwrap();
    for i in 0..=16u64 {
        if i == 16 {
            crf_enc.flush().unwrap();
        } else {
            crf_enc
                .send_frame(frame(&crf_cfg, i, 2 * i as usize, 0))
                .unwrap();
        }
        while crf_enc.receive_packet().unwrap().is_some() {}
    }
    assert!(crf_enc.clock.is_balanced());
    assert!(crf_enc.clock.matches_ledger(&crf_enc.ledger));
    assert_eq!(crf_enc.ledger.reserved_count(), 0);
    assert_eq!(crf_enc.ledger.attempts(), 16);
    assert_eq!(crf_enc.ledger.committed_before(), 16);
    assert_eq!(crf_enc.ledger.ahead_count(), 0);

    let mut lossless_cfg = crf_cfg.clone();
    lossless_cfg.rate_control = RateControlMode::ConstantQp { qp: 0 };
    let mut lossless_enc = Encoder::new(lossless_cfg.clone()).unwrap();
    for i in 0..=8u64 {
        if i == 8 {
            lossless_enc.flush().unwrap();
        } else {
            lossless_enc
                .send_frame(frame(&lossless_cfg, i, i as usize, 0))
                .unwrap();
        }
        while lossless_enc.receive_packet().unwrap().is_some() {}
    }
    assert!(lossless_enc.clock.is_balanced());
    assert!(lossless_enc.clock.matches_ledger(&lossless_enc.ledger));
    assert_eq!(lossless_enc.ledger.reserved_count(), 0);
    assert_eq!(lossless_enc.ledger.committed_before(), 8);
    assert_eq!(lossless_enc.ledger.ahead_count(), 0);

    let mut vbr_cfg = crf_cfg.clone();
    vbr_cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 150 };
    let mut reconf = Encoder::new(crf_cfg.clone()).unwrap();
    for i in 0..10u64 {
        reconf
            .send_frame(frame(&crf_cfg, i, 2 * i as usize, 0))
            .unwrap();
        while reconf.receive_packet().unwrap().is_some() {}
    }
    reconf.reconfigure(vbr_cfg.clone()).unwrap();
    for i in 10..=20u64 {
        if i == 20 {
            reconf.flush().unwrap();
        } else {
            reconf
                .send_frame(frame(&vbr_cfg, i, 2 * i as usize, 0))
                .unwrap();
        }
        while reconf.receive_packet().unwrap().is_some() {}
    }
    assert!(reconf.clock.is_balanced());
    assert!(reconf.clock.matches_ledger(&reconf.ledger));
    assert_eq!(reconf.ledger.reserved_count(), 0);
    assert_eq!(reconf.ledger.committed_before(), 20);
    assert_eq!(reconf.ledger.ahead_count(), 0);

    let run_mode = |threads: usize, mode: RateControlMode| {
        let mut cfg = Config::new(SIZE.0, SIZE.1);
        cfg.preset = Preset::new(9).unwrap();
        cfg.preset_overrides = tool_overrides(9);
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.rate_control = mode;
        let mut enc = Encoder::new(cfg.clone()).unwrap();
        let mut units = Vec::new();
        let mut qps = Vec::new();
        for i in 0..=40u64 {
            if i == 40 {
                enc.flush().unwrap();
            } else {
                let shift = if i < 20 { i * 10 } else { 0 } as usize;
                enc.send_frame(frame(&cfg, i, shift, 0)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                qps.extend(pkt.stats.iter().map(|s| s.qp));
                units.push(pkt.data);
            }
        }
        assert!(enc.clock.is_balanced());
        assert!(enc.clock.matches_ledger(&enc.ledger));
        if let Some(res) = &enc.reservoir {
            assert_eq!(res.padding(), 0);
        }
        (units, qps)
    };
    let capped = RateControlMode::CappedCrf {
        crf: 26,
        max_bitrate_kbps: 120,
        buffer_ms: 500,
        initial_ms: 250,
    };
    let (u1, q1) = run_mode(1, capped);
    let (u4, q4) = run_mode(4, capped);
    let (_, q_crf) = run_mode(1, RateControlMode::Crf { crf: 26 });
    assert_eq!(u1, u4);
    assert_eq!(q1, q4);
    assert!(q1.iter().zip(&q_crf).all(|(&qc, &qf)| qc >= qf));
}

#[test]
fn qsearch_handles_wide_nonmonotone_humps_and_tail_infeasibility() {
    let tail_drop = |q: u16| (80..=100).contains(&q).then_some(900);
    assert_eq!(first_feasible(1..=255, |q| tail_drop(q).is_some()), 80);
    assert_eq!(nearest_feasible(1..=255, 500, tail_drop), Ok(80));

    let wide_hump = |q: u16| -> Option<u64> {
        Some(if q < 110 {
            1_400
        } else if q <= 135 {
            1_000
        } else if q <= 170 {
            1_500
        } else {
            950
        })
    };
    assert_eq!(
        first_feasible(1..=255, |q| wide_hump(q).is_some_and(|b| b <= 1_000)),
        110
    );
    assert_eq!(nearest_feasible(1..=255, 1_000, wide_hump), Ok(110));

    let drop_at_end = |q: u16| (190..=210).contains(&q).then_some(800);
    assert_eq!(first_feasible(1..=255, |q| drop_at_end(q).is_some()), 190);
    assert_eq!(nearest_feasible(1..=255, 800, drop_at_end), Ok(190));
}
