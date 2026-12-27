// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests for mid-stream sequence changes (`Encoder::reconfigure`).

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::parse_frame_header_prefix;
use splot_core::headers::sequence::{MAX_SEQ_NUM, parse_sequence_header};
use splot_core::hls::parse_multi_frame_header;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};
use splot_parallel::ThreadCount;
use splot_recon::{BitDepth, PixelFormat};

use super::*;
use crate::preset::Preset;
use crate::test_support::{
    FrameLayout, assert_same_samples, avm_decode_segments, decode, recon_bytes,
    required_avm_decoder,
};

fn segment_config(
    width: u32,
    height: u32,
    chroma: PixelFormat,
    bit_depth: BitDepth,
    multi_frame_header: bool,
    threads: usize,
) -> Config {
    let mut cfg = Config::new(width, height);
    cfg.chroma = chroma;
    cfg.bit_depth = bit_depth;
    cfg.preset = Preset::new(10).unwrap();
    cfg.preset_overrides = vec![
        ("loop_filter_search".to_owned(), "1".to_owned()),
        ("mini_gop_size".to_owned(), "4".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "4".to_owned()),
        ("lookahead_frames".to_owned(), "4".to_owned()),
    ];
    cfg.rate_control = RateControlMode::Crf { crf: 32 };
    cfg.keyint = NonZeroU32::new(16).unwrap();
    cfg.multi_frame_header = multi_frame_header;
    cfg.threads = ThreadCount::from(threads);
    cfg
}

fn synthetic_frame(cfg: &Config, pts: u64) -> SourceFrame {
    let max = cfg.bit_depth.max_sample() as f64;
    let sizes = cfg.plane_sizes().unwrap();
    let shift = pts as f64 * 2.5;
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width() as f64, size.height() as f64);
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (x as f64, y as f64)))
            .map(|(x, y)| {
                let u = (x + shift) / w;
                let v = (y + shift * 0.5) / h;
                let wave = 0.5
                    + 0.25 * (u * core::f64::consts::TAU + plane as f64).sin()
                    + 0.15 * (v * (1.5 * core::f64::consts::TAU) + pts as f64 * 0.2).cos();
                (wave.clamp(0.05, 0.95) * max).round() as u16
            })
            .collect()
    });
    SourceFrame::new(cfg, pts, planes).unwrap()
}

struct RecordingCoder {
    coder: IntraFrameCoder,
    bit_depth: BitDepth,
    recons: Arc<Mutex<BTreeMap<u64, Vec<u8>>>>,
}

impl FrameCoder for RecordingCoder {
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        let coded = self.coder.encode_wave(wave)?;
        for ((_, plan, _), frame) in wave.iter().zip(&coded) {
            if plan.mlayer == EmbeddedLayerId::BASE {
                self.recons
                    .lock()
                    .unwrap()
                    .insert(plan.display_index, recon_bytes(frame, self.bit_depth));
            }
        }
        Ok(coded)
    }

    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        self.coder.commit(frame)
    }

    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        self.coder
            .show_existing_frame(slot, order_hint, flags, display_index)
    }

    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        self.coder.start_wave(first)
    }

    fn start_sequence(&mut self, first: GrainInput<'_>) -> Result<()> {
        self.coder.start_sequence(first)
    }

    fn set_steady_frames(&mut self, frames: Vec<u64>) {
        self.coder.set_steady_frames(frames);
    }

    fn set_block_importance(&mut self, importance: tpl::BlockImportance) {
        self.coder.set_block_importance(importance);
    }

    fn wants_global_motion(&self) -> bool {
        self.coder.wants_global_motion()
    }

    fn set_global_motion(&mut self, models: crate::global_motion::GlobalModels) {
        self.coder.set_global_motion(models);
    }

    fn set_open_loop_motion(&mut self, motion: crate::lookahead::OpenLoopMotion) {
        self.coder.set_open_loop_motion(motion);
    }

    fn pool(&self) -> Option<splot_parallel::WorkerPool> {
        self.coder.pool()
    }
}

