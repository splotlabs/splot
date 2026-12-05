// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::Packet;
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::types::{ObuType, TemporalLayerId};
use splot_decode::TemporalLayerSelection;

const FRAMES: u32 = 26;

/// A tile group, TIP or show-existing frame OBU: an OBU that codes a frame.
const fn codes_frame(obu_type: ObuType) -> bool {
    obu_type.is_tile_group() || obu_type.is_tip_frame() || obu_type.is_sef()
}

/// `(chroma, bit depth, max_tlayer_id)`: mini-GOPs of 8 have depths 0..=3.
const TLAYER_CASES: [(PixelFormat, BitDepth, u8); 3] = [
    (PixelFormat::Yuv420, BitDepth::Eight, 3),
    (PixelFormat::Yuv444, BitDepth::Ten, 2),
    (PixelFormat::Yuv420, BitDepth::Eight, 1),
];

/// 26 panning frames at preset 6 (mini-GOPs of 8, the loop filters on) with
/// `max_tlayer_id`, `implicit_output` and the `extra` preset overrides on `threads` threads: the
/// config, the packets and the encoder recon in display order.
fn tlayer_stream(
    (chroma, bit_depth, max_tlayer_id): (PixelFormat, BitDepth, u8),
    extra: &[(&str, &str)],
    threads: usize,
) -> (Config, Vec<Packet>, Vec<u8>) {
    let mut config = config(72, 40, bit_depth, 6, 150);
    config.chroma = chroma;
    let max_tlayer_id = max_tlayer_id.to_string();
    config.preset_overrides = [
        ("max_tlayer_id", max_tlayer_id.as_str()),
        ("implicit_output", "true"),
    ]
    .into_iter()
    .chain(extra.iter().copied())
    .map(|(field, value)| (field.to_owned(), value.to_owned()))
    .collect();
    config.threads = splot_parallel::ThreadCount::from(threads);
    config.frame_metadata.timecode = true;
    let (packets, expected) = carry::encoder_packets(&config, FRAMES, panning_frame);
    (config, packets, expected)
}

/// The temporal units of `packets` without the OBUs above temporal layer `n`
/// (the Annex F sub-bitstream of operating point `n`); a unit left without a
/// frame is dropped with its temporal delimiter.
fn sub_bitstream(packets: &[Packet], n: u8) -> Vec<Vec<u8>> {
    packets
        .iter()
        .filter_map(|packet| {
            let parsed = parse_annex_b_obus_partial(&packet.data);
            assert!(parsed.error.is_none());
            let kept: Vec<_> = parsed
                .obus
                .iter()
                .filter(|obu| obu.header.temporal_layer_id.get() <= n)
                .collect();
            kept.iter()
                .any(|obu| codes_frame(obu.header.obu_type))
                .then(|| {
                    let mut w = splot_core::write::BitWriter::new();
                    for obu in kept {
                        splot_core::write::write_annexb_obu(&mut w, &obu.header, obu.payload)
                            .unwrap();
                    }
                    w.into_bytes()
                })
        })
        .collect()
}

/// The temporal layer of each output frame in display order: the layer of the
/// tile group or show-existing frame that outputs it, the last frame OBU of
/// its packet.
fn output_tlayers(packets: &[Packet]) -> Vec<u8> {
    let mut by_pts: Vec<(u64, u8)> = packets
        .iter()
        .map(|packet| {
            let parsed = parse_annex_b_obus_partial(&packet.data);
            let last = parsed
                .obus
                .iter()
                .rfind(|obu| codes_frame(obu.header.obu_type))
                .unwrap();
            (packet.pts, last.header.temporal_layer_id.get())
        })
        .collect();
    by_pts.sort_unstable();
    by_pts.into_iter().map(|(_, tlayer)| tlayer).collect()
}

/// The raw splot output of `units` that decodes temporal layers `selection`.
fn decode_layers(units: &[u8], selection: TemporalLayerSelection) -> Vec<u8> {
    let threads = splot_parallel::ThreadCount::from(1);
    let ctx = splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::new(threads));
    let options = splot_decode::DecodeOptions::default().with_temporal_layer_selection(selection);
    let mut out = Vec::new();
    ctx.unwrap()
        .decode_raw_bytes(units, options, &mut out)
        .unwrap();
    out
}

