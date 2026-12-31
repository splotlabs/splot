// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Black-box rate-control regressions across modes, buffers, low delay, and sequence changes.

#![expect(clippy::unwrap_used, reason = "fails the test")]

use std::num::NonZeroU32;

use splot_core::annexb::parse_annex_b_obus;
use splot_core::ivf::{IvfFrameCursor, IvfFrameRead, parse_ivf_header};
use splot_core::types::ObuType;
use splot_decode::{DataProps, Decoder, DecoderSettings, SendStatus};
use splot_encode::ivf::IvfWriter;
use splot_encode::{
    BitDepth, Config, ContentClass, Crf, Encoder, Error, FirstPass, FramePlanInfo, FrameStats,
    Packet, Preset, RateControlMode, RateController, SourceFrame, ThreadCount, TileLayout,
    max_qindex,
};

fn base_config(width: u32, height: u32, bit_depth: BitDepth, rc: RateControlMode) -> Config {
    let mut cfg = Config::new(width, height);
    cfg.bit_depth = bit_depth;
    cfg.preset = Preset::new(10).unwrap();
    cfg.keyint = NonZeroU32::new(8).unwrap();
    cfg.threads = ThreadCount::from(1);
    cfg.rate_control = rc;
    cfg
}

fn source_frame(
    cfg: &Config,
    index: u64,
    high_detail: bool,
    force_key: bool,
) -> (SourceFrame, Vec<u8>) {
    let shift = cfg.bit_depth.bits() - 8;
    let sizes = cfg.plane_sizes().unwrap();
    let mut planes = Vec::with_capacity(3);
    let mut expected_bytes = Vec::new();
    for (p_idx, size) in sizes.into_iter().enumerate() {
        let (width, height) = (size.width(), size.height());
        let mut samples = Vec::with_capacity(width * height);
        for at in 0..width * height {
            let (x, y) = (at % width, at / width);
            let sample = if high_detail {
                let mut hash = ((x + index as usize * 17) as u32).wrapping_mul(0x9E37_79B1)
                    ^ ((y + p_idx * 31) as u32).wrapping_mul(0x85EB_CA77);
                hash ^= hash >> 15;
                ((20 + (hash % 210)) as u16) << shift
            } else {
                let val = if p_idx == 0 {
                    48 + ((x / 8 + y / 8 + index as usize * 3) % 24)
                } else {
                    128
                };
                (val as u16) << shift
            };
            samples.push(sample);
            if cfg.bit_depth == BitDepth::Eight {
                expected_bytes.push(sample as u8);
            } else {
                expected_bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        planes.push(samples);
    }
    let frame = SourceFrame::new(cfg, index, planes.try_into().unwrap()).unwrap();
    let frame = if force_key {
        frame.with_key_frame()
    } else {
        frame
    };
    (frame, expected_bytes)
}

fn encode_frames(cfg: &Config, frames: Vec<SourceFrame>) -> Vec<Packet> {
    let mut enc = Encoder::new(cfg.clone()).unwrap();
    let mut packets = Vec::with_capacity(frames.len());
    for frame in frames {
        enc.send_frame(frame).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        packets.push(pkt);
    }
    packets
}

fn decode_packets(packets: &[Packet]) -> Vec<(u64, (u32, u32), Vec<u8>)> {
    fn drain(dec: &mut Decoder, out: &mut Vec<(u64, (u32, u32), Vec<u8>)>) {
        while let Some(pic) = dec.get_picture().unwrap() {
            let mut bytes = Vec::new();
            let dims = (pic.width() as u32, pic.height() as u32);
            let frame = pic.decoded_frame().unwrap();
            frame.for_each_visible_byte_chunk(pic.simd_backend(), |c| bytes.extend_from_slice(c));
            out.push((pic.props().user_data, dims, bytes));
        }
    }
    let mut dec = Decoder::new(DecoderSettings::default()).unwrap();
    let mut out = Vec::with_capacity(packets.len());
    for pkt in packets {
        let props = DataProps::default().with_user_data(pkt.display_index);
        while dec.send_data(&pkt.data, props).unwrap() == SendStatus::Full {
            drain(&mut dec, &mut out);
        }
        drain(&mut dec, &mut out);
    }
    dec.drain();
    drain(&mut dec, &mut out);
    out
}

fn padding_obu_bytes(packets: &[Packet]) -> usize {
    packets
        .iter()
        .flat_map(|pkt| parse_annex_b_obus(&pkt.data).unwrap())
        .filter(|obu| obu.header.obu_type == ObuType::Padding)
        .map(|obu| obu.payload.len())
        .sum()
}

fn assert_ivf_roundtrip(cfg: &Config, packets: &[Packet]) {
    let mut writer = IvfWriter::new(Vec::new(), cfg).unwrap();
    for pkt in packets {
        writer.write_packet(pkt).unwrap();
    }
    let bytes = writer.finish().unwrap();
    let hdr = parse_ivf_header(&bytes).unwrap();
    assert_eq!(
        (hdr.timebase_denominator, hdr.timebase_numerator),
        cfg.frame_rate
    );
    let mut cursor = IvfFrameCursor::new(&bytes, hdr);
    let mut count = 0usize;
    let mut payload_bytes = 0usize;
    while let IvfFrameRead::Frame(frame) = cursor.next_frame_record().unwrap() {
        assert_eq!(frame.payload, packets[count].data);
        payload_bytes += frame.payload.len();
        count += 1;
    }
    assert_eq!(count, packets.len());
    assert_eq!(
        payload_bytes,
        packets.iter().map(|p| p.data.len()).sum::<usize>()
    );
}

#[test]
fn plain_crf_and_cqp_lossless_are_deterministic_and_bit_exact() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let extra = max_qindex(depth) - 255;
        let mut prev = 0u16;
        for crf in 1..=Crf::MAX {
            let q = Crf { crf }.base_qindex(depth);
            assert_eq!(q, (4 * u16::from(crf) + extra).min(max_qindex(depth)));
            assert!(q >= prev);
            prev = q;
        }
    }

    for (depth, rc, expected_qp) in [
        (BitDepth::Eight, RateControlMode::Crf { crf: 20 }, None),
        (BitDepth::Ten, RateControlMode::Crf { crf: 20 }, None),
        (BitDepth::Eight, RateControlMode::Crf { crf: 40 }, None),
        (BitDepth::Ten, RateControlMode::Crf { crf: 40 }, None),
        (
            BitDepth::Eight,
            RateControlMode::ConstantQp { qp: 80 },
            Some(80),
        ),
        (
            BitDepth::Ten,
            RateControlMode::ConstantQp { qp: 80 },
            Some(80),
        ),
        (
            BitDepth::Eight,
            RateControlMode::ConstantQp { qp: 0 },
            Some(0),
        ),
        (
            BitDepth::Ten,
            RateControlMode::ConstantQp { qp: 0 },
            Some(0),
        ),
    ] {
        let mut cfg = base_config(128, 64, depth, rc);
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        let inputs: Vec<_> = (0..8)
            .map(|i| source_frame(&cfg, i, false, false))
            .collect();
        let frames: Vec<_> = inputs.iter().map(|(f, _)| f.clone()).collect();
        let pkts_1t = encode_frames(&cfg, frames.clone());
        let mut cfg_4t = cfg.clone();
        cfg_4t.threads = ThreadCount::from(4);
        let pkts_4t = encode_frames(&cfg_4t, frames);
        assert_eq!(pkts_1t, pkts_4t, "{depth:?} {rc:?}");
        assert_ivf_roundtrip(&cfg, &pkts_1t);

        let decoded = decode_packets(&pkts_1t);
        assert_eq!(decoded.len(), 8);
        for (idx, (_, _, bytes)) in decoded.iter().enumerate() {
            if expected_qp == Some(0) {
                assert_eq!(bytes, &inputs[idx].1, "lossless mismatch at {idx}");
            }
        }
        for stats in pkts_1t.iter().flat_map(|p| &p.stats) {
            if let Some(qp) = expected_qp {
                assert_eq!(stats.qp, qp);
            }
            if expected_qp == Some(0) {
                assert!(stats.psnr_y.is_infinite());
            }
        }
    }
}

