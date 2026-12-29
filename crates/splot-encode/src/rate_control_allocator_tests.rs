// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Exact rational clock, integer budget conservation, and partial-GOP tests (#3305).

use super::*;
use crate::rate_control::allocator::{AllocatorError, allocate, clock_total_u128};

fn oracle_allocate(
    bits: i128,
    weights: &[u128],
    durations: &[u128],
    floors: &[u128],
    caps: &[u128],
) -> core::result::Result<(Vec<u128>, u128), AllocatorError> {
    let n = weights.len();
    assert_eq!(n, durations.len());
    assert_eq!(n, floors.len());
    assert_eq!(n, caps.len());
    let floor_sum: u128 = floors.iter().sum();
    if bits < 0 || (bits as u128) < floor_sum {
        return Err(AllocatorError::Infeasible {
            deficit: if bits < 0 {
                floor_sum + bits.unsigned_abs()
            } else {
                floor_sum - bits as u128
            },
        });
    }
    let mut slack = bits as u128 - floor_sum;
    let mut grants = floors.to_vec();
    let mut live: Vec<usize> = (0..n).filter(|&i| grants[i] < caps[i]).collect();
    while slack > 0 && !live.is_empty() {
        let w = if live.iter().any(|&i| weights[i] > 0) {
            weights
        } else {
            durations
        };
        let den: u128 = live.iter().map(|&i| w[i]).sum();
        let mut hit = Vec::new();
        for &i in &live {
            if slack * w[i] >= (caps[i] - grants[i]) * den {
                hit.push(i);
            }
        }
        if !hit.is_empty() {
            for i in hit {
                slack -= caps[i] - grants[i];
                grants[i] = caps[i];
            }
            live.retain(|&i| grants[i] < caps[i]);
            continue;
        }
        let mut rems = Vec::new();
        for &i in &live {
            let q = (slack * w[i]) / den;
            let r = (slack * w[i]) % den;
            grants[i] += q;
            rems.push((core::cmp::Reverse(r), i));
        }
        let given: u128 = live.iter().map(|&i| (slack * w[i]) / den).sum();
        slack -= given;
        rems.sort();
        for &(_, i) in rems.iter().take(slack as usize) {
            grants[i] += 1;
            slack -= 1;
        }
        break;
    }
    Ok((grants, slack))
}

#[test]
fn allocator_fractional_clock() {
    for num in [30_000u32, 60_000u32] {
        let total_diff: u128 = (0..u64::from(num))
            .map(|i| {
                clock_total_u128(i + 1, 412_000, (num, 1_001))
                    - clock_total_u128(i, 412_000, (num, 1_001))
            })
            .sum();
        assert_eq!(total_diff, 412_000 * 1_001);
    }
    assert_eq!(clock_total_u128(130, 412_000, (15, 1)), 3_570_667);
    assert_eq!(clock_total_u128(1, 1, (2, 1)), 1);
}

#[test]
fn allocator_repay_once() {
    let mut book = Ledger::new(1_000);
    book.admit(0, 250, 0, true).unwrap();
    book.attempt(0, 400, true, true, 0).unwrap();
    assert_eq!(
        allocate(book.free(), &[1, 1, 1], &[1, 1, 1], &[0, 0, 0], &[1_000; 3]),
        Ok((vec![200, 200, 200], 0))
    );
}

#[test]
fn allocator_rounding_caps_zeroes() {
    assert_eq!(
        allocate(7, &[1; 3], &[1; 3], &[0; 3], &[7; 3]),
        Ok((vec![3, 2, 2], 0))
    );
    assert_eq!(
        allocate(8, &[0, 0], &[1, 3], &[0, 0], &[9, 9]),
        Ok((vec![2, 6], 0))
    );
    assert_eq!(
        allocate(8, &[1, 0], &[1, 3], &[0, 0], &[5, 9]),
        Ok((vec![5, 3], 0))
    );
    assert_eq!(
        allocate(8, &[1, 0], &[1, 3], &[0, 0], &[9, 9]),
        Ok((vec![8, 0], 0))
    );
    assert_eq!(
        allocate(8, &[1, 0], &[1, 3], &[0, 0], &[3, 4]),
        Ok((vec![3, 4], 1))
    );
    assert_eq!(allocate(4, &[], &[], &[], &[]), Ok((vec![], 4)));
    assert_eq!(
        allocate(-28, &[1], &[1], &[1], &[100]),
        Err(AllocatorError::Infeasible { deficit: 29 })
    );
}

