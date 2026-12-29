// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unified temporal-unit [`Reservoir`] tests for CBR and capped CRF.

use super::*;

/// [`Reservoir`] holds hidden/repeat bits in `pending` without refilling
/// until the completed temporal unit closes.
#[test]
fn reservoir_hidden_and_repeat() {
    let mut r = Reservoir::new(1_000, 700, 0, (30, 1)).unwrap();
    for bits in [200, 150, 300] {
        r.add(bits, true).unwrap();
    }
    assert_eq!((r.credit(), r.ticks()), (700, 0));
    r.finish_with_refill(100, 0, true).unwrap();
    assert_eq!((r.credit(), r.ticks()), (150, 1));
    r.add(16, true).unwrap();
    r.finish_with_refill(100, 0, true).unwrap();
    assert_eq!((r.credit(), r.ticks(), r.payload()), (234, 2, 666));
}

/// [`Reservoir`] rejects a temporal unit exceeding prior credit without
/// mutating `pending`, `payload`, or `ticks`.
#[test]
fn reservoir_no_refill_before_removal() {
    use crate::rate_control::reservoir::ReservoirError;

    let mut r = Reservoir::new(1_000, 400, 0, (30, 1)).unwrap();
    r.add(350, true).unwrap();
    assert_eq!(
        r.add(60, true),
        Err(ReservoirError::Infeasible {
            needed: 410,
            credit: 400,
        })
    );
    assert_eq!((r.pending(), r.payload(), r.ticks()), (350, 0, 0));
}

/// [`Reservoir`] separates padding OBUs from useful video bits and tracks
/// saturated refill credit in `lost`.
#[test]
fn reservoir_padding_is_not_useful_video() {
    for pad in [0, 80] {
        let mut r = Reservoir::new(1_000, 1_000, 0, (30, 1)).unwrap();
        r.add(24, true).unwrap();
        r.finish_with_refill(104, pad, true).unwrap();
        assert_eq!(
            (r.useful_video(), r.credit(), r.lost()),
            (24, 1_000, 80 - pad)
        );
    }
}

/// Capped CRF clamps qindex upward under pressure, emits zero padding, and
/// returns to its requested CRF base when buffer pressure clears.
#[test]
fn capped_crf_pressure_recovery_and_zero_padding() {
    let mut cfg = Config::new(SIZE.0, SIZE.1);
    cfg.preset = Preset::new(9).unwrap();
    cfg.preset_overrides = tool_overrides(9);
    cfg.rate_control = capped(24, 30, (500, 250));
    let crf_base = Crf { crf: 24 }.base_qindex(cfg.bit_depth);

    let mut enc = Encoder::new(cfg.clone()).unwrap();
    let mut qps = Vec::new();
    for i in 0..48u64 {
        let src = if i < 16 {
            frame(&cfg, i, 4 * i as usize, 0)
        } else {
            frame(&cfg, 16, 0, 1)
        };
        enc.send_frame(src).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            qps.extend(pkt.stats.iter().map(|s| s.qp));
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        qps.extend(pkt.stats.iter().map(|s| s.qp));
    }

    let reservoir = enc.reservoir.as_ref().unwrap();
    assert_eq!(reservoir.padding(), 0);
    assert_eq!(enc.clock.padding, 0);
    assert_eq!(reservoir.violations(), 0);
    assert_eq!(reservoir.max_violation_bits(), 0);
    assert_eq!(reservoir.payload(), enc.clock.emitted_payload);
    assert!(qps[..16].iter().any(|&q| q > crf_base), "{qps:?}");
    assert!(qps[32..].iter().any(|&q| q <= crf_base), "{qps:?}");
}