#[test]
fn capped_crf_never_pads_clamps_under_pressure_and_recovers() {
    let mut uncapped_cfg = base_config(64, 64, BitDepth::Eight, RateControlMode::Crf { crf: 18 });
    uncapped_cfg.preset = Preset::new(9).unwrap();
    uncapped_cfg.keyint = NonZeroU32::new(64).unwrap();
    uncapped_cfg.preset_overrides = vec![("reference_layers".to_owned(), "255".to_owned())];
    let mut loose_cfg = uncapped_cfg.clone();
    loose_cfg.preset_overrides.clear();
    loose_cfg.rate_control = RateControlMode::CappedCrf {
        crf: 18,
        max_bitrate_kbps: 50_000,
        buffer_ms: 1000,
        initial_ms: 500,
    };
    let mut tight_cfg = loose_cfg.clone();
    tight_cfg.rate_control = RateControlMode::CappedCrf {
        crf: 18,
        max_bitrate_kbps: 80,
        buffer_ms: 250,
        initial_ms: 125,
    };

    let frames: Vec<_> = (0..32)
        .map(|i| source_frame(&uncapped_cfg, i, i < 8, false).0)
        .collect();
    let uncapped = encode_frames(&uncapped_cfg, frames.clone());
    let loose = encode_frames(&loose_cfg, frames.clone());
    let tight = encode_frames(&tight_cfg, frames);

    assert_eq!(loose, uncapped);
    assert_eq!(padding_obu_bytes(&tight), 0);
    assert_eq!(decode_packets(&tight).len(), 32);

    let qps = |pkts: &[Packet]| -> Vec<(u64, u16)> {
        let mut out: Vec<_> = pkts
            .iter()
            .flat_map(|p| &p.stats)
            .map(|s| (s.display_index, s.qp))
            .collect();
        out.sort_unstable_by_key(|&(d, _)| d);
        out
    };
    let base_q = qps(&uncapped);
    let tight_q = qps(&tight);
    assert_eq!(base_q.len(), tight_q.len());
    assert!(
        tight_q
            .iter()
            .zip(&base_q)
            .any(|(&(da, qa), &(db, qb))| da == db && qa > qb),
        "tight cap did not clamp any frame: {tight_q:?} vs {base_q:?}"
    );
    let tail_tight = tight_q.last().unwrap().1;
    let tail_base = base_q.last().unwrap().1;
    assert_eq!(
        tail_tight, tail_base,
        "capped CRF did not recover at tail: {tight_q:?} vs {base_q:?}"
    );
}

