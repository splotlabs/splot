// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[test]
fn debt_after_overspend_repays_over_bounded_horizon_without_tail_collapse() {
    let vbr = Vbr::new(96, (30, 1)).unwrap();
    let window: Vec<FramePlanInfo> = (60..118).map(|i| plan(i, FrameType::Inter, 0)).collect();
    let wt = 58u128 * 3_200;
    let remaining_target = vbr.target_range(60, 2_000);
    let free_bits = i128::try_from(remaining_target).unwrap() - 120_000;
    let budget = vbr.conserved_natural_budget(&window, 118, 2_000, free_bits, wt);
    let repaid = wt as i64 - budget;
    assert!(
        repaid >= 35_000 && budget >= (wt / 4) as i64,
        "repaid={repaid} budget={budget}"
    );
    let johnny_rem = vbr.target_range(16, 130);
    let johnny_free = i128::try_from(johnny_rem).unwrap() - 20_000;
    let johnny_budget = vbr.conserved_natural_budget(&window, 74, 130, johnny_free, wt);
    let johnny_repaid = wt as i64 - johnny_budget;
    assert!(
        johnny_repaid <= 11_000,
        "mild 130f deficit compressed onto short horizon: repaid={johnny_repaid}"
    );

    let mut cfg = Config::new(96, 64);
    cfg.preset = Preset::new(9).unwrap();
    cfg.preset_overrides = tool_overrides(9);
    cfg.keyint = core::num::NonZeroU32::new(40).unwrap();
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 90 };

    let total = 180u64;
    let mut enc = Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
    let mut packets = Vec::new();
    let mut tail_qps = Vec::new();
    for i in 0..=total {
        if i == total {
            enc.flush().unwrap();
        } else {
            let shift = if i < 60 { i as usize * 6 } else { i as usize };
            enc.send_frame(frame(&cfg, i, shift, 0)).unwrap();
        }
        while let Some(pkt) = enc.receive_packet().unwrap() {
            if pkt.display_index >= 140 {
                tail_qps.extend(pkt.stats.iter().map(|s| s.qp));
            }
            packets.push(pkt.data);
        }
    }
    assert_eq!(packets.len(), total as usize);
    assert!(enc.clock.is_balanced());
    assert!(enc.clock.matches_ledger(&enc.ledger));
    assert_eq!(enc.ledger.reserved_count(), 0);
    assert!(tail_qps.iter().all(|&q| q < max_qindex(BitDepth::Eight)));
    assert_eq!(
        decode(&packets.concat()).len(),
        total as usize * (96 * 64 * 3 / 2)
    );
}

#[test]
fn transition_still_to_motion_avoids_q255_cliff_and_preserves_tail() {
    let mut vbr = Vbr::new(96, (30, 1)).unwrap();
    let closing = [
        FramePlanInfo {
            layer: 0,
            window_extent: StreamExtent::Verified(96),
            conserved_budget: Some(8_000),
            ..plan(94, FrameType::Inter, 0)
        },
        FramePlanInfo {
            layer: 1,
            window_extent: StreamExtent::Verified(96),
            conserved_budget: Some(8_000),
            ..plan(95, FrameType::Inter, 0)
        },
    ];
    vbr.planned_end = 96;
    vbr.plan_window(&closing);
    let q0 = vbr.frame_qp(&closing[0]);
    vbr.update(&stats(94, q0, 12_000));
    assert!(vbr.frame_qp(&closing[1]) < max_qindex(BitDepth::Eight));

    let mut mild_overdraw = Vbr::new(96, (30, 1)).unwrap();
    let last_frame = [FramePlanInfo {
        window_extent: StreamExtent::Verified(96),
        conserved_budget: Some(-4_656),
        ..plan(95, FrameType::Inter, 0)
    }];
    mild_overdraw.planned_end = 96;
    mild_overdraw.plan_window(&last_frame);
    assert!(mild_overdraw.frame_qp(&last_frame[0]) < max_qindex(BitDepth::Eight));

    for (preset, onset) in [(10u8, 16u64), (8, 64)] {
        let mut cfg = Config::new(128, 96);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.preset_overrides = tool_overrides(preset);
        cfg.keyint = core::num::NonZeroU32::new(120).unwrap();
        cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 96 };

        let total = 96u64;
        let mut enc = Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
        let mut packets = Vec::new();
        let mut qps = Vec::new();
        for i in 0..=total {
            if i == total {
                enc.flush().unwrap();
            } else {
                let shift = if i < onset {
                    0
                } else {
                    4 * (i - onset) as usize
                };
                enc.send_frame(frame(&cfg, i, shift, 0)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                qps.extend(pkt.stats.iter().map(|s| s.qp));
                packets.push(pkt.data);
            }
        }
        assert!(enc.clock.is_balanced());
        assert!(enc.clock.matches_ledger(&enc.ledger));
        assert_eq!(enc.ledger.reserved_count(), 0);
        assert!(
            qps.iter().all(|&q| q < max_qindex(BitDepth::Eight)),
            "preset={preset} onset={onset}: {qps:?}"
        );
        assert_eq!(
            decode(&packets.concat()).len(),
            total as usize * (128 * 96 * 3 / 2)
        );
    }
}