/// The frames of `expected` whose temporal layer is at most `n`.
fn frames_up_to(expected: &[u8], tlayers: &[u8], n: u8) -> Vec<u8> {
    let frame_bytes = expected.len() / tlayers.len();
    expected
        .chunks(frame_bytes)
        .zip(tlayers)
        .filter(|&(_, &tlayer)| tlayer <= n)
        .flat_map(|(frame, _)| frame.iter().copied())
        .collect()
}

/// With `max_tlayer_id` the frames code `obu_tlayer_id = min(depth,
/// max_tlayer_id)` (§ 5.2.2), and the sequence header, temporal delimiters
/// and key frames stay on layer 0 (§ 6.2.2); the timecode metadata of a
/// frame codes the frame's layer (§ 7.3.3). The stream decodes to the
/// encoder recon; for each lower operating point `n`, `--temporal-layer n`
/// and the sub-bitstream without the OBUs above `n` both output exactly the
/// frames of layers `0..=n`, equal to the full decode. The bytes are the
/// same on 1, 2 and 8 threads.
#[test]
fn temporal_layer_streams_decode_at_each_operating_point() {
    each_case(TLAYER_CASES, |case| {
        let (_, packets, expected) = tlayer_stream(case, &[], 1);
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        let parsed = parse_annex_b_obus_partial(&units);
        assert!(parsed.error.is_none(), "{case:?}");
        for packet in &packets {
            let parsed = parse_annex_b_obus_partial(&packet.data);
            for (index, obu) in parsed.obus.iter().enumerate() {
                if obu.header.obu_type != ObuType::MetadataShort {
                    continue;
                }
                let frame = parsed.obus[index..]
                    .iter()
                    .find(|obu| codes_frame(obu.header.obu_type))
                    .unwrap();
                assert_eq!(
                    obu.header.temporal_layer_id, frame.header.temporal_layer_id,
                    "{case:?}: frame metadata joins the unit of its frame (§ 7.3.3)"
                );
            }
        }
        let mut layers = [0usize; 4];
        for obu in &parsed.obus {
            let tlayer = obu.header.temporal_layer_id.get();
            layers[usize::from(tlayer)] += 1;
            let key = matches!(
                obu.header.obu_type,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey
            );
            if key
                || !(codes_frame(obu.header.obu_type)
                    || obu.header.obu_type == ObuType::MetadataShort)
            {
                assert_eq!(tlayer, 0, "{case:?}: {:?}", obu.header.obu_type);
            }
        }
        for (tlayer, &count) in layers.iter().enumerate() {
            assert_eq!(
                count > 0,
                tlayer <= usize::from(case.2),
                "{case:?}: layer {tlayer}"
            );
        }
        assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
        let tlayers = output_tlayers(&packets);
        for n in 0..case.2 {
            let frames = frames_up_to(&expected, &tlayers, n);
            assert!(frames.len() < expected.len(), "{case:?}: layer {n}");
            let target = TemporalLayerSelection::Target(TemporalLayerId::from_bits(n));
            let selected = decode_layers(&units, target);
            assert_same_samples(
                &selected,
                &frames,
                &format!("{case:?}: --temporal-layer {n}"),
            );
            let sub: Vec<u8> = sub_bitstream(&packets, n).concat();
            assert_same_samples(
                &decode(&sub),
                &frames,
                &format!("{case:?}: sub-bitstream {n}"),
            );
        }
        if case == TLAYER_CASES[0] {
            for threads in [2, 8] {
                let other: Vec<u8> = tlayer_stream(case, &[], threads)
                    .1
                    .iter()
                    .flat_map(|packet| packet.data.clone())
                    .collect();
                assert!(other == units, "{case:?}: {threads} threads");
            }
        }
    });
}

/// Temporal layers with open-loop key frames every 12 frames decode to the
/// encoder recon, and their layer 0 sub-bitstream outputs the layer 0 frames.
#[test]
fn temporal_layers_combine_with_open_loop_keys() {
    let mut config = config(72, 40, BitDepth::Eight, 6, 150);
    config.keyint = core::num::NonZeroU32::new(12).unwrap();
    config.preset_overrides = [
        ("max_tlayer_id", "3"),
        ("implicit_output", "true"),
        ("open_loop_key", "1"),
    ]
    .into_iter()
    .map(|(field, value)| (field.to_owned(), value.to_owned()))
    .collect();
    let (packets, expected) = carry::encoder_packets(&config, FRAMES, panning_frame);
    let units: Vec<u8> = packets
        .iter()
        .flat_map(|packet| packet.data.clone())
        .collect();
    assert_same_samples(&decode(&units), &expected, "open-loop keys");
    let tlayers = output_tlayers(&packets);
    let sub: Vec<u8> = sub_bitstream(&packets, 0).concat();
    let frames = frames_up_to(&expected, &tlayers, 0);
    assert_same_samples(&decode(&sub), &frames, "open-loop keys: sub-bitstream 0");
}