#[test]
fn cbr_buffers_initial_levels_padding_and_low_delay_causality() {
    for buffer_ms in [100, 250, 500, 1000] {
        for initial_ms in [0, buffer_ms / 2, buffer_ms] {
            let rc = RateControlMode::Cbr {
                bitrate_kbps: 120,
                buffer_ms,
                initial_ms,
            };
            let cfg_1t = base_config(64, 64, BitDepth::Eight, rc);
            let mut cfg_3t = cfg_1t.clone();
            cfg_3t.threads = ThreadCount::from(3);
            let frames: Vec<_> = (0..10)
                .map(|i| source_frame(&cfg_1t, i, i < 3, false).0)
                .collect();
            let pkts_1t = encode_frames(&cfg_1t, frames.clone());
            let pkts_3t = encode_frames(&cfg_3t, frames);
            assert_eq!(pkts_1t, pkts_3t, "buf={buffer_ms} init={initial_ms}");
            assert_eq!(padding_obu_bytes(&pkts_1t), 0);
            assert_eq!(decode_packets(&pkts_1t).len(), 10);
        }
    }

    let mut unpadded = base_config(
        64,
        64,
        BitDepth::Eight,
        RateControlMode::Cbr {
            bitrate_kbps: 500,
            buffer_ms: 500,
            initial_ms: 500,
        },
    );
    unpadded.cbr_padding = false;
    let mut padded = unpadded.clone();
    padded.cbr_padding = true;
    let calm: Vec<_> = (0..10)
        .map(|i| source_frame(&unpadded, i, false, false).0)
        .collect();
    let pkts_unpadded = encode_frames(&unpadded, calm.clone());
    let pkts_padded = encode_frames(&padded, calm);
    assert_eq!(padding_obu_bytes(&pkts_unpadded), 0);
    let pad_bytes = padding_obu_bytes(&pkts_padded);
    assert!(pad_bytes > 0, "expected OBU_PADDING bytes");
    let useful_bits: u64 = pkts_padded
        .iter()
        .flat_map(|p| &p.stats)
        .map(|s| s.bits)
        .sum();
    let total_bits: u64 = pkts_padded.iter().map(|p| p.data.len() as u64 * 8).sum();
    assert!(total_bits > useful_bits + (pad_bytes as u64) * 8);
    assert_eq!(decode_packets(&pkts_padded).len(), 10);

    for rc in [
        RateControlMode::Crf { crf: 24 },
        RateControlMode::CappedCrf {
            crf: 20,
            max_bitrate_kbps: 100,
            buffer_ms: 500,
            initial_ms: 250,
        },
        RateControlMode::Vbr { bitrate_kbps: 100 },
        RateControlMode::Cbr {
            bitrate_kbps: 100,
            buffer_ms: 500,
            initial_ms: 250,
        },
    ] {
        let mut cfg = base_config(64, 64, BitDepth::Eight, rc);
        cfg.preset_overrides = [
            ("mini_gop_size", "1"),
            ("bitrate_mini_gop_size", "1"),
            ("lookahead_frames", "1"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec();

        let mut enc_a = Encoder::new(cfg.clone()).unwrap();
        let mut enc_b = Encoder::new(cfg.clone()).unwrap();
        assert_eq!(
            (enc_a.packet_delay().frames, enc_a.packet_delay().reorder),
            (0, 0)
        );

        let mut pkts_a = Vec::with_capacity(12);
        for i in 0..12 {
            let f = source_frame(&cfg, i, false, false).0;
            enc_a.send_frame(f.clone()).unwrap();
            pkts_a.push(enc_a.receive_packet().unwrap().unwrap());
            assert!(enc_a.receive_packet().unwrap().is_none());
            if i < 6 {
                enc_b.send_frame(f).unwrap();
            } else {
                enc_b
                    .send_frame(source_frame(&cfg, i, true, i == 7).0)
                    .unwrap();
            }
        }
        enc_a.flush().unwrap();
        assert!(enc_a.receive_packet().unwrap().is_none());
        enc_b.flush().unwrap();
        let mut pkts_b = Vec::with_capacity(12);
        while let Some(pkt) = enc_b.receive_packet().unwrap() {
            pkts_b.push(pkt);
        }
        assert_eq!(pkts_b.len(), 12);
        assert_eq!(
            &pkts_b[..6],
            &pkts_a[..6],
            "queued future frames leaked into low-delay prefix for {rc:?}"
        );
        assert_ne!(&pkts_b[6..], &pkts_a[6..]);
    }
}

struct FixedTestController(u16);

impl RateController for FixedTestController {
    fn frame_qp(&mut self, _info: &FramePlanInfo) -> u16 {
        self.0
    }

    fn update(&mut self, _stats: &FrameStats) {}
}

#[test]
fn fractional_fps_reconfigure_partial_gops_and_validation() {
    for fps in [(30_000, 1001), (60_000, 1001)] {
        for rc in [
            RateControlMode::Vbr { bitrate_kbps: 150 },
            RateControlMode::Cbr {
                bitrate_kbps: 150,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::CappedCrf {
                crf: 24,
                max_bitrate_kbps: 150,
                buffer_ms: 500,
                initial_ms: 250,
            },
        ] {
            let mut cfg = base_config(64, 64, BitDepth::Eight, rc);
            cfg.frame_rate = fps;
            let frames: Vec<_> = (0..8)
                .map(|i| source_frame(&cfg, i, false, false).0)
                .collect();
            let pkts = encode_frames(&cfg, frames);
            assert_ivf_roundtrip(&cfg, &pkts);
            assert_eq!(decode_packets(&pkts).len(), 8);
        }
    }

    for (rc_before, rc_after) in [
        (
            RateControlMode::Vbr { bitrate_kbps: 120 },
            RateControlMode::Vbr { bitrate_kbps: 200 },
        ),
        (
            RateControlMode::Cbr {
                bitrate_kbps: 120,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::Cbr {
                bitrate_kbps: 180,
                buffer_ms: 250,
                initial_ms: 125,
            },
        ),
        (
            RateControlMode::CappedCrf {
                crf: 24,
                max_bitrate_kbps: 120,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::CappedCrf {
                crf: 20,
                max_bitrate_kbps: 200,
                buffer_ms: 500,
                initial_ms: 250,
            },
        ),
    ] {
        let before = base_config(64, 64, BitDepth::Eight, rc_before);
        let after = base_config(96, 64, BitDepth::Eight, rc_after);
        let mut enc = Encoder::new(before.clone()).unwrap();
        let mut pkts = Vec::new();
        for i in 0..6 {
            enc.send_frame(source_frame(&before, i, false, false).0)
                .unwrap();
            while let Some(p) = enc.receive_packet().unwrap() {
                pkts.push(p);
            }
        }
        pkts.extend(enc.reconfigure(after.clone()).unwrap());
        assert_eq!(pkts.len(), 6);
        for i in 6..12 {
            enc.send_frame(source_frame(&after, i, i == 8, false).0)
                .unwrap();
            while let Some(p) = enc.receive_packet().unwrap() {
                pkts.push(p);
            }
        }
        enc.flush().unwrap();
        while let Some(p) = enc.receive_packet().unwrap() {
            pkts.push(p);
        }
        assert_eq!(pkts.len(), 12);
        let decoded = decode_packets(&pkts);
        assert_eq!(decoded.len(), 12);
        for (i, (disp, dims, _)) in decoded.iter().enumerate() {
            assert_eq!(*disp, i as u64);
            assert_eq!(*dims, if i < 6 { (64, 64) } else { (96, 64) });
        }
    }

    let custom_cfg = base_config(64, 64, BitDepth::Eight, RateControlMode::Crf { crf: 20 });
    let mut custom_enc =
        Encoder::with_rate_controller(custom_cfg.clone(), Box::new(FixedTestController(999)))
            .unwrap();
    for i in 0..4 {
        custom_enc
            .send_frame(source_frame(&custom_cfg, i, false, false).0)
            .unwrap();
    }
    let mut custom_pkts = custom_enc.reconfigure(custom_cfg.clone()).unwrap();
    custom_enc
        .send_frame(source_frame(&custom_cfg, 4, false, false).0)
        .unwrap();
    custom_enc.flush().unwrap();
    while let Some(p) = custom_enc.receive_packet().unwrap() {
        custom_pkts.push(p);
    }
    assert_eq!(custom_pkts.len(), 5);
    assert!(
        custom_pkts
            .iter()
            .flat_map(|p| &p.stats)
            .all(|s| s.qp == 255)
    );

    for len in [1usize, 2, 7, 9, 10, 17] {
        for rc in [
            RateControlMode::Crf { crf: 24 },
            RateControlMode::CappedCrf {
                crf: 24,
                max_bitrate_kbps: 120,
                buffer_ms: 500,
                initial_ms: 250,
            },
            RateControlMode::Vbr { bitrate_kbps: 120 },
            RateControlMode::Cbr {
                bitrate_kbps: 120,
                buffer_ms: 500,
                initial_ms: 250,
            },
        ] {
            let cfg = base_config(64, 64, BitDepth::Eight, rc);
            let mut cfg_3t = cfg.clone();
            cfg_3t.threads = ThreadCount::from(3);
            let frames: Vec<_> = (0..len as u64)
                .map(|i| source_frame(&cfg, i, false, false).0)
                .collect();
            let pkts_1t = encode_frames(&cfg, frames.clone());
            let pkts_3t = encode_frames(&cfg_3t, frames);
            assert_eq!(pkts_1t, pkts_3t, "len={len} rc={rc:?}");
            assert_eq!(pkts_1t.len(), len);
            let mut disp: Vec<_> = pkts_1t.iter().map(|p| p.display_index).collect();
            disp.sort_unstable();
            assert_eq!(disp, (0..len as u64).collect::<Vec<_>>());
            assert_eq!(decode_packets(&pkts_1t).len(), len);
        }
    }

    let mut bad = base_config(64, 64, BitDepth::Eight, RateControlMode::Crf { crf: 20 });
    bad.cbr_padding = true;
    assert!(matches!(bad.validate(), Err(Error::PaddingWithoutCbr)));
    bad.cbr_padding = false;
    bad.rate_control = RateControlMode::Crf { crf: 64 };
    assert!(matches!(bad.validate(), Err(Error::InvalidCrf { .. })));
    bad.rate_control = RateControlMode::ConstantQp { qp: 256 };
    assert!(matches!(bad.validate(), Err(Error::InvalidQp { .. })));
    bad.rate_control = RateControlMode::Vbr { bitrate_kbps: 0 };
    assert!(matches!(bad.validate(), Err(Error::InvalidBitrate { .. })));
    bad.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 100,
        buffer_ms: 500,
        initial_ms: 501,
    };
    assert!(matches!(
        bad.validate(),
        Err(Error::InvalidInitialBuffer { .. })
    ));
    bad.rate_control = RateControlMode::Crf { crf: 20 };
    bad.frame_rate = (0, 1);
    assert!(matches!(
        bad.validate(),
        Err(Error::InvalidFrameRate { .. })
    ));
}

fn screen_frame(cfg: &Config, index: u64, scroll_rows: bool) -> SourceFrame {
    let sizes = cfg.plane_sizes().unwrap();
    let t = index as usize;
    let mut planes = Vec::with_capacity(3);
    for (p_idx, size) in sizes.into_iter().enumerate() {
        let (width, height) = (size.width(), size.height());
        let mut samples = Vec::with_capacity(width * height);
        let box_x = if scroll_rows {
            (t * 5) % (width.saturating_sub(24).max(1))
        } else {
            8
        };
        let box_y = if scroll_rows {
            height / 4 + ((t * 3) % (height / 2).max(1))
        } else {
            height / 4
        };
        for at in 0..width * height {
            let (x, y) = (at % width, at / width);
            let val = if p_idx != 0 {
                let cx = if p_idx == 2 {
                    box_x.saturating_add(12).min(width.saturating_sub(24))
                } else {
                    box_x
                };
                let cy = if p_idx == 2 {
                    box_y.saturating_add(8).min(height.saturating_sub(24))
                } else {
                    box_y
                };
                if (x >= cx && x < cx + 28) && (y >= cy && y < cy + 24) {
                    if p_idx == 1 {
                        184 + ((x / 2 + y / 2) % 2) * 16
                    } else {
                        72 - ((x / 2 + y / 2) % 2) * 16
                    }
                } else {
                    128
                }
            } else if y < height / 6 {
                if (x / 16) % 2 == 0 { 40 } else { 210 }
            } else if (x >= box_x && x < box_x + 144) && (y >= box_y && y < box_y + 80) {
                let (tx, ty) = ((x - box_x) as u32, (y - box_y) as u32);
                let hash = ((tx.wrapping_mul(7919) ^ ty.wrapping_mul(104_729))
                    .wrapping_mul(2_654_435_761))
                    >> 26;
                20 + (hash as usize) * 3
            } else {
                235 - ((x / 32 + y / 32) % 2) * 15
            };
            samples.push(val as u16);
        }
        planes.push(samples);
    }
    SourceFrame::new(cfg, index, planes.try_into().unwrap()).unwrap()
}

fn textured_frame(cfg: &Config, pts: u64, shift: usize, scene: u32) -> SourceFrame {
    let sizes = cfg.plane_sizes().unwrap();
    let mut planes = Vec::with_capacity(3);
    for (p, size) in sizes.iter().enumerate() {
        let mut buf = vec![128u16; size.width() * size.height()];
        for y in 0..size.height() {
            for x in 0..size.width() {
                let u = (x + 1000 - shift) as u32;
                let v = y as u32;
                let noise =
                    ((u / 3 * 7 + v / 3 * 13).wrapping_mul(2_654_435_761 + 6 * scene)) >> 28;
                let grad = (u * u / (9 + 4 * scene) + v * 5) % 97;
                buf[y * size.width() + x] = (20 + (grad + noise) / (p as u32 + 1)) as u16;
            }
        }
        planes.push(buf);
    }
    SourceFrame::new(cfg, pts, planes.try_into().unwrap()).unwrap()
}

fn first_pass_bits(cfg: &Config, frames: &[SourceFrame]) -> Vec<u64> {
    let mut pass = FirstPass::new(cfg).unwrap();
    for frame in frames {
        pass.send_frame(frame.clone()).unwrap();
    }
    pass.finish().unwrap()
}

fn kbps_of(cfg: &Config, packets: &[Packet]) -> f64 {
    let total_bits = packets
        .iter()
        .map(|p| p.data.len() as f64 * 8.0)
        .sum::<f64>();
    let (num, den) = cfg.frame_rate;
    total_bits * f64::from(num) / (1000.0 * packets.len() as f64 * f64::from(den))
}

fn ordered_stats(packets: &[Packet]) -> Vec<FrameStats> {
    let mut stats: Vec<_> = packets
        .iter()
        .flat_map(|p| p.stats.iter().copied())
        .collect();
    stats.sort_unstable_by_key(|s| s.display_index);
    stats
}

#[test]
fn screen_opening_key_protects_budget_without_packet_exhaustion() {
    for content in [ContentClass::Screen, ContentClass::Auto] {
        let mut cfg = base_config(
            192,
            128,
            BitDepth::Eight,
            RateControlMode::Vbr { bitrate_kbps: 96 },
        );
        cfg.preset = Preset::new(8).unwrap();
        cfg.keyint = NonZeroU32::new(120).unwrap();
        cfg.content_class = content;
        cfg.frame_count_hint = Some(96);

        let frames: Vec<_> = (0..96).map(|i| screen_frame(&cfg, i, i >= 8)).collect();
        let fp = first_pass_bits(&cfg, &frames);
        let mut cfg_2p = cfg.clone();
        cfg_2p.first_pass = fp;

        for (pass_name, pass_cfg) in [("1p", cfg.clone()), ("2p", cfg_2p)] {
            let mut cfg_3t = pass_cfg.clone();
            cfg_3t.threads = ThreadCount::from(3);
            let pkts = encode_frames(&pass_cfg, frames.clone());
            assert_eq!(pkts, encode_frames(&cfg_3t, frames.clone()), "{pass_name}");
            assert_eq!(pkts.len(), 96);
            assert_eq!(decode_packets(&pkts).len(), 96);

            let kbps = kbps_of(&pass_cfg, &pkts);
            assert!(
                (80.0..=112.0).contains(&kbps),
                "{content:?} {pass_name}: achieved {kbps:.2} kb/s out of 96 kb/s"
            );
            let pkt8_bits: u64 = pkts[..8].iter().map(|p| p.data.len() as u64 * 8).sum();
            let total_budget = 96_000 * 96 / 30;
            assert!(
                pkt8_bits * 100 <= total_budget * 50,
                "{content:?} {pass_name}: packet-8 spend {pkt8_bits} / {total_budget}"
            );
            let stats = ordered_stats(&pkts);
            assert!(
                stats[0].qp > 1 && stats.iter().all(|s| s.qp < 255),
                "{content:?} {pass_name}: first_qp={}",
                stats[0].qp
            );
        }
    }
}

#[test]
fn unaffected_crf_fast_path_and_nonmonotone_qsearch_stability() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cfg_plain = base_config(64, 64, depth, RateControlMode::Crf { crf: 24 });
        cfg_plain.preset = Preset::new(8).unwrap();
        let frames: Vec<_> = (0..12)
            .map(|i| source_frame(&cfg_plain, i, i % 3 == 0, false).0)
            .collect();
        let mut cfg_hinted = cfg_plain.clone();
        cfg_hinted.frame_count_hint = Some(12);
        cfg_hinted.first_pass = vec![10_000; 12];
        assert_eq!(
            encode_frames(&cfg_plain, frames.clone()),
            encode_frames(&cfg_hinted, frames),
            "CRF fast path must ignore hint/first_pass for {depth:?}"
        );
    }

    let mut cfg = base_config(
        96,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 80 },
    );
    cfg.preset = Preset::new(8).unwrap();
    cfg.preset_overrides = vec![("max_tlayer_id".to_owned(), "2".to_owned())];
    cfg.frame_count_hint = Some(16);
    let frames: Vec<_> = (0..16)
        .map(|i| source_frame(&cfg, i, i % 4 == 0, false).0)
        .collect();
    let rates: Vec<_> = [80u32, 160, 320]
        .into_iter()
        .map(|kbps| {
            let mut c = cfg.clone();
            c.rate_control = RateControlMode::Vbr { bitrate_kbps: kbps };
            let pkts = encode_frames(&c, frames.clone());
            assert_eq!(decode_packets(&pkts).len(), 16);
            kbps_of(&c, &pkts)
        })
        .collect();
    assert!(
        rates[0] < rates[1] && rates[1] < rates[2],
        "expected monotone target response across [80, 160, 320]: {rates:?}"
    );
}

#[test]
fn scene_cut_isolation_and_long_lookahead_horizon() {
    let mut cfg = base_config(
        128,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 150 },
    );
    cfg.preset = Preset::new(8).unwrap();
    cfg.keyint = NonZeroU32::new(120).unwrap();
    cfg.frame_count_hint = Some(40);
    let frames: Vec<_> = (0..40)
        .map(|i| source_frame(&cfg, i, i >= 20, false).0)
        .collect();
    let mut cfg_3t = cfg.clone();
    cfg_3t.threads = ThreadCount::from(3);
    let pkts = encode_frames(&cfg, frames.clone());
    assert_eq!(pkts, encode_frames(&cfg_3t, frames.clone()));
    assert_eq!(decode_packets(&pkts).len(), 40);
    assert!(
        pkts[20].random_access,
        "scene cut at 20 should be a key frame"
    );
    let pre_cut_psnr: f64 = ordered_stats(&pkts)[..20]
        .iter()
        .map(|s| s.psnr_y)
        .sum::<f64>()
        / 20.0;
    assert!(
        pre_cut_psnr >= 30.0,
        "pre-cut PSNR collapsed: {pre_cut_psnr}"
    );

    let mut no_cut_cfg = cfg.clone();
    no_cut_cfg.scene_cut = false;
    let no_cut = encode_frames(&no_cut_cfg, frames);
    assert!(!no_cut[20].random_access);

    let mut long_cfg = base_config(
        128,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 96 },
    );
    long_cfg.keyint = NonZeroU32::new(120).unwrap();
    let long_frames: Vec<_> = (0..260u64)
        .map(|i| textured_frame(&long_cfg, i, 2 * i as usize, u32::from(i >= 130)))
        .collect();
    for hint in [None, Some(260)] {
        let mut c = long_cfg.clone();
        c.frame_count_hint = hint;
        let pkts = encode_frames(&c, long_frames.clone());
        assert_eq!(pkts.len(), 260);
        assert_eq!(decode_packets(&pkts).len(), 260);
        let kbps = kbps_of(&c, &pkts);
        assert!(
            (80.0..=112.0).contains(&kbps),
            "260f hint={hint:?} achieved {kbps:.2} kb/s"
        );
        let tail_min_qp = ordered_stats(&pkts)[240..]
            .iter()
            .map(|s| s.qp)
            .max()
            .unwrap();
        assert!(
            tail_min_qp < 245,
            "260f tail collapsed: max_qp={tail_min_qp}"
        );
    }
}

