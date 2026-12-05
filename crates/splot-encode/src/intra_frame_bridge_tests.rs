// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end `Config::bridge_frames` (`OBU_BRIDGE_FRAME`) tests:
//! chained `> 2x` reference down-scaling over `> 256`px frames, forced uniform
//! tiles, `splot decode` == encoder recon, thread determinism (`1 == 2 == 8`),
//! 8-bit/10-bit and 4:2:0/4:4:4 coverage, and AVM differential oracle parity.

use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameReferenceStateView, FrameSize, parse_frame_header_core,
};
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_parallel::ThreadCount;
use splot_recon::{BitDepth, PixelFormat};

use crate::config::{Config, RateControlMode, TileLayout, scale_dimensions};
use crate::encoder::{Encoder, FrameCoder};
use crate::frame::SourceFrame;
use crate::gop::{GopPlanner, GopStep};
use crate::intra_frame::IntraFrameCoder;
use crate::preset::Preset;
use crate::test_support::{
    assert_same_samples, avm_decode_variable_sizes, avm_decoder, decode, raw_bytes,
};

fn moving_frames(config: &Config, count: usize) -> Vec<SourceFrame> {
    let sizes = config.plane_sizes().unwrap();
    let max_val = (1u32 << config.bit_depth.bits()) - 1;
    let shift = config.bit_depth.bits() - 8;
    (0..count)
        .map(|f| {
            let mut planes: [Vec<u16>; 3] = Default::default();
            for (p, (out, &size)) in planes.iter_mut().zip(&sizes).enumerate() {
                let (w, h) = (size.width(), size.height());
                let mut data = Vec::with_capacity(w * h);
                for y in 0..h {
                    for x in 0..w {
                        let sx = x.wrapping_add(f * 3) as u32;
                        let sy = y.wrapping_add(f * 2) as u32;
                        let wave =
                            ((sx * 7 + sy * 11 + (sx ^ sy) * 3 + (p as u32) * 37) % 220) + 16;
                        data.push(((wave << shift).min(max_val)) as u16);
                    }
                }
                *out = data;
            }
            SourceFrame::new(config, f as u64, planes).unwrap()
        })
        .collect()
}

fn encode_units(config: &Config, frames: Vec<SourceFrame>) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::new(config.clone()).unwrap();
    let mut units = Vec::new();
    for frame in frames {
        encoder.send_frame(frame).unwrap();
        while let Some(pkt) = encoder.receive_packet().unwrap() {
            units.push(pkt.data);
        }
    }
    encoder.flush().unwrap();
    while let Some(pkt) = encoder.receive_packet().unwrap() {
        units.push(pkt.data);
    }
    units
}

struct EncodedBridgeRun {
    units: Vec<Vec<u8>>,
    recons: Vec<Vec<u8>>,
    dims: Vec<(u32, u32)>,
}

fn encode_ippp_with_bridge_recon(
    config: &Config,
    frames: &[SourceFrame],
    qp: u16,
) -> EncodedBridgeRun {
    let [normal, screen] = config.validated_presets(|_, _| {}).unwrap();
    let mut coder =
        IntraFrameCoder::from_presets(config, &normal, normal.screen_detect.then_some(&screen), 0)
            .unwrap();
    let mut planner = GopPlanner::new(config.keyint, 1);
    let mut units = Vec::new();
    let mut recons = Vec::new();
    let mut dims = Vec::new();
    for (idx, frame) in frames.iter().enumerate() {
        let steps = planner.plan(1).unwrap();
        let &[GopStep::Code(mut plan)] = steps.as_slice() else {
            panic!("expected single IPPP code step");
        };
        let (width, height) = config
            .scheduled_dimensions(idx as u64)
            .unwrap_or((config.width, config.height));
        let resized;
        let coded_source = if (width, height) != (config.width, config.height) {
            resized = frame.resized_to(width, height, config).unwrap();
            &resized
        } else {
            frame
        };
        let mut tu = coder
            .emit_bridges(&mut plan, FrameSize::new(width, height), 0)
            .unwrap();
        let mut coded = coder
            .encode_wave(&[(coded_source, plan, qp)])
            .unwrap()
            .pop()
            .unwrap();
        coder.commit(&mut coded).unwrap();
        tu.extend_from_slice(&coded.temporal_unit);
        let [plane_y, plane_u, plane_v] = &coded.recon;
        let recon_bytes = raw_bytes(
            [plane_y.as_slice(), plane_u.as_slice(), plane_v.as_slice()]
                .into_iter()
                .filter(|p| !p.is_empty()),
            config.bit_depth,
        );
        units.push(tu);
        recons.push(recon_bytes);
        dims.push((width, height));
    }
    EncodedBridgeRun {
        units,
        recons,
        dims,
    }
}