/// Temporal layers up to 2 with a switch frame of each `switch_type` on
/// every second mini-GOP: the switch frames code `obu_tlayer_id = 0`, the
/// stream decodes to the encoder recon, and each lower sub-bitstream outputs
/// the frames of its layers.
#[test]
fn temporal_layers_combine_with_switch_frames() {
    for switch_type in ["0", "1", "2"] {
        let case = (PixelFormat::Yuv420, BitDepth::Eight, 2);
        let overrides = [
            ("switch_frames", "2"),
            ("switch_type", switch_type),
            ("long_term_id_bits", "3"),
        ];
        let (_, packets, expected) = tlayer_stream(case, &overrides, 1);
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        let parsed = parse_annex_b_obus_partial(&units);
        let switches = parsed
            .obus
            .iter()
            .filter(|obu| matches!(obu.header.obu_type, ObuType::Switch | ObuType::RasFrame));
        assert_eq!(switches.clone().count(), 2, "switch_type {switch_type}");
        assert!(
            switches
                .clone()
                .all(|obu| obu.header.temporal_layer_id.get() == 0)
        );
        assert_same_samples(&decode(&units), &expected, switch_type);
        let tlayers = output_tlayers(&packets);
        for n in 0..2 {
            let sub: Vec<u8> = sub_bitstream(&packets, n).concat();
            let frames = frames_up_to(&expected, &tlayers, n);
            let name = format!("switch_type {switch_type}: sub-bitstream {n}");
            assert_same_samples(&decode(&sub), &frames, &name);
        }
    }
}

/// Temporal layers work without `implicit_output` (unless `open_loop_key > 0`,
/// § 7.3.6), and `Config::validate` widens `OrderHintBits` up to 16 (refusing
/// keyint above 65535 and accepting 65535).
#[test]
fn temporal_layers_refuse_long_key_frame_intervals() {
    let mut config = config(72, 40, BitDepth::Eight, 6, 150);
    config.preset_overrides = vec![("max_tlayer_id".to_owned(), "1".to_owned())];
    assert!(config.validate().is_ok());
    config
        .preset_overrides
        .push(("open_loop_key".to_owned(), "1".to_owned()));
    assert!(matches!(config.validate(), Err(Error::Preset(_))));
    config
        .preset_overrides
        .push(("implicit_output".to_owned(), "true".to_owned()));
    assert!(config.validate().is_ok());
    config.keyint = core::num::NonZeroU32::new(65536).unwrap();
    assert!(matches!(
        config.validate(),
        Err(Error::KeyintWithTemporalLayers {
            keyint: 65536,
            max: 65535
        })
    ));
    config.keyint = core::num::NonZeroU32::new(65535).unwrap();
    assert!(config.validate().is_ok());
    config.keyint = core::num::NonZeroU32::new(300).unwrap();
    assert!(config.validate().is_ok());
    config.preset_overrides.clear();
    config.keyint = core::num::NonZeroU32::new(65536).unwrap();
    assert!(config.validate().is_ok());
}

/// AVM decodes the temporal layer streams like splot, and each lower
/// operating point's sub-bitstream (Annex F) like `--temporal-layer n`.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_temporal_layer_streams_at_each_operating_point() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for case in TLAYER_CASES {
        let (config, packets, expected) = tlayer_stream(case, &[], 1);
        let size = (config.width, config.height);
        let units: Vec<Vec<u8>> = packets.iter().map(|packet| packet.data.clone()).collect();
        let name = format!("tlayer{}{}", case.1.bits(), case.2);
        let avm = avm_decode(&avmdec, &units, size, config.bit_depth, &name);
        assert!(avm == expected, "{case:?}: AVM output differs");
        let tlayers = output_tlayers(&packets);
        for n in 0..case.2 {
            let sub = sub_bitstream(&packets, n);
            let avm = avm_decode(
                &avmdec,
                &sub,
                size,
                config.bit_depth,
                &format!("{name}-{n}"),
            );
            let frames = frames_up_to(&expected, &tlayers, n);
            assert!(avm == frames, "{case:?}: AVM sub-bitstream {n} differs");
        }
    }
}