#[test]
fn allocator_random_allocation() {
    let mut seed = 301u64;
    let mut next = |bound: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        ((seed >> 16) % bound) as u128
    };
    for _ in 0..1_000 {
        let n = (next(15) + 1) as usize;
        let weights: Vec<u128> = (0..n).map(|_| next(8)).collect();
        let durations = vec![1u128; n];
        let floors: Vec<u128> = (0..n).map(|_| next(9)).collect();
        let caps: Vec<u128> = floors.iter().map(|&f| f + next(40)).collect();
        let bits = (floors.iter().sum::<u128>() + next(500)) as i128;
        let got = allocate(bits, &weights, &durations, &floors, &caps).unwrap();
        let expected = oracle_allocate(bits, &weights, &durations, &floors, &caps).unwrap();
        assert_eq!(got, expected);
        let (a, left) = got;
        assert_eq!(a.iter().sum::<u128>() + left, bits as u128);
        let cap_sum: u128 = caps.iter().sum();
        assert_eq!(left, (bits as u128).saturating_sub(cap_sum));
        for i in 0..n {
            assert!(floors[i] <= a[i] && a[i] <= caps[i]);
        }
    }
}

#[test]
fn allocator_wide_product() {
    let n = (1u128 << 90) + 2;
    let got = allocate(
        n as i128,
        &[1u128 << 63, 1u128 << 63],
        &[1, 1],
        &[0, 0],
        &[n, n],
    )
    .unwrap();
    assert_eq!(got, (vec![n / 2, n / 2], 0));
}

#[test]
fn partial_final_gops_and_tail_debt_stay_bounded_and_conserved() {
    let mut base = Config::new(SIZE.0, SIZE.1);
    base.preset = Preset::new(9).unwrap();
    base.preset_overrides = tool_overrides(9);
    base.keyint = core::num::NonZeroU32::new(16).unwrap();
    base.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };

    for gop_base in [16u64, 64u64] {
        for tail_len in [1u64, 2, 7, 9, 10, 17] {
            let total = gop_base + tail_len;
            let mut enc =
                Encoder::new_with_extent(base.clone(), StreamExtent::Verified(total)).unwrap();
            let mut units = Vec::new();
            let mut last_qps = Vec::new();
            for i in 0..total {
                let src = if i == gop_base - 1 {
                    frame(&base, i, 24, 0)
                } else {
                    frame(&base, i, (2 * i) as usize, 0)
                };
                enc.send_frame(src).unwrap();
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    last_qps.extend(pkt.stats.iter().map(|s| s.qp));
                    units.push(pkt.data);
                }
            }
            enc.flush().unwrap();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                last_qps.extend(pkt.stats.iter().map(|s| s.qp));
                units.push(pkt.data);
            }
            assert_eq!(units.len(), total as usize);
            assert!(enc.clock.is_balanced());
            assert!(enc.clock.matches_ledger(&enc.ledger));
            assert_eq!(enc.ledger.reserved_count(), 0);
            assert!(
                last_qps.iter().all(|&q| q < max_qindex(BitDepth::Eight)),
                "total {total} tail {tail_len}: {last_qps:?}"
            );
        }
    }

    let mut vbr = Vbr::new(30, (30, 1)).unwrap();
    let multi = [FramePlanInfo {
        window_extent: StreamExtent::Verified(10),
        conserved_budget: Some(-20_000),
        ..plan(0, FrameType::Inter, 0)
    }];
    vbr.plan_window(&multi);
    assert!(vbr.frame_qp(&multi[0]) < max_qindex(BitDepth::Eight));

    let drained = [FramePlanInfo {
        window_extent: StreamExtent::Drained(1),
        conserved_budget: Some(-20_000),
        ..plan(0, FrameType::Inter, 0)
    }];
    vbr.plan_window(&drained);
    assert_eq!(vbr.frame_qp(&drained[0]), max_qindex(BitDepth::Eight));

    let mut surplus_vbr = Vbr::new(400, (60, 1)).unwrap();
    let warm = [
        FramePlanInfo {
            window_extent: StreamExtent::Verified(10),
            conserved_budget: Some(1_000_000),
            ..plan(0, FrameType::Inter, 0)
        },
        FramePlanInfo {
            window_extent: StreamExtent::Verified(10),
            conserved_budget: Some(1_000_000),
            ..plan(1, FrameType::Inter, 0)
        },
    ];
    surplus_vbr.plan_window(&warm);
    let tail = [
        FramePlanInfo {
            layer: 0,
            complexity: 500_000,
            window_extent: StreamExtent::Drained(10),
            conserved_budget: Some(2_000_000),
            ..plan(8, FrameType::Inter, 0)
        },
        FramePlanInfo {
            layer: 1,
            complexity: 500_000,
            window_extent: StreamExtent::Drained(10),
            conserved_budget: Some(2_000_000),
            ..plan(9, FrameType::Inter, 0)
        },
    ];
    surplus_vbr.planned_end = 10;
    surplus_vbr.base = 130;
    surplus_vbr.plan_window(&tail);
    assert!(surplus_vbr.open.is_last);
    let open_base = surplus_vbr.open.base;
    let q0 = surplus_vbr.frame_qp(&tail[0]);
    surplus_vbr.update(&crate::FrameStats {
        frame_index: 8,
        display_index: 8,
        pts: 8,
        qp: q0,
        bits: 500,
        xpsnr_y: 0.0,
        xpsnr_u: 0.0,
        xpsnr_v: 0.0,
        psnr_y: 0.0,
        psnr_u: 0.0,
        psnr_v: 0.0,
    });
    assert_eq!(surplus_vbr.next_layer(&tail[1]), Some(1));
    let desired = surplus_vbr.fit_window(
        &tail[1..],
        surplus_vbr.open.budget,
        highest_base(&tail[1..], BitDepth::Eight),
    );
    assert!(
        desired < open_base,
        "desired={desired} open_base={open_base}"
    );
    let q1 = surplus_vbr.frame_qp(&tail[1]);
    assert!(surplus_vbr.open.base == open_base && q1 >= open_base && q0 >= open_base);
}