/// Parses every `OBU_BRIDGE_FRAME` and coded frame in an Annex B stream and
/// returns `(bridge_sizes, coded_sizes)`.
fn parse_stream_headers(annexb: &[u8]) -> (Vec<FrameSize>, Vec<FrameSize>) {
    let parsed = parse_annex_b_obus_partial(annexb);
    assert!(parsed.error.is_none(), "parse error: {:?}", parsed.error);
    let mut seq = None;
    let mut valid = [false; 8];
    let mut hints = [0u32; 8];
    let mut lsbs = [0u32; 8];
    let mut widths = [0u32; 8];
    let mut heights = [0u32; 8];
    let mut base_q = [0u32; 8];
    let mut deltas = [[0i32; 2]; 8];
    let mut shown = [true; 8];
    let mut hidden = [false; 8];
    let mut counters = [0u32; 8];
    let mut is_inter = [false; 8];
    let mut next_counter = 0u32;
    let mut bridges = Vec::new();
    let mut coded = Vec::new();

    for obu in parsed.obus {
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                seq = Some(parse_sequence_header(&mut reader).unwrap());
            }
            ObuType::ClosedLoopKey | ObuType::RegularTileGroup | ObuType::BridgeFrame => {
                let active_sequence = seq.as_ref().expect("sequence header before frame");
                let refs = FrameReferenceStateView::from_slots_with_base_q_idx(
                    &valid, &hints, &widths, &heights, &base_q,
                )
                .with_quantizer_delta_state(&deltas)
                .with_single_layer_order_hint_state(&lsbs, &hidden, &shown)
                .with_primary_reference_state(&counters, &is_inter);
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                if obu.header.obu_type != ObuType::BridgeFrame {
                    assert!(
                        reader.read_flag().unwrap(),
                        "single tile group carries is_first_tile_group = 1"
                    );
                }
                let core = parse_frame_header_core(
                    &mut reader,
                    &FrameHeaderParseInput {
                        obu_type: obu.header.obu_type,
                        obu_mlayer_id: EmbeddedLayerId::BASE,
                        obu_tlayer_id: TemporalLayerId::BASE,
                        first_picture_in_tu: true,
                        active_sequence: Some(active_sequence),
                        mfh_record: None,
                        reference_state: refs,
                    },
                )
                .unwrap();
                let size = core.frame_size.expect("parsed frame_size");
                if obu.header.obu_type == ObuType::BridgeFrame {
                    assert!(core.is_bridge);
                    assert_eq!(core.immediate_output_frame, Some(false));
                    assert!(
                        core.tile_info
                            .as_ref()
                            .and_then(|t| t.tile_params.as_ref())
                            .is_some_and(|p| p.uniform_spacing)
                    );
                    bridges.push(size);
                } else {
                    coded.push(size);
                }
                if obu.header.obu_type == ObuType::ClosedLoopKey {
                    valid = [false; 8];
                }
                let refresh = core.refresh_frame_flags.unwrap_or(1);
                let oh = core.display_order_hint().unwrap_or(0);
                let qp = core.quantization_params.unwrap();
                let is_clk = obu.header.obu_type == ObuType::ClosedLoopKey;
                let mut first = true;
                for slot in 0..8 {
                    if (refresh >> slot) & 1 != 0 {
                        valid[slot] = !is_clk || first;
                        first = false;
                        hints[slot] = oh;
                        lsbs[slot] = oh & 0xFF;
                        widths[slot] = size.width;
                        heights[slot] = size.height;
                        base_q[slot] = qp.base_q_idx;
                        deltas[slot] = [qp.delta_q_u_ac, qp.delta_q_v_ac];
                        shown[slot] = core.immediate_output_frame == Some(true);
                        hidden[slot] = core.implicit_output_frame == Some(true);
                        counters[slot] = next_counter;
                        is_inter[slot] = !is_clk;
                    }
                }
                next_counter += 1;
            }
            _ => {}
        }
    }
    (bridges, coded)
}

