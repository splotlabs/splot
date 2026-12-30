// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::cli_driver::frame_fingerprint;
use crate::config::ContentClass;

fn encode_verified(
    base: &Config,
    total: u64,
    first_pass: Vec<u64>,
    make_frame: impl Fn(&Config, u64) -> SourceFrame,
) -> Vec<(Vec<u8>, Vec<FrameStats>)> {
    let mut cfg = base.clone();
    cfg.first_pass = first_pass;
    let mut enc = Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
    let mut out = Vec::new();
    for i in 0..=total {
        if i == total {
            enc.flush().unwrap();
        } else {
            enc.send_frame(make_frame(&cfg, i)).unwrap();
        }
        while let Some(pkt) = enc.receive_packet().unwrap() {
            out.push((pkt.data, pkt.stats));
        }
    }
    assert_eq!(out.len(), total as usize);
    assert!(enc.clock.is_balanced());
    assert!(enc.clock.matches_ledger(&enc.ledger));
    assert_eq!(enc.ledger.reserved_count(), 0);
    out
}

#[test]
fn empty_uniform_and_zero_probe_parity_under_verified_extent() {
    let total = 36u64;
    let mut natural = Config::new(64, 64);
    natural.preset = Preset::new(10).unwrap();
    natural.preset_overrides = tool_overrides(10);
    natural.frame_rate = (30_000, 1_001);
    natural.rate_control = RateControlMode::Vbr { bitrate_kbps: 140 };

    for threads in [1usize, 4] {
        let mut cfg = natural.clone();
        cfg.threads = splot_parallel::ThreadCount::from_count_or_auto(threads);
        let baseline = encode_verified(&cfg, total, Vec::new(), |c, i| {
            frame(c, i, i as usize * 3, 0)
        });
        for probe in [
            vec![0; total as usize],
            vec![5_000; total as usize],
            vec![5_000; 12],
            vec![5_000; 90],
        ] {
            let got = encode_verified(&cfg, total, probe, |c, i| frame(c, i, i as usize * 3, 0));
            assert_eq!(got, baseline, "natural threads={threads}");
        }
    }

    let mut screen = Config::new(64, 64);
    screen.preset = Preset::new(8).unwrap();
    screen.preset_overrides = tool_overrides(8);
    screen.bit_depth = BitDepth::Ten;
    screen.frame_rate = (15, 1);
    screen.content_class = ContentClass::Screen;
    screen.rate_control = RateControlMode::Vbr { bitrate_kbps: 80 };

    for still in [true, false] {
        let screen_baseline = encode_verified(&screen, 24, Vec::new(), |c, i| {
            frame(c, i, if still { 0 } else { i as usize }, 0)
        });
        for probe in [vec![0; 24], vec![4_000; 24]] {
            let got = encode_verified(&screen, 24, probe, |c, i| {
                frame(c, i, if still { 0 } else { i as usize }, 0)
            });
            assert_eq!(got, screen_baseline, "screen still={still}");
        }
    }

    let mut diff = screen.clone();
    diff.first_pass = (0..24)
        .map(|i| if i == 0 { 20_000 } else { 1_000 })
        .collect();
    let enc_diff = Encoder::new_with_extent(diff, StreamExtent::Verified(24)).unwrap();
    let enc_empty = Encoder::new_with_extent(screen, StreamExtent::Verified(24)).unwrap();
    assert_eq!(
        enc_diff.base_qindex_estimate(),
        enc_empty.base_qindex_estimate()
    );
}