/// Encodes one standalone segment with `seq_header_id`, returning its packets
/// and its per-frame raw reconstruction bytes in display order.
fn encode_single_segment_with_recon(
    cfg: &Config,
    seq_header_id: u8,
    pts_start: u64,
    count: u64,
) -> (Vec<Packet>, Vec<Vec<u8>>) {
    let [normal, _] = cfg.validated_presets(|_, _| {}).unwrap();
    let pool = crate::intra_frame::worker_pool(cfg, None).unwrap();
    let coder =
        IntraFrameCoder::from_preset(cfg, &normal, pool, seq_header_id, crate::simd_backend())
            .unwrap();
    let recons = Arc::new(Mutex::new(BTreeMap::new()));
    let recording = RecordingCoder {
        coder,
        bit_depth: cfg.bit_depth,
        recons: Arc::clone(&recons),
    };
    let mut enc = Encoder::with_coder(cfg.clone(), Box::new(recording)).unwrap();
    let mut packets = Vec::new();
    for i in 0..count {
        enc.send_frame(synthetic_frame(cfg, pts_start + i)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        packets.push(pkt);
    }
    let frames = recons.lock().unwrap().values().cloned().collect();
    (packets, frames)
}

/// Encodes a sequence of `(Config, frame_count)` segments through a single
/// [`Encoder`] using [`Encoder::reconfigure`].
fn encode_segments(segments: &[(Config, u64)]) -> (Vec<Packet>, Vec<u64>) {
    let mut enc = Encoder::new(segments[0].0.clone()).unwrap();
    let stats_pts = Arc::new(Mutex::new(Vec::new()));
    let sink_pts = Arc::clone(&stats_pts);
    enc.set_stats_sink(Box::new(move |stats| {
        sink_pts.lock().unwrap().push(stats.pts);
    }));
    let mut packets = Vec::new();
    let mut pts = 0u64;
    for (idx, (cfg, count)) in segments.iter().enumerate() {
        if idx > 0 {
            packets.extend(enc.reconfigure(cfg.clone()).unwrap());
        }
        for _ in 0..*count {
            enc.send_frame(synthetic_frame(cfg, pts)).unwrap();
            pts += 1;
            while let Some(pkt) = enc.receive_packet().unwrap() {
                packets.push(pkt);
            }
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        packets.push(pkt);
    }
    let recorded = stats_pts.lock().unwrap().clone();
    (packets, recorded)
}

#[test]
fn reconfigure_rejects_invalid_states_and_keeps_encoder_usable() {
    let cfg = segment_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, false, 1);

    let mut enc = Encoder::new(cfg.clone()).unwrap();
    let cfg2 = segment_config(96, 64, PixelFormat::Yuv420, BitDepth::Eight, false, 1);
    let empty = enc.reconfigure(cfg2.clone()).unwrap();
    assert!(empty.is_empty());
    assert_eq!((enc.config().width, enc.config().height), (96, 64));

    let bad = Config::new(0, 64);
    assert!(matches!(
        enc.reconfigure(bad),
        Err(Error::InvalidDimensions { width: 0, .. })
    ));
    let mut still_cfg = cfg.clone();
    still_cfg.single_picture = true;
    assert!(matches!(
        enc.reconfigure(still_cfg.clone()),
        Err(Error::SinglePictureWith { .. })
    ));

    enc.send_frame(synthetic_frame(&cfg2, 0)).unwrap();
    enc.flush().unwrap();
    assert!(matches!(
        enc.reconfigure(cfg.clone()),
        Err(Error::ReconfigureAfterFlush)
    ));
    let mut bytes = Vec::new();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        bytes.extend_from_slice(&pkt.data);
    }
    let parsed = parse_annex_b_obus_partial(&bytes);
    let seq_obu = parsed
        .obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .unwrap();
    let seq =
        parse_sequence_header(&mut BitReader::new(seq_obu.payload, ByteOffset::new(0))).unwrap();
    assert_eq!(seq.general.seq_header_id.get(), 0);
    assert_eq!(
        (
            seq.general.max_frame_width.get(),
            seq.general.max_frame_height.get()
        ),
        (96, 64)
    );

    let mut still_enc = Encoder::new(still_cfg).unwrap();
    assert!(matches!(
        still_enc.reconfigure(cfg.clone()),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut cancel_enc = Encoder::new(cfg.clone()).unwrap();
    let token = cancel_enc.cancel_token();
    cancel_enc.send_frame(synthetic_frame(&cfg, 0)).unwrap();
    let flushed = cancel_enc.reconfigure(cfg2).unwrap();
    assert_eq!(flushed.len(), 1);
    token.cancel();
    assert!(matches!(
        cancel_enc.reconfigure(cfg.clone()),
        Err(Error::Cancelled)
    ));

    let mut failed_enc = Encoder::new(cfg.clone()).unwrap();
    failed_enc.state = State::Failed;
    assert!(matches!(failed_enc.reconfigure(cfg), Err(Error::Failed)));
}

#[test]
fn reconfigure_dimension_change_decodes_exact_and_is_thread_deterministic() {
    let make_segments = |threads| {
        vec![
            (
                segment_config(
                    352,
                    288,
                    PixelFormat::Yuv420,
                    BitDepth::Eight,
                    false,
                    threads,
                ),
                4,
            ),
            (
                segment_config(
                    176,
                    144,
                    PixelFormat::Yuv420,
                    BitDepth::Eight,
                    false,
                    threads,
                ),
                4,
            ),
            (
                segment_config(
                    352,
                    288,
                    PixelFormat::Yuv420,
                    BitDepth::Eight,
                    false,
                    threads,
                ),
                4,
            ),
        ]
    };

    let segs_1 = make_segments(1);
    let (packets_1, stats_pts) = encode_segments(&segs_1);
    assert_eq!(packets_1.len(), 12);
    let pts: Vec<u64> = packets_1.iter().map(|p| p.pts).collect();
    assert_eq!(pts, (0..12).collect::<Vec<_>>());
    let frame_indices: Vec<u64> = packets_1
        .iter()
        .flat_map(|p| p.stats.iter().map(|s| s.frame_index))
        .collect();
    assert_eq!(frame_indices, (0..12).collect::<Vec<_>>());
    assert_eq!(stats_pts.len(), 12);

    let mut expected_recon = Vec::new();
    let mut pkt_offset = 0usize;
    for (seg_idx, (cfg, count)) in segs_1.iter().enumerate() {
        let (standalone_pkts, recons) =
            encode_single_segment_with_recon(cfg, seg_idx as u8, pkt_offset as u64, *count);
        for (multi, single) in packets_1[pkt_offset..pkt_offset + *count as usize]
            .iter()
            .zip(&standalone_pkts)
        {
            assert_eq!(multi.data, single.data, "segment {seg_idx} OBU mismatch");
        }
        assert!(
            standalone_pkts
                .iter()
                .any(|p| p.frame_type != FrameType::Key),
            "segment {seg_idx} must code inter frames"
        );
        for frame_recon in recons {
            expected_recon.extend_from_slice(&frame_recon);
        }
        pkt_offset += *count as usize;
    }

    let annexb_1: Vec<u8> = packets_1.iter().flat_map(|p| p.data.clone()).collect();
    let parsed = parse_annex_b_obus_partial(&annexb_1);
    assert!(parsed.error.is_none());

    let mut seq_ids = Vec::new();
    let mut active_seq_id = None;
    let mut inter_seen = [false; 3];
    for obu in &parsed.obus {
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                let seq =
                    parse_sequence_header(&mut BitReader::new(obu.payload, ByteOffset::new(0)))
                        .unwrap();
                let id = seq.general.seq_header_id.get();
                seq_ids.push((
                    id,
                    seq.general.max_frame_width.get(),
                    seq.general.max_frame_height.get(),
                ));
                active_seq_id = Some(id);
            }
            ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                assert_eq!(reader.read_bit().unwrap(), 1);
                let prefix =
                    parse_frame_header_prefix(&mut reader, obu.header.obu_type, Some(true))
                        .unwrap();
                let expected = active_seq_id.unwrap();
                assert_eq!(
                    prefix.seq_header_id_in_frame_header,
                    Some(u32::from(expected))
                );
                if obu.header.obu_type == ObuType::RegularTileGroup {
                    inter_seen[usize::from(expected)] = true;
                }
            }
            _ => {}
        }
    }
    assert_eq!(seq_ids, vec![(0, 352, 288), (1, 176, 144), (2, 352, 288)]);
    assert_eq!(inter_seen, [true, true, true]);

    let decoded = decode(&annexb_1);
    assert_same_samples(&decoded, &expected_recon, "reconfigure dimension change");

    for threads in [2, 8] {
        let (packets_t, _) = encode_segments(&make_segments(threads));
        let annexb_t: Vec<u8> = packets_t.iter().flat_map(|p| p.data.clone()).collect();
        assert_eq!(
            annexb_t, annexb_1,
            "thread count {threads} differed from 1 thread"
        );
    }
}

