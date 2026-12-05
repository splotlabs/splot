// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end per-frame resize (`Config::resize_schedule`) and scaled-reference tests:
//! header override verification, encoder recon == `splot decode`, thread determinism,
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

/// Rich moving test pattern so inter prediction, motion search, and all loop filters engage.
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

/// Encodes `frames` through `Encoder` and collects the Annex B temporal units.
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

struct EncodedRun {
    units: Vec<Vec<u8>>,
    recons: Vec<Vec<u8>>,
    dims: Vec<(u32, u32)>,
}

/// Encodes `frames` with `IntraFrameCoder` directly in IPPP coding order so we capture
/// exact per-frame encoder reconstructions alongside the Annex B units.
fn encode_ippp_with_recon(config: &Config, frames: &[SourceFrame], qp: u16) -> EncodedRun {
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
        let [GopStep::Code(plan)] = steps.as_slice() else {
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
        let mut coded = coder
            .encode_wave(&[(coded_source, *plan, qp)])
            .unwrap()
            .pop()
            .unwrap();
        coder.commit(&mut coded).unwrap();
        let [plane_y, plane_u, plane_v] = &coded.recon;
        let recon_bytes = raw_bytes(
            [plane_y.as_slice(), plane_u.as_slice(), plane_v.as_slice()]
                .into_iter()
                .filter(|p| !p.is_empty()),
            config.bit_depth,
        );
        units.push(coded.temporal_unit);
        recons.push(recon_bytes);
        dims.push((width, height));
    }
    EncodedRun {
        units,
        recons,
        dims,
    }
}

/// Parses every frame header in an IPPP Annex B stream and returns `(override_flag, frame_size)`.
fn parsed_frame_sizes(annexb: &[u8]) -> Vec<(bool, FrameSize)> {
    let parsed = parse_annex_b_obus_partial(annexb);
    assert!(parsed.error.is_none(), "parse error: {:?}", parsed.error);
    let mut seq = None;
    let mut valid = [false; 8];
    let mut hints = [0u32; 8];
    let mut widths = [0u32; 8];
    let mut heights = [0u32; 8];
    let mut base_q = [0u32; 8];
    let mut shown = [true; 8];
    let mut hidden = [false; 8];
    let mut counters = [0u32; 8];
    let mut next_counter = 0u32;
    let mut out = Vec::new();
    for obu in parsed.obus {
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                seq = Some(parse_sequence_header(&mut reader).unwrap());
            }
            ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                let active_sequence = seq.as_ref().expect("sequence header before frame");
                let refs = FrameReferenceStateView::from_slots_with_base_q_idx(
                    &valid, &hints, &widths, &heights, &base_q,
                )
                .with_single_layer_order_hint_state(&hints, &hidden, &shown)
                .with_primary_reference_state(&counters, &hidden);
                let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
                assert!(
                    reader.read_flag().unwrap(),
                    "single tile group carries frame_header_present_flag = 1"
                );
                let input = FrameHeaderParseInput {
                    obu_type: obu.header.obu_type,
                    obu_mlayer_id: EmbeddedLayerId::BASE,
                    obu_tlayer_id: TemporalLayerId::BASE,
                    first_picture_in_tu: true,
                    active_sequence: Some(active_sequence),
                    mfh_record: None,
                    reference_state: refs,
                };
                let core = parse_frame_header_core(&mut reader, &input).unwrap();
                let size = core.frame_size.expect("parsed frame_size");
                let flag = core.frame_size_override_flag.expect("override flag");
                out.push((flag, size));
                if obu.header.obu_type == ObuType::ClosedLoopKey {
                    valid = [false; 8];
                }
                let refresh = core.refresh_frame_flags.unwrap_or(1);
                let oh = core.display_order_hint().unwrap_or(0);
                let q = core.quantization_params.map_or(0, |qp| qp.base_q_idx);
                for slot in 0..8 {
                    if (refresh >> slot) & 1 != 0 {
                        valid[slot] = true;
                        hints[slot] = oh;
                        widths[slot] = size.width;
                        heights[slot] = size.height;
                        base_q[slot] = q;
                        shown[slot] = true;
                        hidden[slot] = false;
                        counters[slot] = next_counter;
                    }
                }
                next_counter += 1;
            }
            _ => {}
        }
    }
    out
}

