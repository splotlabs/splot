// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

/// [`Ledger`] overlap, sibling replacement, and reservation cancellation.
#[test]
fn ledger_overlap_and_sibling() {
    let mut book = Ledger::new(1_000_000);
    for token in [1, 2, 3] {
        book.admit(token, 250_000, 0, true).unwrap();
    }
    book.attempt(1, 630_000, true, false, 0).unwrap();
    assert_eq!(book.available(2, 0), 120_000);
    assert_eq!(book.available(4, 0), -130_000);
    book.admit(2, 120_000, 0, true).unwrap();
    assert_eq!(book.free(), 0);
    book.cancel(2).unwrap();
    assert_eq!(book.free(), 120_000);
}

/// [`Ledger`] keeps reservations untouched on rejected retries, enforces `future_floor`
/// on strict commit, and rejects duplicate commits.
#[test]
fn ledger_retries_and_future_floor() {
    use crate::rate_control::ledger::LedgerError;

    let mut book = Ledger::new(1_000);
    book.admit(0, 500, 350, true).unwrap();
    book.attempt(0, 850, false, true, 0).unwrap();
    assert_eq!(book.free(), 500);
    assert_eq!(book.committed(), 0);
    assert_eq!(book.attempts(), 1);
    assert_eq!(
        book.attempt(0, 740, true, true, 350),
        Err(LedgerError::Infeasible {
            needed: 740,
            available: 650,
        })
    );
    assert_eq!(book.free(), 500);
    assert_eq!(book.reserved_count(), 1);
    assert_eq!(book.attempts(), 1);
    book.attempt(0, 640, true, true, 350).unwrap();
    assert_eq!(book.free(), 360);
    assert_eq!(book.reserved_count(), 0);
    assert_eq!(book.committed_count(), 1);
    assert_eq!(
        book.attempt(0, 100, true, true, 0),
        Err(LedgerError::UnknownReservation)
    );
    assert_eq!(
        book.admit(0, 100, 0, true),
        Err(LedgerError::AlreadyCommitted)
    );
}

/// [`Ledger`] preserves signed overdraw without unsigned wrap or clamping.
#[test]
fn ledger_signed_overdraw() {
    let mut book = Ledger::new(100);
    book.admit(0, 100, 0, true).unwrap();
    book.attempt(0, 128, true, false, 0).unwrap();
    assert_eq!(book.free(), -28);
    assert_eq!(book.committed(), 128);
}