#[test]
fn first_pass_uniform_parity_and_mismatched_probe_fallback() {
    let mut cfg = base_config(
        64,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 150 },
    );
    cfg.preset = Preset::new(8).unwrap();
    cfg.keyint = NonZeroU32::new(16).unwrap();
    cfg.frame_count_hint = Some(24);

    let frames: Vec<_> = (0..24)
        .map(|i| source_frame(&cfg, i, i >= 12, false).0)
        .collect();
    let one_pass = encode_frames(&cfg, frames.clone());
    let keys_1p: Vec<_> = one_pass
        .iter()
        .filter(|p| p.random_access)
        .map(|p| p.display_index)
        .collect();

    let mut uniform_cfg = cfg.clone();
    uniform_cfg.first_pass = vec![10_000; 24];
    let uniform = encode_frames(&uniform_cfg, frames.clone());
    let keys_uniform: Vec<_> = uniform
        .iter()
        .filter(|p| p.random_access)
        .map(|p| p.display_index)
        .collect();
    assert_eq!(keys_uniform, keys_1p);

    let unforced_fp = first_pass_bits(&cfg, &frames);
    let mismatched_frames: Vec<_> = (0..24)
        .map(|i| source_frame(&cfg, i, i >= 12, i == 10).0)
        .collect();
    for (probe, input_frames) in [
        (vec![0; 24], &frames),
        (vec![5_000; 5], &frames),
        (unforced_fp, &mismatched_frames),
    ] {
        let mut c = cfg.clone();
        c.first_pass = probe;
        let mut c_3t = c.clone();
        c_3t.threads = ThreadCount::from(3);
        let pkts = encode_frames(&c, input_frames.clone());
        assert_eq!(pkts, encode_frames(&c_3t, input_frames.clone()));
        assert_eq!(decode_packets(&pkts).len(), 24);
        let kbps = kbps_of(&c, &pkts);
        assert!(
            (125.0..=175.0).contains(&kbps),
            "fallback achieved {kbps:.2} kb/s"
        );
    }
}