/// 26 panning frames at preset 6 with `max_tlayer_id` and `implicit_output = false`
/// (repacking hidden frames into lower-or-equal-layer output TUs, § 7.3.6).
fn explicit_tlayer_stream(
    (chroma, bit_depth, max_tlayer_id): (PixelFormat, BitDepth, u8),
    extra: &[(&str, &str)],
    threads: usize,
) -> (Config, Vec<Packet>, Vec<u8>) {
    let mut config = config(72, 40, bit_depth, 6, 150);
    config.chroma = chroma;
    let max_tlayer_id = max_tlayer_id.to_string();
    config.preset_overrides = [
        ("max_tlayer_id", max_tlayer_id.as_str()),
        ("implicit_output", "false"),
    ]
    .into_iter()
    .chain(extra.iter().copied())
    .map(|(field, value)| (field.to_owned(), value.to_owned()))
    .collect();
    config.threads = splot_parallel::ThreadCount::from(threads);
    config.frame_metadata.timecode = true;
    let (packets, expected) = carry::encoder_packets(&config, FRAMES, panning_frame);
    (config, packets, expected)
}

/// Decodes `units` with `local:0:0:op_index` operating point selection.
fn decode_local_op(units: &[u8], op_index: u8) -> Vec<u8> {
    let threads = splot_parallel::ThreadCount::from(1);
    let ctx =
        splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::new(threads)).unwrap();
    let selection = splot_decode::OperatingPointSelection::Local {
        xlayer_id: splot_core::types::ExtendedLayerId::from_bits(0),
        ops_id: 0,
        op_index,
    };
    let options = splot_decode::DecodeOptions::default().with_operating_point_selection(selection);
    let mut out = Vec::new();
    ctx.decode_raw_bytes(units, options, &mut out).unwrap();
    out
}

/// Asserts that every non-empty TU in every sub-bitstream `0..=max_tlayer_id`
/// ends with a coded output frame unit whose `obu_tlayer_id` is at or below
/// every preceding hidden frame in the TU (§ 7.3.6).
fn assert_repacked_tus_conform(packets: &[Packet], max_tlayer_id: u8) {
    for packet in packets {
        let parsed = parse_annex_b_obus_partial(&packet.data);
        assert!(parsed.error.is_none());
        let frame_obus: Vec<_> = parsed
            .obus
            .iter()
            .filter(|obu| codes_frame(obu.header.obu_type))
            .collect();
        let last = frame_obus.last().expect("TU must carry an output frame");
        let out_tlayer = last.header.temporal_layer_id.get();
        assert!(out_tlayer <= max_tlayer_id);
        for hidden in &frame_obus[..frame_obus.len() - 1] {
            assert!(
                hidden.header.temporal_layer_id.get() >= out_tlayer,
                "hidden frame tlayer {} precedes lower-priority output tlayer {out_tlayer}",
                hidden.header.temporal_layer_id.get(),
            );
        }
    }
}

/// Temporal layers without `implicit_output` repack hidden frames before the
/// preceding lower-or-equal-layer show-existing frame (§ 7.3.6). Every
/// operating point `0..=max_tlayer_id` decodes identically via `--temporal-layer`,
/// local OPS (`layer_records = 2`), and Annex F sub-bitstreams, with monotonic
/// packet PTS and identical bytes across 1, 2, and 8 threads.
#[test]
fn explicit_output_temporal_layers_decode_at_each_operating_point() {
    each_case(TLAYER_CASES, |case| {
        let (_, packets, expected) = explicit_tlayer_stream(case, &[("layer_records", "2")], 1);
        assert_repacked_tus_conform(&packets, case.2);
        let pts: Vec<u64> = packets.iter().map(|packet| packet.pts).collect();
        assert_eq!(pts, (0..u64::from(FRAMES)).collect::<Vec<_>>(), "{case:?}");
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        let parsed = parse_annex_b_obus_partial(&units);
        assert!(parsed.error.is_none(), "{case:?}");
        assert!(
            parsed
                .obus
                .iter()
                .any(|obu| obu.header.obu_type == ObuType::RegularSef),
            "{case:?}: explicit output must emit OBU_REGULAR_SEF"
        );
        assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
        let tlayers = output_tlayers(&packets);
        for n in 0..=case.2 {
            let frames = frames_up_to(&expected, &tlayers, n);
            let target = TemporalLayerSelection::Target(TemporalLayerId::from_bits(n));
            assert_same_samples(
                &decode_layers(&units, target),
                &frames,
                &format!("{case:?}: --temporal-layer {n}"),
            );
            assert_same_samples(
                &decode_local_op(&units, n),
                &frames,
                &format!("{case:?}: local:0:0:{n}"),
            );
            let sub: Vec<u8> = sub_bitstream(&packets, n).concat();
            assert_same_samples(
                &decode(&sub),
                &frames,
                &format!("{case:?}: sub-bitstream {n}"),
            );
        }
        if case == TLAYER_CASES[0] {
            for threads in [2, 8] {
                let other: Vec<u8> =
                    explicit_tlayer_stream(case, &[("layer_records", "2")], threads)
                        .1
                        .iter()
                        .flat_map(|packet| packet.data.clone())
                        .collect();
                assert!(other == units, "{case:?}: {threads} threads");
            }
        }
    });
}