#[test]
fn truncated_probe_and_forced_key_mismatch_fallback() {
    let truncated_key = [100u64, 1, 1, 1, 1, 1, 1, 1];
    let vbr_short = Vbr::new(200, (30, 1))
        .unwrap()
        .with_first_pass(&truncated_key);
    assert_eq!(
        vbr_short.target_range(0, 16),
        allocator::clock_total_u128(16, 200_000, (30, 1))
    );
    let key_beyond_probe = plan(10, FrameType::Key, 0);
    assert!(!vbr_short.probe_funded_key(&key_beyond_probe, 0));

    let mut mismatch = vec![10u64; 16];
    mismatch[0] = 200;
    let base = |group_end, fp: &[u64]| {
        let mut vbr = Vbr::new(200, (30, 1)).unwrap().with_first_pass(fp);
        let mut window: Vec<_> = (0..16).map(|i| plan(i, FrameType::Inter, 0)).collect();
        window[8] = FramePlanInfo {
            complexity: 400_000,
            group_end,
            ..plan(8, FrameType::Key, 0)
        };
        vbr.plan_window(&window);
        vbr.base
    };
    assert!(base(128, &mismatch) < base(16, &mismatch));
    assert!(base(128, &truncated_key) < base(16, &truncated_key));

    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(9).unwrap();
    cfg.preset_overrides = tool_overrides(9);
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 150 };

    let mut fp_short = vec![10_000u64; 16];
    fp_short[0] = 50_000;
    let short_out = encode_verified(&cfg, 40, fp_short, |c, i| {
        let f = frame(c, i, i as usize * 3, 0);
        if i == 24 { f.with_key_frame() } else { f }
    });
    assert!(
        short_out
            .iter()
            .any(|(_, stats)| stats.iter().any(|s| s.display_index == 24))
    );

    let mut fp_long = vec![2_000u64; 96];
    fp_long[0] = 40_000;
    let long_out = encode_verified(&cfg, 32, fp_long, |c, i| {
        let f = frame(c, i, i as usize * 2, 0);
        if i == 12 { f.with_key_frame() } else { f }
    });
    let bitstreams: Vec<u8> = long_out.into_iter().flat_map(|(d, _)| d).collect();
    assert_eq!(decode(&bitstreams).len(), 32 * (64 * 64 * 3 / 2));
}

#[test]
fn repeated_pts_and_retry_exclusion_in_first_pass_and_two_pass() {
    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(9).unwrap();
    cfg.preset_overrides = tool_overrides(9);
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 130 };

    let total = 24u64;
    let make = |c: &Config, i: u64| frame(c, (i / 3) * 10, i as usize * 2, 0);

    let mut pass1 = FirstPass::new(&cfg).unwrap();
    for i in 0..total {
        pass1.send_frame(make(&cfg, i)).unwrap();
    }
    let fp = pass1.finish().unwrap();
    assert_eq!(fp.len(), total as usize);
    assert!(fp.iter().all(|&bits| bits > 0));

    let out = encode_verified(&cfg, total, fp, make);
    let bitstreams: Vec<u8> = out.into_iter().flat_map(|(d, _)| d).collect();
    assert_eq!(
        decode(&bitstreams).len(),
        total as usize * (64 * 64 * 3 / 2)
    );
}

#[test]
fn frame_fingerprint_detects_single_sample_change_at_both_depths() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cfg = Config::new(32, 32);
        cfg.bit_depth = depth;
        let a = frame(&cfg, 0, 1, 0);
        let b = frame(&cfg, 1, 1, 0);
        assert_eq!(frame_fingerprint(&a), frame_fingerprint(&b));
        let mut planes = a.samples();
        planes[0][17] ^= 1;
        let altered = SourceFrame::new(&cfg, 0, planes).unwrap();
        assert_ne!(frame_fingerprint(&a), frame_fingerprint(&altered));
    }
}