#[test]
fn still_to_motion_tail_recovery_and_partial_final_gop() {
    let mut cfg = base_config(
        128,
        96,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 96 },
    );
    cfg.preset = Preset::new(8).unwrap();
    cfg.keyint = NonZeroU32::new(120).unwrap();
    cfg.frame_count_hint = Some(96);

    let frames: Vec<_> = (0..96u64)
        .map(|i| {
            let shift = if i < 64 { 0 } else { 4 * (i - 64) as usize };
            textured_frame(&cfg, i, shift, 0)
        })
        .collect();
    let mut cfg_2p = cfg.clone();
    cfg_2p.first_pass = first_pass_bits(&cfg, &frames);

    for (label, c) in [("1p", cfg), ("2p", cfg_2p)] {
        let pkts = encode_frames(&c, frames.clone());
        assert_eq!(pkts.len(), 96);
        assert_eq!(decode_packets(&pkts).len(), 96);
        let stats = ordered_stats(&pkts);
        assert!(
            stats.iter().all(|s| s.qp < 255),
            "{label}: terminal q255 cliff: {:?}",
            stats
                .iter()
                .map(|s| (s.display_index, s.qp, s.bits, s.psnr_y as u32))
                .collect::<Vec<_>>()
        );
        let tail_min_psnr = stats[64..]
            .iter()
            .map(|s| s.psnr_y)
            .fold(f64::INFINITY, f64::min);
        assert!(
            tail_min_psnr >= 24.0,
            "{label}: tail min PSNR dropped to {tail_min_psnr}"
        );
    }

    let mut partial_cfg = base_config(
        64,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 150 },
    );
    partial_cfg.preset = Preset::new(8).unwrap();
    partial_cfg.keyint = NonZeroU32::new(10).unwrap();
    partial_cfg.frame_count_hint = Some(13);
    let partial_frames: Vec<_> = (0..13)
        .map(|i| source_frame(&partial_cfg, i, i >= 10, false).0)
        .collect();
    let pkts = encode_frames(&partial_cfg, partial_frames);
    assert_eq!(pkts.len(), 13);
    assert_eq!(decode_packets(&pkts).len(), 13);
    let tail = ordered_stats(&pkts);
    assert!(
        tail[12].qp < 240 && tail[12].psnr_y >= 25.0,
        "{:?}",
        tail[12]
    );
}