#[test]
fn hint_limit_and_early_eof_do_not_impersonate_verified_duration() {
    use crate::cli_driver::input_stream_extent;

    assert_eq!(input_stream_extent(None, 25).verified_total(), None);
    assert_eq!(
        input_stream_extent(Some(100), 25).verified_total(),
        Some(25)
    );

    let mut cfg = Config::new(192, 128);
    cfg.preset = Preset::new(9).unwrap();
    cfg.preset_overrides = tool_overrides(9);
    cfg.keyint = core::num::NonZeroU32::new(120).unwrap();
    cfg.preset_overrides.extend([
        ("mini_gop_size".to_owned(), "4".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
        ("lookahead_frames".to_owned(), "8".to_owned()),
    ]);
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 120 };

    let run = |extent| {
        let mut enc = Encoder::new_with_extent(cfg.clone(), extent).unwrap();
        let mut units = Vec::new();
        for i in 0..64u64 {
            let shift = if i < 32 { i % 2 } else { 4 * (i - 32) } as usize;
            enc.send_frame(frame(&cfg, i, shift, 0)).unwrap();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                units.push(pkt.data);
            }
        }
        enc.flush().unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            units.push(pkt.data);
        }
        units
    };

    let unknown = run(StreamExtent::Unknown);
    let hint = run(StreamExtent::Hint(100));
    let verified = run(StreamExtent::Verified(64));
    assert_eq!(unknown, hint);
    assert_eq!(verified.len(), 64);
    assert_ne!(verified, unknown);
}

#[test]
fn multi_gop_conserves_budget_deterministically_across_threads() {
    use splot_parallel::ThreadCount;

    let mut base = Config::new(SIZE.0, SIZE.1);
    base.preset = Preset::new(9).unwrap();
    base.preset_overrides = tool_overrides(9);
    base.keyint = core::num::NonZeroU32::new(16).unwrap();
    base.rate_control = RateControlMode::Vbr { bitrate_kbps: 80 };

    for total in [41u64, 70u64] {
        let mut pass1 = FirstPass::new(&base).unwrap();
        for i in 0..total {
            pass1
                .send_frame(frame(&base, i, 3 * i as usize, 0))
                .unwrap();
        }
        let fp = pass1.finish().unwrap();

        for (name, with_fp) in [("1p", false), ("2p", true)] {
            let run = |threads: usize| {
                let mut cfg = base.clone();
                cfg.threads = ThreadCount::from(threads);
                if with_fp {
                    cfg.first_pass = fp.clone();
                }
                let mut enc =
                    Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
                let mut bits = 0u64;
                let mut units = Vec::new();
                for i in 0..total {
                    enc.send_frame(frame(&cfg, i, 3 * i as usize, 0)).unwrap();
                    while let Some(pkt) = enc.receive_packet().unwrap() {
                        bits += pkt.data.len() as u64 * 8;
                        units.push(pkt.data);
                    }
                }
                enc.flush().unwrap();
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    bits += pkt.data.len() as u64 * 8;
                    units.push(pkt.data);
                }
                assert!(enc.clock.is_balanced(), "{total} {name}");
                assert!(enc.clock.matches_ledger(&enc.ledger), "{total} {name}");
                assert_eq!(enc.ledger.reserved_count(), 0, "{total} {name}");
                assert_eq!(enc.clock.emitted_payload, bits, "{total} {name}");
                (units, bits)
            };
            let (u1, b1) = run(1);
            let (u4, b4) = run(4);
            assert_eq!(u1, u4, "{total} {name}: 1T == 4T");
            let target = clock_total_u128(total, 80_000, (30, 1)) as u64;
            assert!(
                b1.abs_diff(target) * 5 < target,
                "{total} {name}: {b1} vs {target}"
            );
            assert_eq!(b1, b4);
        }
    }
}