/// Worker completion order does not alter coding-order [`Ledger`] commits or balance.
#[test]
fn ledger_completion_order() {
    let permutations = [
        [0usize, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let sizes = [260i128, 310, 270];
    let mut outcomes = Vec::new();
    for order in permutations {
        let mut book = Ledger::new(900);
        for token in 0..3u64 {
            book.admit(token, 300, 0, true).unwrap();
        }
        let mut completed = [0i128; 3];
        for idx in order {
            completed[idx] = sizes[idx];
        }
        for (token, &bits) in completed.iter().enumerate() {
            book.attempt(token as u64, bits, true, true, 0).unwrap();
        }
        outcomes.push((book.free(), book.committed(), book.committed_count()));
    }
    assert!(outcomes.iter().all(|&x| x == (60, 840, 3)));
}

/// Coding-order ledger commits and output-order temporal-unit closures reconcile to
/// total IVF payload bytes across VBR 1p/2p, CBR padded/unpadded, Capped CRF retries,
/// sequence changes, and multi-thread execution.
#[test]
fn coding_and_output_clocks_reconcile_to_ivf_payload() {
    use splot_core::ivf::{IvfFrameCursor, IvfFrameRead, parse_ivf_header};
    use splot_parallel::ThreadCount;

    use crate::FirstPass;
    use crate::ivf::IvfWriter;
    use crate::trace::{DecisionTraceRequest, FrameOutcome};

    let base = |rc: RateControlMode, padding: bool, threads: usize| {
        let mut cfg = Config::new(SIZE.0, SIZE.1);
        cfg.preset = Preset::new(9).unwrap();
        cfg.preset_overrides = tool_overrides(9);
        cfg.rate_control = rc;
        cfg.cbr_padding = padding;
        cfg.threads = ThreadCount::from(threads);
        cfg
    };

    let mut vbr_base = base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1);
    let mut pass1 = FirstPass::new(&vbr_base).unwrap();
    for i in 0..24 {
        pass1
            .send_frame(frame(&vbr_base, i, 3 * i as usize, 0))
            .unwrap();
    }
    let fp = pass1.finish().unwrap();
    vbr_base.first_pass = fp;

    let modes = [
        (
            "crf_parallel",
            base(RateControlMode::Crf { crf: 28 }, false, 1),
        ),
        (
            "vbr_1p",
            base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1),
        ),
        ("vbr_2p", vbr_base),
        (
            "cbr_unpadded",
            base(
                RateControlMode::Cbr {
                    bitrate_kbps: 60,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                false,
                1,
            ),
        ),
        (
            "cbr_padded",
            base(
                RateControlMode::Cbr {
                    bitrate_kbps: 60,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                true,
                1,
            ),
        ),
        (
            "capped_crf_retries",
            base(
                RateControlMode::CappedCrf {
                    crf: 10,
                    max_bitrate_kbps: 20,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                false,
                1,
            ),
        ),
    ];

    for (name, cfg) in modes {
        let run = |threads: usize, with_trace: bool| {
            let mut cfg = cfg.clone();
            cfg.threads = ThreadCount::from(threads);
            let mut enc = Encoder::new(cfg.clone()).unwrap();
            if with_trace {
                enc.start_decision_trace(DecisionTraceRequest::new(0..24, usize::MAX, usize::MAX));
            }
            let mut ivf = IvfWriter::new(Vec::new(), &cfg).unwrap();
            let mut packets = Vec::new();
            for i in 0..24 {
                let shift = if name == "cbr_padded" {
                    0
                } else {
                    3 * i as usize
                };
                let src = if name == "cbr_padded" {
                    frame(&cfg, 0, 0, 0)
                } else {
                    frame(&cfg, i, shift, 0)
                };
                enc.send_frame(src).unwrap();
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    ivf.write_packet(&pkt).unwrap();
                    packets.push(pkt);
                }
            }
            enc.flush().unwrap();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                ivf.write_packet(&pkt).unwrap();
                packets.push(pkt);
            }
            let ivf_bytes = ivf.finish().unwrap();
            let header = parse_ivf_header(&ivf_bytes).unwrap();
            let mut cursor = IvfFrameCursor::new(&ivf_bytes, header);
            let mut ivf_payload_bits = 0u64;
            while let IvfFrameRead::Frame(ivf_frame) = cursor.next_frame_record().unwrap() {
                ivf_payload_bits += ivf_frame.payload.len() as u64 * 8;
            }
            assert!(enc.clock.is_balanced(), "{name}");
            assert!(enc.clock.matches_ledger(&enc.ledger), "{name}");
            assert_eq!(enc.ledger.reserved_count(), 0, "{name}");
            assert_eq!(enc.clock.emitted_payload, ivf_payload_bits, "{name}");
            assert_eq!(
                enc.clock.useful_bits() + enc.clock.padding,
                ivf_payload_bits,
                "{name}"
            );
            if name == "cbr_padded" {
                assert!(enc.clock.padding > 0, "{name}");
            }
            let trace = enc.take_decision_trace();
            (packets, enc.ledger, enc.clock, trace)
        };

        let (p1, l1, c1, trace) = run(1, true);
        let (p4, l4, c4, _) = run(4, false);
        assert_eq!(p1, p4, "{name}: 1T == 4T packets");
        assert_eq!(l1.committed(), l4.committed(), "{name}: 1T == 4T committed");
        assert_eq!(c1, c4, "{name}: 1T == 4T clock");
        let trace = trace.unwrap();
        let rec = trace.reconciliation.unwrap();
        assert_eq!(rec.emitted_payload_bits, c1.emitted_payload, "{name}");
        assert_eq!(rec.ledger_committed, l1.committed(), "{name}");
        let recoded_events = trace
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    crate::DecisionEvent::Frame(a) if a.outcome == FrameOutcome::Recoded
                )
            })
            .count() as u64;
        assert_eq!(rec.retries, recoded_events, "{name}");
        if name == "capped_crf_retries" {
            assert!(rec.retries > 0, "{name}");
        }
        assert_eq!(
            rec.ledger_attempts,
            l1.committed_count() as u64 + rec.retries,
            "{name}"
        );
    }

    let cfg1 = base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1);
    let cfg2 = base(
        RateControlMode::Cbr {
            bitrate_kbps: 90,
            buffer_ms: 500,
            initial_ms: 250,
        },
        true,
        1,
    );
    let mut enc = Encoder::new(cfg1.clone()).unwrap();
    let mut total_packet_bits = 0u64;
    for i in 0..12 {
        enc.send_frame(frame(&cfg1, i, 2 * i as usize, 0)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            total_packet_bits += pkt.data.len() as u64 * 8;
        }
    }
    for pkt in enc.reconfigure(cfg2.clone()).unwrap() {
        total_packet_bits += pkt.data.len() as u64 * 8;
    }
    for i in 12..24 {
        enc.send_frame(frame(&cfg2, i, 2 * i as usize, 0)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            total_packet_bits += pkt.data.len() as u64 * 8;
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        total_packet_bits += pkt.data.len() as u64 * 8;
    }
    assert!(enc.clock.is_balanced());
    assert!(enc.clock.matches_ledger(&enc.ledger));
    assert_eq!(enc.ledger.reserved_count(), 0);
    assert_eq!(enc.clock.emitted_payload, total_packet_bits);
}