#[test]
fn hier_inter_kalman_vbr_cold_start_cut_and_multi_rate_stability() {
    let mut base = base_config(
        128,
        96,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 150 },
    );
    base.preset = Preset::new(7).unwrap();
    base.keyint = NonZeroU32::new(120).unwrap();
    base.frame_count_hint = Some(48);

    let frames: Vec<_> = (0..48u64)
        .map(|i| textured_frame(&base, i, 2 * i as usize, u32::from(i >= 24)))
        .collect();

    let mut rates = Vec::new();
    for kbps in [150u32, 250, 400] {
        let mut cfg = base.clone();
        cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: kbps };
        let pkts = encode_frames(&cfg, frames.clone());
        assert_eq!(pkts.len(), 48);
        assert_eq!(decode_packets(&pkts).len(), 48);
        if kbps == 250 {
            let mut cfg_3t = cfg.clone();
            cfg_3t.threads = ThreadCount::from(3);
            assert_eq!(pkts, encode_frames(&cfg_3t, frames.clone()));
        }
        let achieved = kbps_of(&cfg, &pkts);
        let stats = ordered_stats(&pkts);
        let min_psnr = stats.iter().map(|s| s.psnr_y).fold(f64::INFINITY, f64::min);
        let early_max_qp = stats[..8].iter().map(|s| s.qp).max().unwrap();
        let cut_qp = stats[24].qp;
        assert!(
            (f64::from(kbps) * 0.78..=f64::from(kbps) * 1.22).contains(&achieved),
            "target {kbps} kb/s drifted to {achieved:.2} kb/s"
        );
        assert!(
            early_max_qp < 245 && cut_qp < 245 && min_psnr >= 24.0,
            "target {kbps} kb/s cold-start/cut instability: early_max_qp={early_max_qp}, cut_qp={cut_qp}, min_psnr={min_psnr:.2}"
        );
        rates.push(achieved);
    }
    assert!(
        rates[0] < rates[1] && rates[1] < rates[2],
        "expected monotone rates across [150, 250, 400]: {rates:?}"
    );
}