#[test]
fn reconfigure_bit_depth_chroma_and_mfh_change_decodes_exact() {
    let format_segments = vec![
        (
            segment_config(96, 64, PixelFormat::Yuv420, BitDepth::Eight, false, 1),
            3,
        ),
        (
            segment_config(64, 64, PixelFormat::Yuv444, BitDepth::Ten, false, 1),
            3,
        ),
        (
            segment_config(80, 64, PixelFormat::Yuv422, BitDepth::Eight, false, 1),
            3,
        ),
    ];
    let (packets, _) = encode_segments(&format_segments);
    let mut expected_recon = Vec::new();
    let mut pts = 0u64;
    for (seg_idx, (cfg, count)) in format_segments.iter().enumerate() {
        let (_, recons) = encode_single_segment_with_recon(cfg, seg_idx as u8, pts, *count);
        for frame in recons {
            expected_recon.extend_from_slice(&frame);
        }
        pts += *count;
    }
    let annexb: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    let decoded = decode(&annexb);
    assert_same_samples(&decoded, &expected_recon, "bit-depth and chroma change");

    let mfh_segments = vec![
        (
            segment_config(96, 64, PixelFormat::Yuv420, BitDepth::Eight, true, 1),
            3,
        ),
        (
            segment_config(64, 48, PixelFormat::Yuv420, BitDepth::Eight, true, 1),
            3,
        ),
    ];
    let (mfh_packets, _) = encode_segments(&mfh_segments);
    let mut mfh_recon = Vec::new();
    let mut mfh_pts = 0u64;
    for (seg_idx, (cfg, count)) in mfh_segments.iter().enumerate() {
        let (_, recons) = encode_single_segment_with_recon(cfg, seg_idx as u8, mfh_pts, *count);
        for frame in recons {
            mfh_recon.extend_from_slice(&frame);
        }
        mfh_pts += *count;
    }
    let mfh_annexb: Vec<u8> = mfh_packets.iter().flat_map(|p| p.data.clone()).collect();
    let parsed = parse_annex_b_obus_partial(&mfh_annexb);
    assert!(parsed.error.is_none());
    let mut mfh_seq_ids = Vec::new();
    for obu in &parsed.obus {
        match obu.header.obu_type {
            ObuType::MultiFrameHeader => {
                let mfh =
                    parse_multi_frame_header(&mut BitReader::new(obu.payload, ByteOffset::new(0)))
                        .unwrap();
                assert_eq!(mfh.mfh_id(), 1);
                mfh_seq_ids.push(mfh.mfh_seq_header_id);
            }
            ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                assert_eq!(reader.read_bit().unwrap(), 1);
                let prefix =
                    parse_frame_header_prefix(&mut reader, obu.header.obu_type, Some(true))
                        .unwrap();
                assert_eq!(prefix.cur_mfh_id.get(), 1);
                assert_eq!(prefix.seq_header_id_in_frame_header, None);
            }
            _ => {}
        }
    }
    assert_eq!(mfh_seq_ids, vec![0, 1]);
    let mfh_decoded = decode(&mfh_annexb);
    assert_same_samples(&mfh_decoded, &mfh_recon, "MFH sequence change");
}