#[test]
fn screen_first_pass_does_not_starve_low_weight_inter_prefix() {
    let screen_plan = |i: u64, frame_type: FrameType, end: u64, conserved: i128| FramePlanInfo {
        frame_index: i,
        display_index: i,
        frame_type,
        layer: 0,
        complexity: if (1..=4).contains(&i) {
            20_000
        } else if i < 16 {
            800_000
        } else {
            4_000_000
        },
        min_complexity: 20_000,
        intra_complexity: 4_000_000,
        qindex_offset: 0,
        bit_depth: BitDepth::Eight,
        is_screen: true,
        repeated_rows: false,
        group_end: 96,
        window_extent: StreamExtent::Verified(96),
        conserved_budget: Some(conserved),
        scene_cut: false,
        queue_boundary: end < 96,
    };

    let mut fp_low_prefix = vec![45_000u64; 96];
    fp_low_prefix[0] = 1_500_000;
    for w in &mut fp_low_prefix[1..24] {
        *w = 4_000;
    }

    let mut fp_high_prefix = vec![10_000u64; 96];
    fp_high_prefix[0] = 1_500_000;
    for w in &mut fp_high_prefix[1..59] {
        *w = 50_000;
    }

    let step_to_inter1 = |fp: &[u64]| {
        let mut vbr = Vbr::new(150, (30, 1)).unwrap().with_first_pass(fp);
        let total = 96 * 5_000i128;
        let win0: Vec<_> = (0..58)
            .map(|i| {
                screen_plan(
                    i,
                    if i == 0 {
                        FrameType::Key
                    } else {
                        FrameType::Inter
                    },
                    58,
                    total,
                )
            })
            .collect();
        vbr.plan_window(&win0);
        let key_qp = vbr.frame_qp(&win0[0]);
        let key_bits = 180_000u64;
        vbr.update(&FrameStats {
            frame_index: 0,
            display_index: 0,
            pts: 0,
            qp: key_qp,
            bits: key_bits,
            xpsnr_y: 0.0,
            xpsnr_u: 0.0,
            xpsnr_v: 0.0,
            psnr_y: 0.0,
            psnr_u: 0.0,
            psnr_v: 0.0,
        });
        let win1: Vec<_> = (1..59)
            .map(|i| screen_plan(i, FrameType::Inter, 59, total - i128::from(key_bits)))
            .collect();
        vbr.plan_window(&win1);
        (vbr.base, vbr)
    };

    let (base_1p, _) = step_to_inter1(&[]);
    let (base_low, mut vbr_low) = step_to_inter1(&fp_low_prefix);
    let (base_high, _) = step_to_inter1(&fp_high_prefix);
    assert!(
        base_low > 1 && base_1p > 1,
        "base_low={base_low}, base_1p={base_1p}"
    );
    assert!(
        base_low <= base_1p,
        "low-weight screen prefix starved: 2p={base_low} vs 1p={base_1p}"
    );
    assert!(
        base_high <= base_1p,
        "high-weight screen prefix lost priority: 2p={base_high} vs 1p={base_1p}"
    );

    let tail: Vec<_> = (78..96)
        .map(|i| screen_plan(i, FrameType::Inter, 96, 25_000))
        .collect();
    vbr_low.plan_window(&tail);
    assert!(
        vbr_low.base > base_low,
        "ending window must still tighten on conserved deficit: {} vs {}",
        vbr_low.base,
        base_low
    );

    let mut fp_zero_tail = vec![0u64; 140];
    fp_zero_tail[0] = 1_000_000_000;
    let run_huge = |excess: i64| {
        let mut vbr = Vbr::new(1_000_000, (1, 1))
            .unwrap()
            .with_first_pass(&fp_zero_tail);
        let win0: Vec<_> = (0..58)
            .map(|i| FramePlanInfo {
                complexity: if i == 1 { 20_000 } else { 5_000_000_000 },
                min_complexity: 20_000,
                intra_complexity: 5_000_000_000,
                is_screen: true,
                group_end: 140,
                window_extent: StreamExtent::Unknown,
                conserved_budget: None,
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
        vbr.plan_window(&win0);
        vbr.excess = excess;
        let win1: Vec<_> = (1..59)
            .map(|i| FramePlanInfo {
                complexity: if i == 1 { 20_000 } else { 5_000_000_000 },
                min_complexity: 20_000,
                intra_complexity: 5_000_000_000,
                is_screen: true,
                group_end: 140,
                window_extent: StreamExtent::Unknown,
                conserved_budget: None,
                queue_boundary: true,
                ..plan(i, FrameType::Inter, 0)
            })
            .collect();
        vbr.plan_window(&win1);
        (vbr.base, vbr.screen_key_limit)
    };
    let (base_2b, lim_2b) = run_huge(2_000_000_000);
    let (base_3b, lim_3b) = run_huge(3_000_000_000);
    let (base_surplus, lim_surplus) = run_huge(-10_000_000_000);
    assert_eq!((base_2b, lim_2b), (base_3b, lim_3b));
    assert!(lim_2b < lim_surplus);
    assert!(base_2b >= base_surplus);
}