#[test]
fn two_pass_confidence_blend_damps_skew_and_preserves_one_pass_parity() {
    let mut cfg = base_config(
        96,
        64,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 180 },
    );
    cfg.preset = Preset::new(8).unwrap();
    cfg.keyint = NonZeroU32::new(120).unwrap();
    cfg.frame_count_hint = Some(24);

    let frames: Vec<_> = (0..24u64)
        .map(|i| {
            let shift = if i < 10 { 0 } else { (i - 10) as usize * 5 };
            textured_frame(&cfg, i, shift, 0)
        })
        .collect();

    let one_pass = encode_frames(&cfg, frames.clone());
    for flat_bits in [0u64, 9_000] {
        let mut flat_cfg = cfg.clone();
        flat_cfg.first_pass = vec![flat_bits; 24];
        assert_eq!(
            encode_frames(&flat_cfg, frames.clone()),
            one_pass,
            "flat first_pass ({flat_bits}) should match 1-pass packets"
        );
    }

    let mut skewed = vec![1_000u64; 24];
    skewed[0] = 60_000;
    skewed[12] = 0;
    skewed[23] = 40_000;
    for (label, probe) in [
        ("real_2p", first_pass_bits(&cfg, &frames)),
        ("skewed", skewed),
    ] {
        let mut pass_cfg = cfg.clone();
        pass_cfg.first_pass = probe;
        let pkts = encode_frames(&pass_cfg, frames.clone());
        assert_eq!(pkts.len(), 24);
        assert_eq!(decode_packets(&pkts).len(), 24);
        if label == "skewed" {
            let mut pass_3t = pass_cfg.clone();
            pass_3t.threads = ThreadCount::from(3);
            assert_eq!(pkts, encode_frames(&pass_3t, frames.clone()));
        }
        let achieved = kbps_of(&pass_cfg, &pkts);
        let stats = ordered_stats(&pkts);
        let min_psnr = stats.iter().map(|s| s.psnr_y).fold(f64::INFINITY, f64::min);
        assert!(
            (135.0..=225.0).contains(&achieved),
            "{label}: target 180 kb/s drifted to {achieved:.2} kb/s"
        );
        assert!(
            stats.iter().all(|s| s.qp < 255) && min_psnr >= 24.0,
            "{label}: starved frames under blend: min_psnr={min_psnr:.2}"
        );
    }
}