#[test]
fn reconfigure_seq_header_id_wraps_modulo_max_seq_num() {
    let mut cfg = Config::new(32, 32);
    cfg.preset = Preset::new(10).unwrap();
    cfg.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("lookahead_frames".to_owned(), "1".to_owned()),
    ];
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    let segments: Vec<(Config, u64)> = (0..=MAX_SEQ_NUM).map(|_| (cfg.clone(), 1)).collect();
    let (packets, _) = encode_segments(&segments);
    assert_eq!(packets.len(), (MAX_SEQ_NUM + 1) as usize);
    let annexb: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    let parsed = parse_annex_b_obus_partial(&annexb);
    assert!(parsed.error.is_none());
    let ids: Vec<u8> = parsed
        .obus
        .iter()
        .filter(|o| o.header.obu_type == ObuType::SequenceHeader)
        .map(|o| {
            parse_sequence_header(&mut BitReader::new(o.payload, ByteOffset::new(0)))
                .unwrap()
                .general
                .seq_header_id
                .get()
        })
        .collect();
    let expected: Vec<u8> = (0..=MAX_SEQ_NUM).map(|i| (i % MAX_SEQ_NUM) as u8).collect();
    assert_eq!(ids, expected);
    let decoded = decode(&annexb);
    assert_eq!(decoded.len(), (MAX_SEQ_NUM + 1) as usize * 32 * 32 * 3 / 2);
}

