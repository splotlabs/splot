// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::PacketDelay;

#[test]
fn queue_boundary_edges_forced_keys_static_and_partial_tails() {
    for (queued, forced_at, periodic_key, static_tail) in [
        (1usize, None, 120u32, false),
        (2, None, 120, false),
        (57, None, 120, true),
        (58, Some(18u64), 120, false),
        (59, Some(22u64), 16, false),
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(10).unwrap();
        cfg.preset_overrides = tool_overrides(10);
        cfg.keyint = core::num::NonZeroU32::new(periodic_key).unwrap();
        cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 120 };

        let mut enc = Encoder::new(cfg.clone()).unwrap();
        let mut packets = Vec::new();
        for idx in 0..queued as u64 {
            let src = if static_tail && idx >= 12 {
                frame(&cfg, idx, 0, 0)
            } else {
                frame(&cfg, idx, idx as usize * 3, 0)
            };
            let src = if forced_at == Some(idx) {
                src.with_key_frame()
            } else {
                src
            };
            enc.send_frame(src).unwrap();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                packets.push(pkt);
            }
        }
        enc.flush().unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt);
        }

        assert_eq!(packets.len(), queued, "queued={queued}");
        if let Some(target) = forced_at {
            assert!(
                packets
                    .iter()
                    .any(|p| p.display_index == target && p.frame_type == FrameType::Key),
                "forced key at {target} missing for queued={queued}"
            );
        }
        if queued as u32 > periodic_key {
            assert!(
                packets
                    .iter()
                    .any(|p| p.display_index == u64::from(periodic_key)
                        && p.frame_type == FrameType::Key),
                "periodic key missing for queued={queued}"
            );
        }
        assert!(enc.clock.is_balanced());
        assert!(enc.clock.matches_ledger(&enc.ledger));
        assert_eq!(enc.ledger.reserved_count(), 0);
        let decoded = decode(
            &packets
                .iter()
                .flat_map(|p| p.data.iter().copied())
                .collect::<Vec<u8>>(),
        );
        assert_eq!(decoded.len(), queued * (64 * 64 * 3 / 2));
    }
}

#[test]
fn low_delay_causality_is_invariant_to_unobservable_future_frames() {
    for mode in [
        RateControlMode::Vbr { bitrate_kbps: 140 },
        RateControlMode::Cbr {
            bitrate_kbps: 140,
            buffer_ms: 400,
            initial_ms: 200,
        },
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(10).unwrap();
        cfg.preset_overrides = tool_overrides(10);
        cfg.preset_overrides.extend(
            ["mini_gop_size", "bitrate_mini_gop_size", "lookahead_frames"]
                .map(|k| (k.to_owned(), "1".to_owned())),
        );
        cfg.rate_control = mode;

        let causal = |future_shift_step: usize| {
            let mut enc = Encoder::new(cfg.clone()).unwrap();
            assert_eq!(
                enc.packet_delay(),
                PacketDelay {
                    frames: 0,
                    reorder: 0
                }
            );
            let mut prefix_packets = Vec::new();
            for i in 0..8u64 {
                enc.send_frame(frame(&cfg, i, i as usize * 2, 0)).unwrap();
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    prefix_packets.push((pkt.data, pkt.stats));
                }
            }
            for i in 8..16u64 {
                enc.send_frame(frame(&cfg, i, (i - 8) as usize * future_shift_step, 1000))
                    .unwrap();
                while enc.receive_packet().unwrap().is_some() {}
            }
            enc.flush().unwrap();
            while enc.receive_packet().unwrap().is_some() {}
            prefix_packets
        };

        let quiet_future = causal(0);
        let chaotic_future = causal(9);
        assert_eq!(quiet_future.len(), 8);
        assert_eq!(quiet_future, chaotic_future);
    }
}

#[test]
fn scene_cut_isolates_window_and_resets_confidence_preserving_ledger() {
    let mut base_vbr = Vbr::new(300, (30, 1)).unwrap();
    base_vbr.drift = 20_000;
    base_vbr.excess = 20_000;
    let scene_a: Vec<FramePlanInfo> = (0..12u64)
        .map(|i| FramePlanInfo {
            complexity: 60_000,
            group_end: 12,
            queue_boundary: true,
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
        .collect();
    let mut with_cut = scene_a.clone();
    with_cut.extend((12..24u64).map(|i| FramePlanInfo {
        complexity: 900_000,
        group_end: 120,
        scene_cut: i == 12,
        queue_boundary: true,
        ..plan(
            i,
            if i == 12 {
                FrameType::Key
            } else {
                FrameType::Inter
            },
            0,
        )
    }));
    let mut vbr_only_a = base_vbr.clone();
    vbr_only_a.plan_window(&scene_a);
    let q_only_a = vbr_only_a.frame_qp(&scene_a[0]);

    let mut vbr_cut = base_vbr.clone();
    vbr_cut.plan_window(&with_cut);
    let q_with_cut = vbr_cut.frame_qp(&with_cut[0]);
    assert_eq!(q_with_cut, q_only_a);

    let mut vbr_periodic = base_vbr.clone();
    let mut with_periodic = with_cut.clone();
    with_periodic[12].scene_cut = false;
    vbr_periodic.plan_window(&with_periodic);
    assert!(vbr_periodic.frame_qp(&with_periodic[0]) >= q_with_cut);

    vbr_cut.model_q8[0][0] = [Some(512), Some(256)];
    vbr_cut.base_reference = Some(90);
    let saved_drift = vbr_cut.drift;
    let saved_excess = vbr_cut.excess;
    vbr_cut.plan_window(&with_cut[12..]);
    assert_eq!(vbr_cut.base_reference, None);
    assert_eq!(vbr_cut.model_q8[0], [[None; 2]; CLASSES]);
    assert_eq!(vbr_cut.drift, saved_drift);
    assert_eq!(vbr_cut.excess, saved_excess);

    let run = |threads: usize| {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(7).unwrap();
        cfg.preset_overrides = tool_overrides(7);
        cfg.threads = splot_parallel::ThreadCount::from_count_or_auto(threads);
        cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 160 };

        let total = 70u64;
        let mut enc = Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
        let mut packets = Vec::new();
        for idx in 0..=total {
            if idx == total {
                enc.flush().unwrap();
            } else {
                let (scene, shift) = if idx < 35 {
                    (0, idx as usize * 3)
                } else {
                    (1000, (idx - 35) as usize * 2)
                };
                enc.send_frame(frame(&cfg, idx, shift, scene)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                packets.push(pkt);
            }
        }
        assert!(enc.clock.is_balanced());
        assert!(enc.clock.matches_ledger(&enc.ledger));
        assert_eq!(enc.ledger.reserved_count(), 0);
        assert!(
            packets
                .iter()
                .any(|p| p.display_index == 35 && p.frame_type == FrameType::Key),
            "scene cut at 35 must trigger a key frame"
        );
        let bitstreams: Vec<Vec<u8>> = packets.into_iter().map(|p| p.data).collect();
        let decoded = decode(&bitstreams.concat());
        assert_eq!(decoded.len(), total as usize * (64 * 64 * 3 / 2));
        bitstreams
    };

    let single = run(1);
    assert_eq!(run(4), single);
}