/// Builds a config with all in-loop filters (deblock, CDEF, CCSO, GDF, LR) enabled.
fn all_filters_config(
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
fn resize_schedule_down_and_up_matches_splot_decode_with_all_filters() {
    let schedule = vec![8, 12, 16, 12, 8];
    let config = all_filters_config(
        160,
        144,
        BitDepth::Eight,
        PixelFormat::Yuv420,
        schedule.clone(),
    );
    let frames = moving_frames(&config, 5);
    let EncodedRun {
        units,
        recons,
        dims,
    } = encode_ippp_with_recon(&config, &frames, 100);
    let annexb: Vec<u8> = units.concat();

    let parsed = parsed_frame_sizes(&annexb);
    assert_eq!(parsed.len(), 5);
    for (i, ((flag, size), &d)) in parsed.iter().zip(&schedule).enumerate() {
        let (ew, eh) = scale_dimensions(160, 144, d);
        assert_eq!((size.width, size.height), (ew, eh), "frame {i} size");
        assert_eq!(*flag, d != 8, "frame {i} override flag");
        assert_eq!(dims[i], (ew, eh));
    }

    let expected: Vec<u8> = recons.concat();
    let decoded = decode(&annexb);
    assert_same_samples(&decoded, &expected, "8,12,16,12,8 all-filters 8-bit 4:2:0");
}

#[test]
fn resize_schedule_shrunk_key_frame_matches_splot_decode() {
    let schedule = vec![12, 8, 12, 16];
    let config = all_filters_config(
        160,
        144,
        BitDepth::Eight,
        PixelFormat::Yuv420,
        schedule.clone(),
    );
    let frames = moving_frames(&config, 4);
    let EncodedRun { units, recons, .. } = encode_ippp_with_recon(&config, &frames, 100);
    let annexb: Vec<u8> = units.concat();

    let parsed = parsed_frame_sizes(&annexb);
    assert!(parsed[0].0, "key frame must set frame_size_override_flag");
    assert_eq!(parsed[0].1, FrameSize::new(107, 96));
    assert!(!parsed[1].0, "full-size inter frame clears override flag");
    assert_eq!(parsed[1].1, FrameSize::new(160, 144));

    let expected: Vec<u8> = recons.concat();
    let decoded = decode(&annexb);
    assert_same_samples(&decoded, &expected, "12,8,12,16 key-shrunk 8-bit 4:2:0");
}

#[test]
fn resize_schedule_10bit_and_444_match_splot_decode() {
    for (bit_depth, chroma, label) in [
        (BitDepth::Ten, PixelFormat::Yuv420, "10-bit 4:2:0"),
        (BitDepth::Eight, PixelFormat::Yuv444, "8-bit 4:4:4"),
        (BitDepth::Ten, PixelFormat::Yuv444, "10-bit 4:4:4"),
    ] {
        let schedule = vec![8, 12, 16, 12];
        let config = all_filters_config(128, 128, bit_depth, chroma, schedule);
        let frames = moving_frames(&config, 4);
        let EncodedRun { units, recons, .. } = encode_ippp_with_recon(&config, &frames, 110);
        let annexb: Vec<u8> = units.concat();
        let expected: Vec<u8> = recons.concat();
        let decoded = decode(&annexb);
        assert_same_samples(&decoded, &expected, label);
    }
}

#[test]
fn resize_schedule_is_byte_identical_across_1_2_and_8_threads_and_mini_gop() {
    let mut base = Config::new(160, 144);
    base.preset = Preset::new(6).unwrap();
    base.rate_control = RateControlMode::ConstantQp { qp: 100 };
    base.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    base.resize_schedule = vec![8, 12, 16, 12, 8];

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
    let decoded = decode(&outputs[0]);
    assert!(!decoded.is_empty());
}

#[test]
fn resize_schedule_with_denoise_and_deferred_sef_grain_update_decodes_cleanly() {
    let mut cfg = Config::new(160, 144);
    cfg.preset = Preset::new(8).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    cfg.denoise_noise_level = 10;
    cfg.film_grain_update = true;
    cfg.resize_schedule = vec![16];
    cfg.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "2".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "2".to_owned()),
        ("max_tlayer_id".to_owned(), "1".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
    ];
    let frames = moving_frames(&cfg, 3);
    let annexb: Vec<u8> = encode_units(&cfg, frames).concat();
    let decoded = decode(&annexb);
    assert_eq!(decoded.len(), 3 * (80 * 72 + 2 * 40 * 36));
}

#[test]
#[ignore = "requires SPLOT_AVM_DECODER"]
fn resize_schedule_matches_avm_decoder_bit_for_bit() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let cases = [
        (
            "a08-down-up-8bit-420",
            160,
            144,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            vec![8, 12, 16, 12, 8],
        ),
        (
            "a08-shrunk-key-8bit-420",
            160,
            144,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            vec![12, 8, 12, 16],
        ),
        (
            "a08-down-up-10bit-444",
            128,
            128,
            BitDepth::Ten,
            PixelFormat::Yuv444,
            vec![8, 12, 16, 12],
        ),
    ];
    for (name, w, h, bit_depth, chroma, schedule) in cases {
        let count = schedule.len();
        let config = all_filters_config(w, h, bit_depth, chroma, schedule);
        let frames = moving_frames(&config, count);
        let EncodedRun {
            units,
            recons,
            dims,
        } = encode_ippp_with_recon(&config, &frames, 100);
        let annexb: Vec<u8> = units.concat();
        let splot_raw = decode(&annexb);
        let avm_frames =
            avm_decode_variable_sizes(&avmdec, &units, (w, h), &dims, chroma, bit_depth, name);
        let avm_raw: Vec<u8> = avm_frames.iter().flatten().copied().collect();
        let recon_raw: Vec<u8> = recons.iter().flatten().copied().collect();
        assert_same_samples(&splot_raw, &recon_raw, &format!("{name} recon vs splot"));
        assert_same_samples(&avm_raw, &recon_raw, &format!("{name} recon vs avmdec"));
        for (i, (avm_f, recon_f)) in avm_frames.iter().zip(&recons).enumerate() {
            assert_same_samples(avm_f, recon_f, &format!("{name} frame {i}"));
        }
    }

    let mut gop_cfg = Config::new(160, 144);
    gop_cfg.preset = Preset::new(6).unwrap();
    gop_cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    gop_cfg.resize_schedule = vec![8, 12, 16, 12, 8];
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
        (160, 144),
        &gop_dims,
        PixelFormat::Yuv420,
        BitDepth::Eight,
        "a08-minigop-8bit-420",
    )
    .into_iter()
    .flatten()
    .collect();
    assert_same_samples(&gop_avm, &gop_splot, "a08-minigop splot vs avmdec");
}