#[test]
fn screen_finite_title_scales_key_reserve_without_tail_starvation() {
    let make_win = |start: u64, len: usize, total: Option<u64>, free: Option<i128>| {
        (start..start + len as u64)
            .map(|i| FramePlanInfo {
                is_screen: true,
                complexity: 800_000,
                min_complexity: 100,
                group_end: 120,
                window_extent: total.map_or(StreamExtent::Unknown, StreamExtent::Verified),
                conserved_budget: free,
                layer: u8::from(i != start),
                ..plan(
                    i,
                    if i == 0 {
                        FrameType::Key
                    } else {
                        FrameType::Inter
                    },
                    0,
                )
            })
            .collect::<Vec<_>>()
    };

    let mut unbounded = Vbr::new(135, (15, 1)).unwrap();
    let mut finite = Vbr::new(135, (15, 1)).unwrap();
    let key_win = make_win(0, 58, Some(96), Some(96 * 9_000));
    unbounded.plan_window(&make_win(0, 58, None, None));
    finite.plan_window(&key_win);
    unbounded.screen_key_weight = 400_000 * 600;
    finite.screen_key_weight = 400_000 * 600;
    unbounded.screen_inter_weight = 60_000_000;
    finite.screen_inter_weight = 60_000_000;
    unbounded.screen_inter_count = 1;
    finite.screen_inter_count = 1;
    unbounded.plan_window(&make_win(30, 58, None, None));
    finite.plan_window(&make_win(30, 58, Some(96), Some(800_000)));
    assert!(finite.frame_qp(&key_win[1]) <= unbounded.frame_qp(&key_win[1]));

    let mut scroll_short = Vbr::new(1_500, (30, 1)).unwrap();
    let mut scroll_long = Vbr::new(1_500, (30, 1)).unwrap();
    let k_short = make_win(0, 16, Some(96), Some(4_800_000));
    let k_long = make_win(0, 16, Some(240), Some(12_000_000));
    scroll_short.plan_window(&k_short);
    scroll_long.plan_window(&k_long);
    let q_short = scroll_short.frame_qp(&k_short[0]);
    let q_long = scroll_long.frame_qp(&k_long[0]);
    scroll_short.update(&stats(0, q_short, 1_800_000));
    scroll_long.update(&stats(0, q_long, 1_800_000));
    let w_short = make_win(16, 16, Some(96), Some(2_400_000));
    let w_long = make_win(16, 16, Some(240), Some(9_600_000));
    scroll_short.plan_window(&w_short);
    scroll_long.plan_window(&w_long);
    assert_eq!(
        scroll_short.frame_qp(&w_short[0]),
        scroll_long.frame_qp(&w_long[0])
    );

    let fp: Vec<u64> = (0..130)
        .map(|i| if i % 120 == 0 { 250_000 } else { 8_000 })
        .collect();
    let mut two_pass = Vbr::new(135, (15, 1)).unwrap().with_first_pass(&fp);
    let tail = make_win(120, 10, Some(130), Some(300_000));
    two_pass.plan_window(&tail);
    assert!(two_pass.frame_qp(&tail[0]) < max_qindex(BitDepth::Eight));
}