fn all_filters_bridge_config(
    width: u32,
    height: u32,
    bit_depth: BitDepth,
    chroma: PixelFormat,
    schedule: Vec<u8>,
) -> Config {
    let mut config = Config::new(width, height);
    config.bit_depth = bit_depth;
    config.chroma = chroma;
    config.preset = Preset::new(6).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp: 100 };
    config.resize_schedule = schedule;
    config.bridge_frames = true;
    config.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("loop_filter_search".to_owned(), "1".to_owned()),
        ("cdef_strengths".to_owned(), "2".to_owned()),
        ("ccso_candidates".to_owned(), "1".to_owned()),
        ("gdf_candidates".to_owned(), "1".to_owned()),
        ("lr_unit_sizes".to_owned(), "1".to_owned()),
        ("wiener_ns".to_owned(), "1".to_owned()),
        ("wiener_ns_chroma".to_owned(), "1".to_owned()),
        ("mv_prediction".to_owned(), "true".to_owned()),
        ("compound_candidates".to_owned(), "2".to_owned()),
        ("warp".to_owned(), "1".to_owned()),
    ];
    config
}

#[test]
fn bridge_frames_step_down_over_2x_and_match_splot_decode_with_all_filters() {
    let schedule = vec![8, 20, 24, 16, 8];
    let config = all_filters_bridge_config(
        320,
        200,
        BitDepth::Eight,
        PixelFormat::Yuv420,
        schedule.clone(),
    );
    let frames = moving_frames(&config, 5);
    let EncodedBridgeRun {
        units,
        recons,
        dims,
    } = encode_ippp_with_bridge_recon(&config, &frames, 100);
    let annexb: Vec<u8> = units.concat();

    let (bridges, coded) = parse_stream_headers(&annexb);
    assert_eq!(
        bridges,
        vec![
            FrameSize::new(160, 100),
            FrameSize::new(128, 80),
            FrameSize::new(107, 67),
        ]
    );
    assert_eq!(coded.len(), 5);
    for (i, (&size, &d)) in coded.iter().zip(&schedule).enumerate() {
        let (ew, eh) = scale_dimensions(320, 200, d);
        assert_eq!((size.width, size.height), (ew, eh), "frame {i} size");
        assert_eq!(dims[i], (ew, eh));
    }

    let expected: Vec<u8> = recons.concat();
    let decoded = decode(&annexb);
    assert_same_samples(
        &decoded,
        &expected,
        "bridge 8,20,24,16,8 320x200 8-bit 4:2:0 all-filters",
    );
}

#[test]
fn bridge_frames_10bit_and_444_over_256px_match_splot_decode() {
    for (bit_depth, chroma, label) in [
        (BitDepth::Ten, PixelFormat::Yuv420, "10-bit 4:2:0"),
        (BitDepth::Eight, PixelFormat::Yuv444, "8-bit 4:4:4"),
        (BitDepth::Ten, PixelFormat::Yuv444, "10-bit 4:4:4"),
    ] {
        let schedule = vec![8, 24, 32, 8];
        let mut config = all_filters_bridge_config(272, 144, bit_depth, chroma, schedule);
        config.preset = Preset::new(8).unwrap();
        let frames = moving_frames(&config, 4);
        let EncodedBridgeRun { units, recons, .. } =
            encode_ippp_with_bridge_recon(&config, &frames, 110);
        let annexb: Vec<u8> = units.concat();
        let (bridges, coded) = parse_stream_headers(&annexb);
        assert!(!bridges.is_empty(), "{label} must emit bridge frames");
        assert_eq!(coded.len(), 4);
        let expected: Vec<u8> = recons.concat();
        let decoded = decode(&annexb);
        assert_same_samples(&decoded, &expected, label);
    }
}

#[test]
fn bridge_frames_is_byte_identical_across_1_2_and_8_threads_and_mini_gop() {
    let mut base = Config::new(320, 200);
    base.preset = Preset::new(6).unwrap();
    base.rate_control = RateControlMode::ConstantQp { qp: 100 };
    base.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    base.resize_schedule = vec![8, 20, 24, 16, 8];
    base.bridge_frames = true;

    let mut outputs = Vec::new();
    for threads in [1usize, 2, 8] {
        let mut cfg = base.clone();
        cfg.threads = ThreadCount::from(threads);
        let frames = moving_frames(&cfg, 6);
        let annexb: Vec<u8> = encode_units(&cfg, frames).concat();
        outputs.push(annexb);
    }
    assert_eq!(
        outputs[0], outputs[1],
        "1 vs 2 threads must be byte-identical"
    );
    assert_eq!(
        outputs[0], outputs[2],
        "1 vs 8 threads must be byte-identical"
    );
    let parsed = parse_annex_b_obus_partial(&outputs[0]);
    assert!(parsed.error.is_none());
    let bridge_count = parsed
        .obus
        .iter()
        .filter(|obu| obu.header.obu_type == ObuType::BridgeFrame)
        .count();
    assert!(bridge_count > 0, "mini-GOP stream must emit bridge frames");
    let decoded = decode(&outputs[0]);
    assert!(!decoded.is_empty());
}

