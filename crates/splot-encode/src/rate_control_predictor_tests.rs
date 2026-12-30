// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::predictor::{KALMAN_P0_Q16, KALMAN_R_OBS_Q16, exp2_q16, screen_divisor};
use super::*;

#[test]
fn divisor_preserves_bit_depth_scaling_and_strict_step_monotonicity() {
    for layer in [0u8, 1, 2, 3] {
        let f8 = FramePlanInfo {
            layer,
            bit_depth: BitDepth::Eight,
            ..plan(0, FrameType::Inter, 0)
        };
        let f10 = FramePlanInfo {
            layer,
            bit_depth: BitDepth::Ten,
            ..plan(0, FrameType::Inter, 0)
        };
        for q in 1..255u16 {
            assert!(divisor(q + 1, &f8, false) >= divisor(q, &f8, false));
        }
        let s8 = step(128, BitDepth::Eight);
        let s10 = step(176, BitDepth::Ten);
        assert_eq!(s10, s8 * 4);
        if layer < 2 {
            assert_eq!(divisor(128, &f8, false), s8);
            assert_eq!(divisor(176, &f10, false), s10);
        } else {
            let low_act = FramePlanInfo {
                complexity: 2_000,
                min_complexity: 1_000,
                ..f8
            };
            assert!(divisor(240, &low_act, false) > step(240, BitDepth::Eight));
        }
    }
    assert_eq!(
        divisor(
            128,
            &FramePlanInfo {
                is_screen: true,
                ..plan(0, FrameType::Inter, 0)
            },
            true
        ),
        screen_divisor(128, BitDepth::Eight)
    );
    assert_eq!(exp2_q16(0), 65_536);
    assert_eq!(exp2_q16(256), 131_072);
    assert_eq!(exp2_q16(-256), 32_768);
}

#[test]
fn hier_inter_warm_start_isolates_flat_vs_detail_and_halves_kalman_variance() {
    let mut vbr = Vbr::new(200, (30, 1)).unwrap();
    let l0_flat = FramePlanInfo {
        layer: 0,
        complexity: 5_000,
        min_complexity: 5_000,
        ..plan(0, FrameType::Inter, 0)
    };
    let l0_detail = FramePlanInfo {
        frame_index: 1,
        display_index: 1,
        layer: 0,
        complexity: 40_000,
        min_complexity: 5_000,
        ..plan(1, FrameType::Inter, 0)
    };
    let l1_detail = FramePlanInfo {
        layer: 1,
        ..l0_detail
    };
    let l1_flat = FramePlanInfo {
        layer: 1,
        ..l0_flat
    };
    let before_detail = vbr.predict(&l1_detail, 128);
    vbr.plan_window(&[l0_flat]);
    let q_flat = vbr.frame_qp(&l0_flat);
    vbr.update(&stats(0, q_flat, 60));
    let pred_flat_after_flat = vbr.predict(&l1_flat, 128);
    assert!(vbr.shared_inter_offset_q8[1].is_some());
    assert_eq!(vbr.shared_inter_offset_q8[0], None);

    vbr.plan_window(&[l0_detail]);
    let q0 = vbr.frame_qp(&l0_detail);
    vbr.update(&stats(1, q0, 12_000));

    assert!(vbr.shared_inter_offset_q8[0].is_some());
    assert_eq!(vbr.predict(&l1_flat, 128), pred_flat_after_flat);
    assert!(vbr.predict(&l1_detail, 128) > before_detail);

    let f2 = FramePlanInfo {
        frame_index: 2,
        display_index: 2,
        ..l1_detail
    };
    vbr.plan_window(&[f2]);
    let q2 = vbr.frame_qp(&f2);
    vbr.update(&stats(2, q2, 4_000));
    assert_eq!(vbr.kalman_var_q16[0][2][0], KALMAN_P0_Q16 / 2);
    assert_eq!(vbr.kalman_var_q16[0][1][0], KALMAN_R_OBS_Q16 as u32);
}

