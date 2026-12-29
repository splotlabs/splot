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
    BitDepth, Config, Crf, Encoder, Error, FramePlanInfo, FrameStats, Packet, Preset,
    RateControlMode, RateController, SourceFrame, ThreadCount, TileLayout, max_qindex,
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