#[test]
fn bridge_frames_preserves_deferred_pending_sef_and_uses_unwritten_anchor_slot() {
    let mut deferred = Config::new(160, 128);
    deferred.preset = Preset::new(8).unwrap();
    deferred.rate_control = RateControlMode::ConstantQp { qp: 100 };
    deferred.resize_schedule = vec![8, 16, 8];
    deferred.bridge_frames = true;
    deferred.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "2".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "2".to_owned()),
        ("max_tlayer_id".to_owned(), "1".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
    ];
    let frames = moving_frames(&deferred, 4);
    let annexb: Vec<u8> = encode_units(&deferred, frames).concat();
    let decoded = decode(&annexb);
    let frame_bytes = |w: usize, h: usize| w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
    let expected_len =
        frame_bytes(160, 128) + frame_bytes(80, 64) + frame_bytes(160, 128) + frame_bytes(160, 128);
    assert_eq!(decoded.len(), expected_len);

    let mut two_slot_lt = Config::new(160, 128);
    two_slot_lt.preset = Preset::new(8).unwrap();
    two_slot_lt.rate_control = RateControlMode::ConstantQp { qp: 100 };
    two_slot_lt.resize_schedule = vec![8, 16, 32];
    two_slot_lt.bridge_frames = true;
    two_slot_lt.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "2".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "2".to_owned()),
        ("max_tlayer_id".to_owned(), "0".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
        ("num_ref_frames".to_owned(), "2".to_owned()),
        ("long_term_id_bits".to_owned(), "1".to_owned()),
    ];
    let frames2 = moving_frames(&two_slot_lt, 3);
    let annexb2: Vec<u8> = encode_units(&two_slot_lt, frames2).concat();
    let decoded2 = decode(&annexb2);
    let expected_len2 = frame_bytes(160, 128) + frame_bytes(80, 64) + frame_bytes(40, 32);
    assert_eq!(decoded2.len(), expected_len2);

    let mut both_protected = two_slot_lt.clone();
    both_protected.resize_schedule = vec![8, 32, 8];
    let frames3 = moving_frames(&both_protected, 3);
    let annexb3: Vec<u8> = encode_units(&both_protected, frames3).concat();
    let decoded3 = decode(&annexb3);
    let expected_len3 = frame_bytes(160, 128) + frame_bytes(40, 32) + frame_bytes(160, 128);
    assert_eq!(decoded3.len(), expected_len3);

    let mut tl_cfg = deferred;
    tl_cfg.resize_schedule = vec![8, 24, 8];
    let tl_frames = moving_frames(&tl_cfg, 4);
    let tl_units = encode_units(&tl_cfg, tl_frames);
    let tl_annexb: Vec<u8> = tl_units.concat();
    let (tl_bridges, _) = parse_stream_headers(&tl_annexb);
    assert!(!tl_bridges.is_empty());
    let mut tl0_sub = Vec::new();
    for unit in &tl_units {
        let parsed = parse_annex_b_obus_partial(unit);
        assert!(parsed.error.is_none());
        let kept: Vec<_> = parsed
            .obus
            .iter()
            .filter(|obu| obu.header.temporal_layer_id.get() == 0)
            .collect();
        let has_frame = kept.iter().any(|obu| {
            let t = obu.header.obu_type;
            t.is_tile_group() || t.is_tip_frame() || t.is_sef()
        });
        let has_bridge = kept
            .iter()
            .any(|obu| obu.header.obu_type == ObuType::BridgeFrame);
        assert!(
            !has_bridge || has_frame,
            "TL0 sub-bitstream must not keep a bridge in a TU without an output frame"
        );
        if has_frame {
            let mut w = splot_core::write::BitWriter::new();
            for obu in kept {
                splot_core::write::write_annexb_obu(&mut w, &obu.header, obu.payload).unwrap();
            }
            tl0_sub.extend_from_slice(&w.into_bytes());
        }
    }
    assert!(!decode(&tl_annexb).is_empty());
    let tl0_decoded = decode(&tl0_sub);
    assert_eq!(tl0_decoded.len(), 3 * frame_bytes(160, 128));
}