#[test]
fn reconfigure_preserves_custom_rate_controller_and_decision_trace() {
    struct FixedQp(u16);
    impl RateController for FixedQp {
        fn frame_qp(&mut self, _info: &FramePlanInfo) -> u16 {
            self.0
        }
        fn update(&mut self, _stats: &FrameStats) {}
    }

    let cfg1 = segment_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, false, 1);
    let mut cfg2 = segment_config(48, 48, PixelFormat::Yuv420, BitDepth::Eight, false, 1);
    cfg2.rate_control = RateControlMode::ConstantQp { qp: 40 };

    let mut enc = Encoder::with_rate_controller(cfg1.clone(), Box::new(FixedQp(137))).unwrap();
    enc.start_decision_trace(DecisionTraceRequest::new(0..4, usize::MAX, usize::MAX));
    let mut packets = Vec::new();
    for pts in 0..2 {
        enc.send_frame(synthetic_frame(&cfg1, pts)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt);
        }
    }
    packets.extend(enc.reconfigure(cfg2.clone()).unwrap());
    for pts in 2..4 {
        enc.send_frame(synthetic_frame(&cfg2, pts)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        packets.push(pkt);
    }

    let stats: Vec<&FrameStats> = packets.iter().flat_map(|p| p.stats.iter()).collect();
    assert_eq!(stats.len(), 4);
    assert!(stats.iter().all(|s| s.qp == 137));
    let frame_indices: Vec<u64> = stats.iter().map(|s| s.frame_index).collect();
    assert_eq!(frame_indices, vec![0, 1, 2, 3]);

    let trace = enc.take_decision_trace().unwrap();
    assert_eq!(trace.status, crate::trace::DecisionTraceStatus::Complete);
    let traced_displays: Vec<u64> = trace
        .events
        .iter()
        .filter_map(|e| match e {
            crate::trace::DecisionEvent::Frame(attempt) => Some(attempt.plan.display_index),
            _ => None,
        })
        .collect();
    assert_eq!(traced_displays, vec![0, 1, 2, 3]);
}