/// Explicit-output temporal layers combine with all three switch frame types,
/// `sef_repeat`, and short stream lengths (1, 2, and 9 frames, plus IPPP).
#[test]
fn explicit_output_temporal_layers_combine_with_switch_repeat_and_short_streams() {
    for switch_type in ["0", "1", "2"] {
        let case = (PixelFormat::Yuv420, BitDepth::Eight, 2);
        let overrides = [
            ("switch_frames", "2"),
            ("switch_type", switch_type),
            ("long_term_id_bits", "3"),
        ];
        let (_, packets, expected) = explicit_tlayer_stream(case, &overrides, 1);
        assert_repacked_tus_conform(&packets, case.2);
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        let parsed = parse_annex_b_obus_partial(&units);
        let switches = parsed
            .obus
            .iter()
            .filter(|obu| matches!(obu.header.obu_type, ObuType::Switch | ObuType::RasFrame));
        assert!(switches.clone().count() >= 2, "switch_type {switch_type}");
        assert!(
            switches
                .clone()
                .all(|obu| obu.header.temporal_layer_id.get() == 0)
        );
        assert_same_samples(&decode(&units), &expected, switch_type);
        let tlayers = output_tlayers(&packets);
        for n in 0..2 {
            let sub: Vec<u8> = sub_bitstream(&packets, n).concat();
            let frames = frames_up_to(&expected, &tlayers, n);
            assert_same_samples(
                &decode(&sub),
                &frames,
                &format!("explicit switch_type {switch_type}: sub {n}"),
            );
        }
    }

    let mut rep_cfg = config(72, 40, BitDepth::Eight, 6, 150);
    rep_cfg.preset_overrides = [
        ("max_tlayer_id", "2"),
        ("implicit_output", "false"),
        ("sef_repeat", "true"),
    ]
    .into_iter()
    .map(|(f, v)| (f.to_owned(), v.to_owned()))
    .collect();
    let rep_recons: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Vec<u8>>>> =
        std::sync::Arc::default();
    let rep_coder = Recording {
        coder: IntraFrameCoder::new(&rep_cfg).unwrap(),
        bit_depth: rep_cfg.bit_depth,
        recons: std::sync::Arc::clone(&rep_recons),
    };
    let mut rep_enc = Encoder::with_coder(rep_cfg.clone(), Box::new(rep_coder)).unwrap();
    let mut rep_packets = Vec::new();
    for i in 0..20u32 {
        let planes = panning_frame(&rep_cfg, i / 2).planes().clone();
        let src = SourceFrame::new(&rep_cfg, u64::from(i), planes).unwrap();
        rep_enc.send_frame(src).unwrap();
        rep_packets.extend(core::iter::from_fn(|| rep_enc.receive_packet().unwrap()));
    }
    rep_enc.flush().unwrap();
    rep_packets.extend(core::iter::from_fn(|| rep_enc.receive_packet().unwrap()));
    assert_eq!(rep_packets.len(), 20);
    assert_repacked_tus_conform(&rep_packets, 2);
    let rep_map = rep_recons.lock().unwrap();
    let mut rep_expected = Vec::new();
    for i in 0..20u64 {
        let (_, frame) = rep_map.range(..=i).next_back().unwrap();
        rep_expected.extend_from_slice(frame);
    }
    let rep_units: Vec<u8> = rep_packets
        .iter()
        .flat_map(|packet| packet.data.clone())
        .collect();
    assert_same_samples(&decode(&rep_units), &rep_expected, "explicit sef_repeat");
    let rep_tlayers = output_tlayers(&rep_packets);
    for n in 0..2 {
        let sub: Vec<u8> = sub_bitstream(&rep_packets, n).concat();
        let frames = frames_up_to(&rep_expected, &rep_tlayers, n);
        assert_same_samples(
            &decode(&sub),
            &frames,
            &format!("explicit sef_repeat sub {n}"),
        );
    }

    for (count, mini_gop) in [(1u32, "8"), (2, "8"), (9, "8"), (6, "1")] {
        let mut short_cfg = config(32, 32, BitDepth::Eight, 10, 150);
        short_cfg.preset_overrides = [
            ("max_tlayer_id", "2"),
            ("implicit_output", "false"),
            ("mini_gop_size", mini_gop),
        ]
        .into_iter()
        .map(|(f, v)| (f.to_owned(), v.to_owned()))
        .collect();
        let (packets, expected) = carry::encoder_packets(&short_cfg, count, panning_frame);
        assert_eq!(packets.len(), count as usize);
        assert_repacked_tus_conform(&packets, 2);
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        assert_same_samples(
            &decode(&units),
            &expected,
            &format!("short count={count} mini_gop={mini_gop}"),
        );
        let tlayers = output_tlayers(&packets);
        let sub: Vec<u8> = sub_bitstream(&packets, 0).concat();
        let frames = frames_up_to(&expected, &tlayers, 0);
        assert_same_samples(
            &decode(&sub),
            &frames,
            &format!("short sub 0 count={count} mini_gop={mini_gop}"),
        );
    }

    let mut grain_cfg = config(32, 32, BitDepth::Eight, 10, 150);
    grain_cfg.film_grain = true;
    grain_cfg.film_grain_update = true;
    grain_cfg.preset_overrides = [
        ("max_tlayer_id", "2"),
        ("implicit_output", "false"),
        ("mini_gop_size", "4"),
    ]
    .into_iter()
    .map(|(f, v)| (f.to_owned(), v.to_owned()))
    .collect();
    let mut grain_enc = Encoder::new(grain_cfg.clone()).unwrap();
    let mut grain_packets = Vec::new();
    for i in 0..10u32 {
        grain_enc.send_frame(panning_frame(&grain_cfg, i)).unwrap();
        grain_packets.extend(core::iter::from_fn(|| grain_enc.receive_packet().unwrap()));
    }
    grain_enc.flush().unwrap();
    grain_packets.extend(core::iter::from_fn(|| grain_enc.receive_packet().unwrap()));
    assert_eq!(grain_packets.len(), 10);
    assert_repacked_tus_conform(&grain_packets, 2);
    let grain_units: Vec<u8> = grain_packets
        .iter()
        .flat_map(|packet| packet.data.clone())
        .collect();
    let frame_bytes = 32 * 32 * 3 / 2;
    assert_eq!(decode(&grain_units).len(), 10 * frame_bytes);
    let grain_tlayers = output_tlayers(&grain_packets);
    for n in 0..2 {
        let sub: Vec<u8> = sub_bitstream(&grain_packets, n).concat();
        let expected_count = grain_tlayers.iter().filter(|&&l| l <= n).count();
        assert_eq!(decode(&sub).len(), expected_count * frame_bytes);
    }
}