#[test]
fn key_and_scene_cut_resets_kalman_and_preserves_screen_separation_and_snap() {
    let mut vbr = Vbr::new(300, (30, 1)).unwrap();
    let l0 = FramePlanInfo {
        frame_index: 1,
        display_index: 1,
        layer: 0,
        ..plan(1, FrameType::Inter, 0)
    };
    vbr.plan_window(&[l0]);
    let q1 = vbr.frame_qp(&l0);
    vbr.update(&stats(1, q1, 12_000));
    for i in 2..12u64 {
        let f = FramePlanInfo {
            frame_index: i,
            display_index: i,
            ..l0
        };
        vbr.plan_window(&[f]);
        let q = vbr.frame_qp(&f);
        vbr.update(&stats(i, q, 12_000));
    }
    let converged_var = vbr.kalman_var_q16[0][1][0];
    assert!(converged_var < KALMAN_P0_Q16 / 2);

    let periodic_key = FramePlanInfo {
        frame_index: 12,
        display_index: 12,
        frame_type: FrameType::Key,
        scene_cut: false,
        ..plan(12, FrameType::Key, 0)
    };
    vbr.plan_window(&[periodic_key]);
    assert_eq!(vbr.kalman_var_q16[0][1][0], KALMAN_P0_Q16 / 2);
    assert!(vbr.model_q8[0][1][0].is_some());

    let cut_key = FramePlanInfo {
        frame_index: 13,
        display_index: 13,
        frame_type: FrameType::Key,
        scene_cut: true,
        ..plan(13, FrameType::Key, 0)
    };
    vbr.plan_window(&[cut_key]);
    assert_eq!(vbr.kalman_var_q16[0][1][0], KALMAN_P0_Q16);
    assert_eq!(vbr.model_q8[0][1][0], None);
    assert_eq!(vbr.shared_inter_offset_q8, [None; 2]);
    assert_eq!(vbr.base_reference, None);

    let mut scr = Vbr::new(150, (30, 1)).unwrap();
    let sframe = FramePlanInfo {
        is_screen: true,
        complexity: 40_000,
        ..plan(0, FrameType::Inter, 0)
    };
    scr.plan_window(&[sframe]);
    let q0 = scr.frame_qp(&sframe);
    scr.update(&stats(0, q0, 4_000));
    let k_after_snap = scr.model_q8[1][1][0].unwrap();
    let expected_snap = (4_000u128 * (u128::from(screen_divisor(q0, BitDepth::Eight)) << 8))
        / u128::from(sframe.complexity);
    assert_eq!(k_after_snap, expected_snap as u64);
    scr.plan_window(&[FramePlanInfo {
        frame_index: 1,
        display_index: 1,
        ..sframe
    }]);
    let s1 = FramePlanInfo {
        frame_index: 1,
        display_index: 1,
        ..sframe
    };
    let q1 = scr.frame_qp(&s1);
    scr.update(&stats(1, q1, 8_000));
    let expected_obs_1 = (8_000u128 * (u128::from(screen_divisor(q1, BitDepth::Eight)) << 8))
        / u128::from(s1.complexity);
    let expected_ma = (3 * u128::from(k_after_snap) + expected_obs_1) / 4;
    assert_eq!(scr.model_q8[1][1][0], Some(expected_ma as u64));
}

#[test]
fn natural_eight_ten_bit_and_scene_cut_streams_decode_deterministically() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let run = |threads: usize| {
            let mut cfg = Config::new(96, 64);
            cfg.bit_depth = bit_depth;
            cfg.preset = Preset::new(8).unwrap();
            cfg.preset_overrides = tool_overrides(8);
            cfg.threads = splot_parallel::ThreadCount::from_count_or_auto(threads);
            cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 140 };
            let total = 44u64;
            let mut enc =
                Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
            let mut packets = Vec::new();
            for i in 0..=total {
                if i == total {
                    enc.flush().unwrap();
                } else {
                    let scene = u32::from(i >= 24);
                    enc.send_frame(frame(&cfg, i, i as usize * 3, scene))
                        .unwrap();
                }
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    packets.push(pkt.data);
                }
            }
            assert_eq!(packets.len(), total as usize);
            assert!(enc.clock.is_balanced());
            assert!(enc.clock.matches_ledger(&enc.ledger));
            assert_eq!(enc.ledger.reserved_count(), 0);
            let bytes = packets.concat();
            let scale = if bit_depth == BitDepth::Ten { 2 } else { 1 };
            assert_eq!(
                decode(&bytes).len(),
                total as usize * (96 * 64 * 3 / 2) * scale
            );
            bytes
        };
        assert_eq!(run(1), run(4));
    }
}
