// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[test]
fn confidence_blend_preserves_uniform_zero_and_damps_extreme_skew() {
    let uniform = vec![5_000u64; 16];
    let zeros = vec![0u64; 16];
    assert!(
        Vbr::new(300, (30, 1))
            .unwrap()
            .with_first_pass(&uniform)
            .budgets
            .is_empty()
    );
    assert!(
        Vbr::new(300, (30, 1))
            .unwrap()
            .with_first_pass(&zeros)
            .budgets
            .is_empty()
    );

    let mut skewed = vec![1_000u64; 24];
    skewed[0] = 30_000;
    skewed[12] = 0;
    skewed[23] = 20_000;
    let vbr = Vbr::new(300, (30_000, 1_001))
        .unwrap()
        .with_first_pass(&skewed);
    assert_eq!(vbr.budgets.len(), skewed.len());
    assert_eq!(vbr.budgets[12], 0);
    assert!(vbr.budgets[0] > vbr.budgets[23]);
    assert!(vbr.budgets[23] > vbr.budgets[1]);

    let expected_total = allocator::clock_total_u128(skewed.len() as u64, 300_000, (30_000, 1_001));
    let actual_total: u128 = vbr.budgets.iter().map(|&b| u128::from(b)).sum();
    assert_eq!(actual_total, expected_total);

    let raw_mean = expected_total / skewed.len() as u128;
    let raw_sum: u128 = skewed.iter().map(|&b| u128::from(b)).sum();
    assert!(u128::from(vbr.budgets[0]) * raw_sum < u128::from(skewed[0]) * expected_total * 9 / 10);
    assert!(u128::from(vbr.budgets[1]) * raw_sum > u128::from(skewed[1]) * expected_total);
    assert!(u128::from(vbr.budgets[1]) > raw_mean / 3);

    let mut still_to_motion = vec![40u64; 96];
    for w in &mut still_to_motion[64..] {
        *w = 1_000;
    }
    let stm = Vbr::new(96, (30, 1))
        .unwrap()
        .with_first_pass(&still_to_motion);
    let stm_total = allocator::clock_total_u128(96, 96_000, (30, 1));
    let stm_raw: u128 = still_to_motion.iter().map(|&b| u128::from(b)).sum();
    let static_sum: u128 = stm.budgets[..64].iter().map(|&b| u128::from(b)).sum();
    let raw_static_share = (64 * 40 * stm_total) / stm_raw;
    assert!(static_sum < raw_static_share * 3 / 2);
}

#[test]
fn confidence_blend_preserves_one_pass_and_decodes_two_pass_mixed_motion() {
    let mut cfg = Config::new(SIZE.0, SIZE.1);
    cfg.preset = Preset::new(10).unwrap();
    cfg.preset_overrides = tool_overrides(10);
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 180 };

    let total = 30u64;
    let encode_stream = |c: &Config| {
        let mut enc = Encoder::new_with_extent(c.clone(), StreamExtent::Verified(total)).unwrap();
        let mut packets = Vec::new();
        for i in 0..=total {
            if i == total {
                enc.flush().unwrap();
            } else {
                let shift = if i < 10 { 0 } else { (i - 10) as usize * 5 };
                enc.send_frame(frame(c, i, shift, 0)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                packets.push(pkt.data);
            }
        }
        assert!(enc.clock.is_balanced());
        assert!(enc.clock.matches_ledger(&enc.ledger));
        assert_eq!(enc.ledger.reserved_count(), 0);
        packets
    };

    let p1 = encode_stream(&cfg);
    let mut uniform_cfg = cfg.clone();
    uniform_cfg.first_pass = vec![9_000; total as usize];
    assert_eq!(encode_stream(&uniform_cfg), p1);

    let mut pass1 = crate::FirstPass::new(&cfg).unwrap();
    for i in 0..total {
        let shift = if i < 10 { 0 } else { (i - 10) as usize * 5 };
        pass1.send_frame(frame(&cfg, i, shift, 0)).unwrap();
    }
    let mut two_pass_cfg = cfg.clone();
    two_pass_cfg.first_pass = pass1.finish().unwrap();
    let p2 = encode_stream(&two_pass_cfg);
    assert_eq!(
        decode(&p2.concat()).len(),
        total as usize * (SIZE.0 as usize * SIZE.1 as usize * 3 / 2)
    );
}