/// CBR enforces [`Reservoir`] invariants across buffer sizes, initial levels,
/// padding, `--low-delay`, `30000/1001` fractional fps, and `Encoder::reconfigure()`.
#[test]
fn cbr_reservoir_buffers_initial_levels_low_delay_and_fractional_fps() {
    use crate::rate_control::allocator::clock_total;

    assert_eq!(
        (0..30_000u64)
            .map(|k| {
                clock_total(k + 1, 412_000, (30_000, 1_001))
                    - clock_total(k, 412_000, (30_000, 1_001))
            })
            .sum::<u64>(),
        412_000 * 1_001
    );

    for buffer_ms in [100, 250, 500, 1_000, 2_000] {
        for initial_ms in [0, buffer_ms / 2, buffer_ms] {
            for padding in [false, true] {
                let mut cfg = Config::new(SIZE.0, SIZE.1);
                cfg.preset = Preset::new(9).unwrap();
                cfg.preset_overrides = tool_overrides(9);
                if padding {
                    cfg.preset_overrides.extend(
                        ["mini_gop_size", "bitrate_mini_gop_size", "lookahead_frames"]
                            .map(|field| (field.to_owned(), "1".to_owned())),
                    );
                }
                cfg.frame_rate = (30_000, 1_001);
                cfg.rate_control = RateControlMode::Cbr {
                    bitrate_kbps: 80,
                    buffer_ms,
                    initial_ms,
                };
                cfg.cbr_padding = padding;
                let mut enc = Encoder::new(cfg.clone()).unwrap();
                if padding {
                    assert_eq!(enc.packet_delay().frames, 0);
                }
                for i in 0..16u64 {
                    let src = if padding {
                        frame(&cfg, 0, 0, 0)
                    } else {
                        frame(&cfg, i, 2 * i as usize, 0)
                    };
                    enc.send_frame(src).unwrap();
                    while enc.receive_packet().unwrap().is_some() {}
                }
                enc.flush().unwrap();
                while enc.receive_packet().unwrap().is_some() {}

                let res = enc.reservoir.as_ref().unwrap();
                assert_eq!(res.pending(), 0, "{buffer_ms} {initial_ms} {padding}");
                assert_eq!(res.ticks(), 16, "{buffer_ms} {initial_ms} {padding}");
                assert_eq!(res.payload(), enc.clock.emitted_payload);
                assert_eq!(res.padding(), enc.clock.padding);
                assert_eq!(res.useful_video(), enc.clock.useful_bits());
                if initial_ms > 0 {
                    assert_eq!(res.violations(), 0, "{buffer_ms} {initial_ms} {padding}");
                }
            }
        }
    }

    let make_cbr = |kbps, buffer_ms, initial_ms| {
        let mut cfg = Config::new(SIZE.0, SIZE.1);
        cfg.preset = Preset::new(9).unwrap();
        cfg.preset_overrides = tool_overrides(9);
        cfg.rate_control = RateControlMode::Cbr {
            bitrate_kbps: kbps,
            buffer_ms,
            initial_ms,
        };
        cfg.cbr_padding = true;
        cfg
    };
    let cfg1 = make_cbr(60, 500, 250);
    let cfg2 = make_cbr(90, 1_000, 500);
    let mut enc = Encoder::new(cfg1.clone()).unwrap();
    for _ in 0..12 {
        enc.send_frame(frame(&cfg1, 0, 0, 0)).unwrap();
        while enc.receive_packet().unwrap().is_some() {}
    }
    enc.reconfigure(cfg2.clone()).unwrap();
    for _ in 12..24 {
        enc.send_frame(frame(&cfg2, 0, 0, 0)).unwrap();
        while enc.receive_packet().unwrap().is_some() {}
    }
    enc.flush().unwrap();
    while enc.receive_packet().unwrap().is_some() {}

    let res = enc.reservoir.as_ref().unwrap();
    assert_eq!(res.pending(), 0);
    assert_eq!(res.ticks(), 24);
    assert_eq!(res.payload(), enc.clock.emitted_payload);
    assert_eq!(res.padding(), enc.clock.padding);
    assert_eq!(res.useful_video(), enc.clock.useful_bits());
    assert!(enc.clock.is_balanced());
    assert!(enc.clock.matches_ledger(&enc.ledger));
}