/// Encodes 270 tiny `16x16` frames with `keyint = 300` (widening `OrderHintBits`
/// to 9, § 5.4.6) under `overrides`.
fn wide_order_hint_stream(overrides: &[(&str, &str)]) -> (Config, Vec<Packet>, Vec<u8>) {
    let mut cfg = config(16, 16, BitDepth::Eight, 10, 180);
    cfg.keyint = core::num::NonZeroU32::new(300).unwrap();
    cfg.preset_overrides = overrides
        .iter()
        .map(|&(f, v)| (f.to_owned(), v.to_owned()))
        .collect();
    let (packets, expected) = carry::encoder_packets(&cfg, 270, |cfg, i| {
        let planes = panning_frame(cfg, i % 16).planes().clone();
        SourceFrame::new(cfg, u64::from(i), planes).unwrap()
    });
    (cfg, packets, expected)
}

/// `keyint > 255` automatically widens `OrderHintBits` (§ 5.4.6) for temporal
/// layers (both explicit and implicit output) and RAS frames (`switch_type = 1`),
/// decoding past frame 256 in every operating point.
#[test]
fn wide_order_hint_keyint_above_255_decodes_with_temporal_layers_and_ras() {
    for (name, overrides, max_tlayer) in [
        (
            "tlayer-explicit-300",
            &[("max_tlayer_id", "2"), ("implicit_output", "false")][..],
            2u8,
        ),
        (
            "tlayer-implicit-300",
            &[("max_tlayer_id", "2"), ("implicit_output", "true")][..],
            2u8,
        ),
        (
            "ras-300",
            &[
                ("switch_frames", "8"),
                ("switch_type", "1"),
                ("long_term_id_bits", "3"),
            ][..],
            0u8,
        ),
    ] {
        let (_, packets, expected) = wide_order_hint_stream(overrides);
        let units: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.data.clone())
            .collect();
        let parsed = parse_annex_b_obus_partial(&units);
        let seq_obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let mut r = splot_core::bitio::BitReader::new(seq_obu.payload, seq_obu.payload_offset());
        let seq = splot_core::headers::sequence::parse_sequence_header(&mut r).unwrap();
        assert_eq!(seq.inter.unwrap().order_hint_bits, 9, "{name}");
        assert_same_samples(&decode(&units), &expected, name);
        if max_tlayer > 0 {
            let tlayers = output_tlayers(&packets);
            for n in 0..max_tlayer {
                let sub: Vec<u8> = sub_bitstream(&packets, n).concat();
                let frames = frames_up_to(&expected, &tlayers, n);
                assert_same_samples(&decode(&sub), &frames, &format!("{name}: sub {n}"));
            }
        }
    }

    let mut rep_cfg = config(16, 16, BitDepth::Eight, 10, 180);
    rep_cfg.keyint = core::num::NonZeroU32::new(250).unwrap();
    rep_cfg.preset_overrides = [
        ("max_tlayer_id", "2"),
        ("implicit_output", "false"),
        ("sef_repeat", "true"),
        ("mini_gop_size", "4"),
    ]
    .into_iter()
    .map(|(f, v)| (f.to_owned(), v.to_owned()))
    .collect();
    let rep_recons: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Vec<u8>>>> =
        std::sync::Arc::default();
    let rep_coder = Recording {
        coder: IntraFrameCoder::new(&rep_cfg).unwrap(),
        bit_depth: rep_cfg.bit_depth,
        recons: std::sync::Arc::clone(&rep_recons),
    };
    let mut rep_enc = Encoder::with_coder(rep_cfg.clone(), Box::new(rep_coder)).unwrap();
    let mut rep_packets = Vec::new();
    for i in 0..170u32 {
        let idx = if i % 3 == 2 { i - 1 } else { i };
        let planes = panning_frame(&rep_cfg, idx % 16).planes().clone();
        let src = SourceFrame::new(&rep_cfg, u64::from(i), planes).unwrap();
        rep_enc.send_frame(src).unwrap();
        rep_packets.extend(core::iter::from_fn(|| rep_enc.receive_packet().unwrap()));
    }
    rep_enc.flush().unwrap();
    rep_packets.extend(core::iter::from_fn(|| rep_enc.receive_packet().unwrap()));
    assert_eq!(rep_packets.len(), 170);
    assert_repacked_tus_conform(&rep_packets, 2);
    let rep_map = rep_recons.lock().unwrap();
    let mut rep_expected = Vec::new();
    for i in 0..170u64 {
        let (_, frame) = rep_map.range(..=i).next_back().unwrap();
        rep_expected.extend_from_slice(frame);
    }
    let rep_tlayers = output_tlayers(&rep_packets);
    assert!(
        rep_tlayers[128..].contains(&1) && rep_tlayers[128..].contains(&2),
        "temporal-layer planning must continue past display 128 under sef_repeat"
    );
    let rep_units: Vec<u8> = rep_packets
        .iter()
        .flat_map(|packet| packet.data.clone())
        .collect();
    assert_same_samples(&decode(&rep_units), &rep_expected, "sef_repeat past 128");
    for n in 0..2 {
        let sub: Vec<u8> = sub_bitstream(&rep_packets, n).concat();
        let frames = frames_up_to(&rep_expected, &rep_tlayers, n);
        assert_same_samples(
            &decode(&sub),
            &frames,
            &format!("sef_repeat past 128 sub {n}"),
        );
    }
}