fn scrolling_screen_frame(cfg: &Config, index: u64) -> SourceFrame {
    let sizes = cfg.plane_sizes().unwrap();
    let (w, h) = (sizes[0].width(), sizes[0].height());
    let scroll = if index < 17 {
        0
    } else {
        (index as usize - 16) * 6
    };
    let mut y_plane = vec![235u16; w * h];
    for y in 0..h {
        let vy = if y < 16 { y } else { y + scroll };
        let row_band = vy / 10;
        let row_phase = vy % 10;
        for x in 0..w {
            let luma = if y < 16 {
                if (x / 12 + y / 4) % 3 == 0 { 40 } else { 220 }
            } else if x < 24 {
                if (x / 4 + row_band) % 2 == 0 { 52 } else { 208 }
            } else if (2..8).contains(&row_phase) {
                let cell = ((x / 3) as u32).wrapping_mul(0x9E37_79B1)
                    ^ (row_band as u32).wrapping_mul(0x85EB_CA77);
                if (cell >> ((x % 3) + row_phase)).is_multiple_of(4) {
                    28
                } else if row_band % 2 == 0 {
                    240
                } else {
                    224
                }
            } else if row_band % 2 == 0 {
                240
            } else {
                224
            };
            y_plane[y * w + x] = luma;
        }
    }
    let u_plane = vec![128u16; sizes[1].width() * sizes[1].height()];
    let v_plane = vec![128u16; sizes[2].width() * sizes[2].height()];
    SourceFrame::new(cfg, index, [y_plane, u_plane, v_plane]).unwrap()
}

#[test]
fn finite_gop_scrolling_screen_vbr_tracks_targets_without_ending_overshoot() {
    let mut base = base_config(
        320,
        192,
        BitDepth::Eight,
        RateControlMode::Vbr { bitrate_kbps: 130 },
    );
    base.preset = Preset::new(10).unwrap();
    base.content_class = ContentClass::Screen;
    base.keyint = NonZeroU32::new(120).unwrap();
    base.frame_count_hint = Some(96);

    let frames: Vec<_> = (0..96u64)
        .map(|i| scrolling_screen_frame(&base, i))
        .collect();
    let probe = first_pass_bits(&base, &frames);

    for two_pass in [false, true] {
        let mut prev_rate = 0.0f64;
        let mut prev_psnr = 0.0f64;
        for kbps in [55u32, 75, 95] {
            let mut cfg = base.clone();
            cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: kbps };
            if two_pass {
                cfg.first_pass = probe.clone();
            }
            let pkts = encode_frames(&cfg, frames.clone());
            assert_eq!(pkts.len(), 96);
            assert_eq!(decode_packets(&pkts).len(), 96);
            if kbps == 75 {
                let mut cfg_4t = cfg.clone();
                cfg_4t.threads = ThreadCount::from(4);
                assert_eq!(pkts, encode_frames(&cfg_4t, frames.clone()));
            }
            let achieved = kbps_of(&cfg, &pkts);
            let err_pct = ((achieved - f64::from(kbps)) / f64::from(kbps)).abs() * 100.0;
            assert!(
                err_pct <= 2.5,
                "two_pass={two_pass} target={kbps} achieved={achieved:.2} err={err_pct:.2}%"
            );
            let stats = ordered_stats(&pkts);
            let mean_psnr = stats.iter().map(|s| s.psnr_y.min(60.0)).sum::<f64>() / 96.0;
            assert!(
                stats.iter().all(|s| s.qp < 255),
                "two_pass={two_pass} target={kbps}: hit q255 saturation"
            );
            assert!(
                achieved > prev_rate && mean_psnr + 0.5 >= prev_psnr,
                "two_pass={two_pass} target={kbps}: rate {achieved:.2} vs {prev_rate:.2}, psnr {mean_psnr:.2} vs {prev_psnr:.2}"
            );
            prev_rate = achieved;
            prev_psnr = mean_psnr;
        }
    }
}