#[test]
fn reconfigure_resets_buffer_removal_timing_per_sequence() {
    let make_dm_cfg = |w, h| {
        let mut cfg = Config::new(w, h);
        cfg.preset = Preset::new(10).unwrap();
        cfg.preset_overrides = vec![
            ("mini_gop_size".to_owned(), "1".to_owned()),
            ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
            ("lookahead_frames".to_owned(), "1".to_owned()),
        ];
        cfg.level = None;
        cfg.content.timing_info = true;
        cfg.decoder_model = true;
        cfg.rate_control = RateControlMode::Cbr {
            bitrate_kbps: 200,
            buffer_ms: 500,
            initial_ms: 250,
        };
        cfg
    };

    let cfg1 = make_dm_cfg(64, 64);
    let cfg2 = make_dm_cfg(48, 48);
    let (packets, _) = encode_segments(&[(cfg1, 3), (cfg2, 3)]);
    let annexb: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    let parsed = parse_annex_b_obus_partial(&annexb);
    assert!(parsed.error.is_none());
    let br_times: Vec<u32> = parsed
        .obus
        .iter()
        .filter(|o| o.header.obu_type == ObuType::BufferRemovalTiming)
        .map(|o| {
            let mut reader = BitReader::new(o.payload, ByteOffset::new(0));
            match splot_core::headers::buffer_removal_timing::parse_buffer_removal_timing(
                &mut reader,
            )
            .unwrap()
            {
                splot_core::headers::BufferRemovalTiming::ExtendedLayer { br_time } => br_time,
                other => panic!("unexpected buffer removal timing: {other:?}"),
            }
        })
        .collect();
    assert_eq!(br_times, vec![0, 1, 2, 0, 1, 2]);
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER=<avm>/build/avmdec"]
fn avm_decodes_sequence_change_segments() {
    let avmdec = required_avm_decoder();

    let cases: [(&str, Vec<(Config, u64)>); 3] = [
        (
            "seq_change_dims",
            vec![
                (
                    segment_config(352, 288, PixelFormat::Yuv420, BitDepth::Eight, false, 1),
                    4,
                ),
                (
                    segment_config(176, 144, PixelFormat::Yuv420, BitDepth::Eight, false, 1),
                    4,
                ),
                (
                    segment_config(352, 288, PixelFormat::Yuv420, BitDepth::Eight, false, 1),
                    4,
                ),
            ],
        ),
        (
            "seq_change_format",
            vec![
                (
                    segment_config(96, 64, PixelFormat::Yuv420, BitDepth::Eight, false, 1),
                    3,
                ),
                (
                    segment_config(64, 64, PixelFormat::Yuv444, BitDepth::Ten, false, 1),
                    3,
                ),
            ],
        ),
        (
            "seq_change_mfh",
            vec![
                (
                    segment_config(96, 64, PixelFormat::Yuv420, BitDepth::Eight, true, 1),
                    3,
                ),
                (
                    segment_config(64, 48, PixelFormat::Yuv420, BitDepth::Eight, true, 1),
                    3,
                ),
            ],
        ),
    ];

    for (name, segments) in cases {
        let (packets, _) = encode_segments(&segments);
        let units: Vec<Vec<u8>> = packets.iter().map(|p| p.data.clone()).collect();
        let mut layouts = Vec::new();
        let mut expected_frames = Vec::new();
        let mut pts = 0u64;
        for (seg_idx, (cfg, count)) in segments.iter().enumerate() {
            let (_, recons) = encode_single_segment_with_recon(cfg, seg_idx as u8, pts, *count);
            for frame in recons {
                layouts.push(FrameLayout {
                    width: cfg.width,
                    height: cfg.height,
                    chroma: cfg.chroma,
                    bit_depth: cfg.bit_depth,
                });
                expected_frames.push(frame);
            }
            pts += *count;
        }
        let avm_frames = avm_decode_segments(&avmdec, &units, &layouts, name);
        assert_eq!(
            avm_frames.len(),
            expected_frames.len(),
            "{name}: frame count"
        );
        for (idx, (got, want)) in avm_frames.iter().zip(&expected_frames).enumerate() {
            assert_same_samples(got, want, &format!("{name} frame {idx}"));
        }
        let annexb: Vec<u8> = units.into_iter().flatten().collect();
        let splot_decoded = decode(&annexb);
        let want_all: Vec<u8> = expected_frames.into_iter().flatten().collect();
        assert_same_samples(&splot_decoded, &want_all, &format!("{name} splot-decode"));
    }
}

/// A frame of the content `scene`: one of four natural textures (`m` to `p`)
/// or screen text (`s`) that pans, a title on black (`t`), or black.
fn content_frame(cfg: &Config, scene: char, pts: u64) -> SourceFrame {
    let (width, height) = (cfg.width as usize, cfg.height as usize);
    let title = |x: usize, y: usize| (x / 8, y / 8) == (4, 4);
    let text = |x: usize, y: usize| 20 + 210 * u16::from((x * 7 + y * 3) % 11 < 3);
    let luma = (0..width * height).map(|i| {
        let (x, y) = (i % width, i / width);
        let pan = x + 2 * pts as usize;
        match scene {
            'm'..='p' => {
                let step = scene as usize - 'a' as usize;
                60 + ((pan * 37 + y * 91 + pan * y * step) % 97) as u16
            }
            's' => text(pan, y),
            't' if title(x, y) => text(x, y),
            _ => 16,
        }
    });
    let chroma = || vec![128; width * height / 4];
    SourceFrame::new(cfg, pts, [luma.collect(), chroma(), chroma()]).unwrap()
}

/// The first display index and the `seq_header_id` of a coded video sequence,
/// and `enable_fsc`, which only the screen row has.
type Sequence = (u64, u8, bool);

fn sequences(packets: &[Packet]) -> Vec<Sequence> {
    let mut found: Vec<Sequence> = Vec::new();
    for packet in packets {
        let parsed = parse_annex_b_obus_partial(&packet.data);
        let headers = parsed.obus.iter();
        for obu in headers.filter(|obu| obu.header.obu_type == ObuType::SequenceHeader) {
            let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
            let seq = parse_sequence_header(&mut reader).unwrap();
            let id = seq.general.seq_header_id.get();
            if found.last().is_none_or(|&(_, last, _)| last != id) {
                let fsc = seq.transform_quant_entropy.enable_fsc;
                found.push((packet.display_index, id, fsc));
            }
        }
    }
    found
}

/// Each closed-loop key frame selects the preset row of its content, and a
/// change of the row starts a coded video sequence. A frame that shows too
/// little, black or a title, leaves the choice to the frames after it and then to
/// the sequence before it.
#[test]
fn a_key_frame_with_other_content_starts_a_sequence() {
    let crf = RateControlMode::Crf { crf: 40 };
    let vbr = RateControlMode::Vbr { bitrate_kbps: 200 };
    let cbr = RateControlMode::Cbr {
        bitrate_kbps: 200,
        buffer_ms: 1000,
        initial_ms: 500,
    };
    let cases: [(&str, &[Sequence]); 6] = [
        ("b17 s12", &[(0, 0, false), (17, 1, true)]),
        ("b3 s12", &[(0, 0, true)]),
        ("t20 n12", &[(0, 0, false)]),
        (
            "n17 s17 n12",
            &[(0, 0, false), (17, 1, true), (34, 2, false)],
        ),
        ("s17 b17 s9", &[(0, 0, true)]),
        ("s17 t17 n9", &[(0, 0, true), (34, 1, false)]),
    ];
    for (script, expected) in cases {
        let scenes: String = script
            .split(' ')
            .flat_map(|part| {
                let (scene, count) = part.split_at(1);
                core::iter::repeat_n(scene, count.parse().unwrap())
            })
            .collect();
        for (preset, rate_control) in [(10, crf), (10, vbr), (10, cbr), (8, crf)] {
            let mut cfg = Config::new(64, 64);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.preset_overrides = vec![("bitrate_mini_gop_size".to_owned(), "8".to_owned())];
            cfg.rate_control = rate_control;
            let stream = |cfg: &Config, chunk: usize| {
                let mut encoder = Encoder::new(cfg.clone()).unwrap();
                let mut packets = Vec::new();
                for (pts, scene) in scenes.chars().enumerate() {
                    encoder
                        .send_frame(content_frame(cfg, scene, pts as u64))
                        .unwrap();
                    while (pts + 1).is_multiple_of(chunk)
                        && let Some(packet) = encoder.receive_packet().unwrap()
                    {
                        packets.push(packet);
                    }
                }
                encoder.flush().unwrap();
                while let Some(packet) = encoder.receive_packet().unwrap() {
                    packets.push(packet);
                }
                packets
            };
            let context = format!("{script} preset {preset} {rate_control:?}");
            let packets = stream(&cfg, 1);
            assert_eq!(sequences(&packets), expected, "{context}");
            let annexb: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
            assert_eq!(decode(&annexb).len(), scenes.len() * 64 * 64 * 3 / 2);
            assert!(stream(&cfg, 100) == packets, "{context}: bulk input");
            for (threads, sections) in [(4, 1), (3, 4)] {
                cfg.threads = ThreadCount::from(threads);
                cfg.sections = NonZeroU32::new(sections).unwrap();
                assert!(stream(&cfg, 1) == packets, "{context}: {threads} threads");
            }
        }
    }
}

/// Frames after a scene cut do not depend on the scene before it, also when the
/// cut is too near a key frame to be one.
#[test]
fn a_scene_does_not_depend_on_the_one_before() {
    for (preset, warp) in [(8, "0"), (10, "0"), (10, "2")] {
        let stream = |before: char| {
            let mut cfg = Config::new(64, 64);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
            cfg.preset_overrides = vec![("warp".to_owned(), warp.to_owned())];
            let mut encoder = Encoder::new(cfg.clone()).unwrap();
            for pts in 0..40 {
                let scene = match pts {
                    ..17 => 'm',
                    17..23 => before,
                    _ => 'p',
                };
                encoder.send_frame(content_frame(&cfg, scene, pts)).unwrap();
            }
            encoder.flush().unwrap();
            let mut packets = Vec::new();
            while let Some(packet) = encoder.receive_packet().unwrap() {
                packets.push(packet);
            }
            packets
        };
        let [first, second] = ['n', 'o'].map(stream);
        let keys = first.iter().filter(|p| p.frame_type == FrameType::Key);
        assert!(keys.map(|packet| packet.pts).eq([0, 17]));
        let after = |packets: &[Packet]| -> Vec<Vec<u8>> {
            let packets = packets.iter().filter(|packet| packet.pts >= 23);
            packets.map(|packet| packet.data.clone()).collect()
        };
        assert_eq!(after(&first).len(), 17);
        assert!(after(&first) == after(&second), "preset {preset}");
    }
}

/// A key frame with other content that waits in the queue takes its
/// `seq_header_id` before the sequence of `reconfigure`.
#[test]
fn reconfigure_follows_a_queued_change_of_the_content() {
    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(10).unwrap();
    let mut encoder = Encoder::new(cfg.clone()).unwrap();
    let send = |encoder: &mut Encoder, frames: core::ops::Range<u64>| {
        for pts in frames {
            let scene = if pts < 17 { 'n' } else { 's' };
            encoder.send_frame(content_frame(&cfg, scene, pts)).unwrap();
        }
    };
    send(&mut encoder, 0..24);
    let mut packets = encoder.reconfigure(encoder.config().clone()).unwrap();
    send(&mut encoder, 24..36);
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        packets.push(packet);
    }
    assert_eq!(
        sequences(&packets),
        [(0, 0, false), (17, 1, true), (24, 2, true)]
    );
}