#[test]
fn partial_final_gops_drained_overdraw_and_unaffected_modes() {
    for tail_len in [1u64, 2, 7, 9, 10, 17] {
        let total = 24 + tail_len;
        for mode in [
            RateControlMode::Vbr { bitrate_kbps: 140 },
            RateControlMode::CappedCrf {
                crf: 26,
                max_bitrate_kbps: 140,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::Cbr {
                bitrate_kbps: 140,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::Crf { crf: 26 },
        ] {
            let mut cfg = Config::new(64, 64);
            cfg.preset = Preset::new(10).unwrap();
            cfg.preset_overrides = tool_overrides(10);
            cfg.keyint = core::num::NonZeroU32::new(24).unwrap();
            cfg.rate_control = mode;

            let mut enc = Encoder::new(cfg.clone()).unwrap();
            let mut packets = Vec::new();
            for i in 0..=total {
                if i == total {
                    enc.flush().unwrap();
                } else {
                    enc.send_frame(frame(&cfg, i, i as usize * 2, 0)).unwrap();
                }
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    packets.push(pkt.data);
                }
            }
            assert_eq!(packets.len(), total as usize);
            assert!(enc.clock.is_balanced());
            assert!(enc.clock.matches_ledger(&enc.ledger));
            assert_eq!(enc.ledger.reserved_count(), 0);
        }
    }
}

#[test]
fn hinted_ending_multi_frame_window_keeps_tail_floor_under_mild_overdraw() {
    let hint_plan = |i: u64, hint: u64| FramePlanInfo {
        window_extent: StreamExtent::Hint(hint),
        conserved_budget: None,
        queue_boundary: false,
        ..plan(i, FrameType::Inter, 0)
    };

    let mut multi = Vbr::new(96, (30, 1)).unwrap();
    multi.planned_end = 96;
    multi.spend(30_200, 3_200);
    let tail3: Vec<_> = (93..96).map(|i| hint_plan(i, 96)).collect();
    multi.plan_window(&tail3);
    let base_multi = multi.frame_qp(&tail3[0]);
    assert!(
        base_multi < max_qindex(BitDepth::Eight),
        "multi-frame Hint ending clamped to max_qindex: base={base_multi}"
    );
    assert_eq!(multi.open.budget, 9_600 / 8);

    let mut single = Vbr::new(96, (30, 1)).unwrap();
    single.planned_end = 96;
    single.spend(10_000, 3_200);
    let tail1 = [hint_plan(95, 96)];
    single.plan_window(&tail1);
    assert_eq!(single.open.budget, 0);
    assert_eq!(single.frame_qp(&tail1[0]), max_qindex(BitDepth::Eight));

    let mut severe = Vbr::new(96, (30, 1)).unwrap();
    severe.planned_end = 96;
    severe.spend(90_000, 3_200);
    severe.plan_window(&tail3);
    assert_eq!(severe.open.budget, 0);

    let mut wide = Vbr::new(96, (30, 1)).unwrap();
    wide.planned_end = 96;
    wide.spend(80_000, 3_200);
    let tail12: Vec<_> = (84..96).map(|i| hint_plan(i, 96)).collect();
    wide.plan_window(&tail12);
    assert_eq!(wide.open.budget, 0);

    let mut cbr = Cbr::new(96, (500, 250), (30, 1)).unwrap();
    cbr.vbr.planned_end = 96;
    cbr.vbr.spend(30_200, 3_200);
    cbr.plan_window(&tail3);
    assert_eq!(cbr.vbr.open.budget, 0);
    assert_eq!(cbr.frame_qp(&tail3[0]), max_qindex(BitDepth::Eight));
}