#[test]
#[ignore = "requires SPLOT_AVM_DECODER"]
fn bridge_frames_matches_avm_decoder_bit_for_bit() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let cases = [
        (
            "a09-bridge-320x200-8bit-420",
            320,
            200,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            vec![8, 20, 24, 16, 8],
        ),
        (
            "a09-bridge-320x200-10bit-444",
            320,
            200,
            BitDepth::Ten,
            PixelFormat::Yuv444,
            vec![8, 32, 16, 8],
        ),
    ];
    for (name, w, h, bit_depth, chroma, schedule) in cases {
        let count = schedule.len();
        let config = all_filters_bridge_config(w, h, bit_depth, chroma, schedule);
        let frames = moving_frames(&config, count);
        let EncodedBridgeRun {
            units,
            recons,
            dims,
        } = encode_ippp_with_bridge_recon(&config, &frames, 100);
        let annexb: Vec<u8> = units.concat();
        let (bridges, _) = parse_stream_headers(&annexb);
        assert!(!bridges.is_empty(), "{name} must emit bridge frames");
        let splot_raw = decode(&annexb);
        let avm_frames =
            avm_decode_variable_sizes(&avmdec, &units, (w, h), &dims, chroma, bit_depth, name);
        let avm_raw: Vec<u8> = avm_frames.iter().flatten().copied().collect();
        let recon_raw: Vec<u8> = recons.iter().flatten().copied().collect();
        assert_same_samples(&splot_raw, &recon_raw, &format!("{name} recon vs splot"));
        assert_same_samples(&avm_raw, &recon_raw, &format!("{name} recon vs avmdec"));
    }

    let mut gop_cfg = Config::new(320, 200);
    gop_cfg.preset = Preset::new(6).unwrap();
    gop_cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    gop_cfg.resize_schedule = vec![8, 20, 24, 16, 8];
    gop_cfg.bridge_frames = true;
    let gop_frames = moving_frames(&gop_cfg, 6);
    let gop_units = encode_units(&gop_cfg, gop_frames);
    let gop_annexb: Vec<u8> = gop_units.concat();
    let gop_splot = decode(&gop_annexb);
    let gop_dims: Vec<(u32, u32)> = (0..6u64)
        .map(|i| gop_cfg.scheduled_dimensions(i).unwrap())
        .collect();
    let gop_avm: Vec<u8> = avm_decode_variable_sizes(
        &avmdec,
        &gop_units,
        (320, 200),
        &gop_dims,
        PixelFormat::Yuv420,
        BitDepth::Eight,
        "a09-bridge-minigop-8bit-420",
    )
    .into_iter()
    .flatten()
    .collect();
    assert_same_samples(&gop_avm, &gop_splot, "a09-bridge-minigop splot vs avmdec");
}

#[test]
fn bridge_frames_count_against_level_frame_header_rate() {
    let mut cfg = Config::new(64, 64);
    cfg.frame_rate = (100, 1);
    cfg.level = Some(splot_core::headers::sequence::LevelIdx::from_bits(0));
    cfg.resize_schedule = vec![8, 16];
    cfg.bridge_frames = false;
    assert!(Encoder::new(cfg.clone()).is_ok());

    cfg.bridge_frames = true;
    let err = Encoder::new(cfg.clone()).unwrap_err();
    assert!(
        matches!(
            err,
            crate::Error::LevelExceeded {
                limit: "NumFrameHeadersPerSec",
                value: 200,
                max: 150,
                ..
            }
        ),
        "unexpected error: {err:?}"
    );

    let mut rounded = cfg.clone();
    rounded.resize_schedule = vec![9, 18];
    let err_rounded = Encoder::new(rounded).unwrap_err();
    assert!(
        matches!(
            err_rounded,
            crate::Error::LevelExceeded {
                limit: "NumFrameHeadersPerSec",
                value: 300,
                max: 150,
                ..
            }
        ),
        "unexpected error: {err_rounded:?}"
    );

    let mut key_only = cfg;
    key_only.keyint = core::num::NonZeroU32::new(1).unwrap();
    assert!(Encoder::new(key_only).is_ok());
}