/// [`Config::content_class`] fixes the preset row of the stream.
/// [`Config::min_keyint`] and [`Config::scene_cut`] hold back the key frames of
/// scene cuts, also those that change the row.
#[test]
fn the_options_fix_the_row_and_hold_back_key_frames() {
    let auto = |at| vec![(0, 0, false), (at, 1, true)];
    let natural = vec![(0, 0, false)];
    let cases = [
        (ContentClass::Auto, None, true, vec![0, 20, 24], auto(24)),
        (
            ContentClass::Auto,
            Some(5),
            true,
            vec![0, 20],
            natural.clone(),
        ),
        (ContentClass::Auto, Some(4), true, vec![0, 20, 24], auto(24)),
        (ContentClass::Auto, Some(24), true, vec![0, 24], auto(24)),
        (ContentClass::Auto, None, false, vec![0, 32], auto(32)),
        (
            ContentClass::Screen,
            None,
            true,
            vec![0, 20],
            vec![(0, 0, true)],
        ),
        (ContentClass::Natural, None, false, vec![0, 32], natural),
    ];
    for (content_class, min_keyint, scene_cut, keys, expected) in cases {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(10).unwrap();
        cfg.keyint = NonZeroU32::new(32).unwrap();
        cfg.content_class = content_class;
        cfg.min_keyint = min_keyint.and_then(NonZeroU32::new);
        cfg.scene_cut = scene_cut;
        let mut encoder = Encoder::new(cfg.clone()).unwrap();
        for pts in 0..40 {
            let scene = match pts {
                ..20 => 'n',
                20..24 => 'm',
                _ => 's',
            };
            encoder.send_frame(content_frame(&cfg, scene, pts)).unwrap();
        }
        encoder.flush().unwrap();
        let packets: Vec<Packet> =
            core::iter::from_fn(|| encoder.receive_packet().unwrap()).collect();
        let context = format!("{content_class:?} {min_keyint:?} {scene_cut}");
        let key = packets.iter().filter(|p| p.frame_type == FrameType::Key);
        assert!(key.map(|p| p.pts).eq(keys), "{context}");
        assert_eq!(sequences(&packets), expected, "{context}");
    }
}