/// AVM decodes explicit-output temporal-layer streams (via both
/// `--select-local-ops` and Annex F sub-bitstreams), switch combinations, and
/// `keyint = 300` wide-order-hint streams identically to splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_explicit_output_and_wide_order_hint_temporal_layers() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for case in [TLAYER_CASES[0], TLAYER_CASES[1]] {
        let (cfg, packets, expected) = explicit_tlayer_stream(case, &[("layer_records", "2")], 1);
        let size = (cfg.width, cfg.height);
        let units: Vec<Vec<u8>> = packets.iter().map(|packet| packet.data.clone()).collect();
        let name = format!("tlayer-exp-{}-{}", case.1.bits(), case.2);
        let avm = avm_decode(&avmdec, &units, size, cfg.bit_depth, &name);
        assert!(avm == expected, "{case:?}: AVM full output differs");
        let tlayers = output_tlayers(&packets);
        for n in 0..=case.2 {
            let frames = frames_up_to(&expected, &tlayers, n);
            let op_arg = format!("--select-local-ops=0,0,{n}");
            let avm_op = crate::test_support::avm_decode_with_args(
                &avmdec,
                &units,
                size,
                cfg.bit_depth,
                &format!("{name}-op{n}"),
                &[op_arg.as_str()],
            );
            assert!(avm_op == frames, "{case:?}: AVM local OPS {n} differs");
            if n < case.2 {
                let sub = sub_bitstream(&packets, n);
                let avm_sub = avm_decode(
                    &avmdec,
                    &sub,
                    size,
                    cfg.bit_depth,
                    &format!("{name}-sub{n}"),
                );
                assert!(avm_sub == frames, "{case:?}: AVM sub {n} differs");
            }
        }
    }

    for switch_type in ["0", "1", "2"] {
        let case = (PixelFormat::Yuv420, BitDepth::Eight, 2);
        let overrides = [
            ("switch_frames", "2"),
            ("switch_type", switch_type),
            ("long_term_id_bits", "3"),
        ];
        let (cfg, packets, expected) = explicit_tlayer_stream(case, &overrides, 1);
        let size = (cfg.width, cfg.height);
        let units: Vec<Vec<u8>> = packets.iter().map(|packet| packet.data.clone()).collect();
        let name = format!("tlayer-exp-sw{switch_type}");
        let avm = avm_decode(&avmdec, &units, size, cfg.bit_depth, &name);
        assert!(avm == expected, "{name}: AVM full differs");
        let tlayers = output_tlayers(&packets);
        for n in 0..2 {
            let sub = sub_bitstream(&packets, n);
            let avm_sub = avm_decode(
                &avmdec,
                &sub,
                size,
                cfg.bit_depth,
                &format!("{name}-sub{n}"),
            );
            assert!(
                avm_sub == frames_up_to(&expected, &tlayers, n),
                "{name}: AVM sub {n} differs"
            );
        }
    }

    let (cfg, packets, expected) =
        wide_order_hint_stream(&[("max_tlayer_id", "2"), ("implicit_output", "false")]);
    let size = (cfg.width, cfg.height);
    let units: Vec<Vec<u8>> = packets.iter().map(|packet| packet.data.clone()).collect();
    let avm = avm_decode(&avmdec, &units, size, cfg.bit_depth, "tlayer-wide-300");
    assert!(avm == expected, "tlayer-wide-300: AVM full differs");
    let tlayers = output_tlayers(&packets);
    for n in 0..2 {
        let sub = sub_bitstream(&packets, n);
        let avm_sub = avm_decode(
            &avmdec,
            &sub,
            size,
            cfg.bit_depth,
            &format!("tlayer-wide-300-sub{n}"),
        );
        assert!(
            avm_sub == frames_up_to(&expected, &tlayers, n),
            "tlayer-wide-300: AVM sub {n} differs"
        );
    }

    let (ras_cfg, ras_packets, ras_expected) = wide_order_hint_stream(&[
        ("switch_frames", "8"),
        ("switch_type", "1"),
        ("long_term_id_bits", "3"),
    ]);
    let ras_units: Vec<Vec<u8>> = ras_packets.iter().map(|p| p.data.clone()).collect();
    let ras_avm = avm_decode(
        &avmdec,
        &ras_units,
        (ras_cfg.width, ras_cfg.height),
        ras_cfg.bit_depth,
        "ras-wide-300",
    );
    assert!(ras_avm == ras_expected, "ras-wide-300: AVM output differs");
}
