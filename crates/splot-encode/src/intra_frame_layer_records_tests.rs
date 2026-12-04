// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::Packet;
use crate::test_support::avm_decode_with_args;
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record,
};
use splot_core::headers::operating_point_set::{OpsMlayerSource, parse_operating_point_set};
use splot_core::headers::sequence::{LevelIdx, ProfileIdc, Tier, parse_sequence_header};
use splot_core::obu::finish_obu_payload;
use splot_core::types::{ExtendedLayerId, ObuType};
use splot_decode::{DecodeContext, DecodeOptions, DecodeRuntimeConfig, OperatingPointSelection};
use splot_parallel::ThreadCount;

const FRAMES: u32 = 26;

const fn codes_frame(obu_type: ObuType) -> bool {
    obu_type.is_tile_group() || obu_type.is_tip_frame() || obu_type.is_sef()
}

fn decode_operating_point(units: &[u8], op_index: u8) -> Vec<u8> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1))).unwrap();
    let selection = OperatingPointSelection::Local {
        xlayer_id: ExtendedLayerId::from_bits(0),
        ops_id: 0,
        op_index,
    };
    let options = DecodeOptions::default().with_operating_point_selection(selection);
    let mut out = Vec::new();
    ctx.decode_raw_bytes(units, options, &mut out).unwrap();
    out
}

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

fn frames_up_to(expected: &[u8], tlayers: &[u8], n: u8) -> Vec<u8> {
    let frame_bytes = expected.len() / tlayers.len();
    expected
        .chunks(frame_bytes)
        .zip(tlayers)
        .filter(|&(_, &tlayer)| tlayer <= n)
        .flat_map(|(frame, _)| frame.iter().copied())
        .collect()
}

fn assert_key_prefix_and_ptl(packets: &[Packet], mode: u8, max_tlayer_id: u8) {
    let mut key_count = 0usize;
    for packet in packets {
        let parsed = parse_annex_b_obus_partial(&packet.data);
        assert!(parsed.error.is_none());
        let is_key = parsed.obus.iter().any(|o| {
            matches!(
                o.header.obu_type,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey
            )
        });
        if !is_key {
            assert!(
                !parsed.obus.iter().any(|o| matches!(
                    o.header.obu_type,
                    ObuType::LayerConfigurationRecord | ObuType::OperatingPointSet
                )),
                "non-key packet must not carry LCR or OPS"
            );
            continue;
        }
        key_count += 1;
        let types: Vec<_> = parsed.obus.iter().map(|o| o.header.obu_type).collect();
        let seq_pos = if mode == 1 {
            assert_eq!(
                &types[..3],
                &[
                    ObuType::TemporalDelimiter,
                    ObuType::LayerConfigurationRecord,
                    ObuType::SequenceHeader,
                ]
            );
            2
        } else {
            assert_eq!(
                &types[..4],
                &[
                    ObuType::TemporalDelimiter,
                    ObuType::LayerConfigurationRecord,
                    ObuType::OperatingPointSet,
                    ObuType::SequenceHeader,
                ]
            );
            3
        };
        let seq_obu = &parsed.obus[seq_pos];
        let mut r = BitReader::new(seq_obu.payload, seq_obu.payload_offset());
        let seq = parse_sequence_header(&mut r).unwrap();
        assert_eq!(seq.general.seq_lcr_id.get(), 1);
        assert_eq!(seq.general.max_tlayer_id.get(), max_tlayer_id);

        let lcr_obu = &parsed.obus[1];
        let mut r = BitReader::new(lcr_obu.payload, lcr_obu.payload_offset());
        let lcr = parse_layer_config_record(&mut r, lcr_obu.header.extended_layer_id).unwrap();
        finish_obu_payload(&mut r, lcr_obu.payload, true).unwrap();
        let LayerConfigurationRecord::Local(local) = lcr else {
            panic!("expected local LCR");
        };
        assert_eq!(local.global_id, 0);
        assert_eq!(local.local_id, 1);
        let ptl = local.seq_ptl_info.unwrap();
        assert_eq!(ptl.seq_profile_idc, seq.general.seq_profile_idc);
        assert_eq!(ptl.max_level_idx, seq.general.seq_level_idx.get());
        assert_eq!(ptl.tier_flag, seq.general.seq_tier == Tier::High);
        assert_eq!(ptl.max_mlayer_count, 1);

        if mode >= 2 {
            let ops_obu = &parsed.obus[2];
            let mut r = BitReader::new(ops_obu.payload, ops_obu.payload_offset());
            let ops = parse_operating_point_set(&mut r, ops_obu.header.extended_layer_id).unwrap();
            finish_obu_payload(&mut r, ops_obu.payload, true).unwrap();
            assert!(ops.reset_flag);
            assert_eq!(ops.ops_id, 0);
            assert_eq!(ops.ops_cnt, max_tlayer_id + 1);
            for (i, payload) in ops.payloads.iter().enumerate() {
                let entry = &payload.xlayer_entries[0];
                let entry_ptl = entry.ptl_info.as_ref().unwrap();
                assert_eq!(entry_ptl.seq_profile_idc, seq.general.seq_profile_idc);
                assert_eq!(entry_ptl.level_idx, seq.general.seq_level_idx.get());
                assert_eq!(entry_ptl.tier_flag, seq.general.seq_tier == Tier::High);
                assert_eq!(entry_ptl.mlayer_count, 1);
                let OpsMlayerSource::Explicit(mlayer) = &entry.mlayer else {
                    panic!("expected explicit mlayer");
                };
                assert_eq!(mlayer.mlayer_map, 1);
                assert_eq!(mlayer.tlayer_maps, vec![(0, (1u8 << (i + 1)) - 1)]);
            }
        }
    }
    assert!(
        key_count >= 2,
        "expected multiple key frames, got {key_count}"
    );
}

fn layer_stream(
    chroma: PixelFormat,
    bit_depth: BitDepth,
    mode: u8,
    max_tlayer_id: u8,
    threads: usize,
) -> (Config, Vec<Packet>, Vec<u8>) {
    let mut cfg = config(72, 40, bit_depth, 6, 150);
    cfg.chroma = chroma;
    cfg.keyint = core::num::NonZeroU32::new(12).unwrap();
    cfg.threads = ThreadCount::from(threads);
    cfg.preset_overrides
        .push(("layer_records".to_owned(), mode.to_string()));
    if max_tlayer_id > 0 {
        cfg.preset_overrides
            .push(("max_tlayer_id".to_owned(), max_tlayer_id.to_string()));
        cfg.preset_overrides
            .push(("implicit_output".to_owned(), "true".to_owned()));
    }
    let (packets, expected) = carry::encoder_packets(&cfg, FRAMES, panning_frame);
    (cfg, packets, expected)
}

/// `layer_records = 1` (local LCR) and `2` (local LCR + local OPS) emit the
/// OBUs before each key-frame sequence header with matching PTL, decode equal
/// to encoder recon across 4:2:0 8-bit and 4:4:4 10-bit with all loop filters
/// on and later inter frames, produce identical bytes on 1, 2 and 8 threads,
/// and select temporal layers `0..=N` via `OperatingPointSelection::Local`.
#[test]
fn layer_records_streams_decode_and_match_operating_points() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 1u8, 0u8),
        (PixelFormat::Yuv420, BitDepth::Eight, 2u8, 2u8),
        (PixelFormat::Yuv444, BitDepth::Ten, 1u8, 0u8),
        (PixelFormat::Yuv444, BitDepth::Ten, 2u8, 2u8),
    ];
    each_case(cases, |(chroma, bit_depth, mode, max_tlayer)| {
        let (_, packets, expected) = layer_stream(chroma, bit_depth, mode, max_tlayer, 1);
        assert_key_prefix_and_ptl(&packets, mode, max_tlayer);
        let units: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
        assert_same_samples(
            &decode(&units),
            &expected,
            &format!("{chroma:?} {bit_depth:?} mode={mode}"),
        );
        if mode == 2 {
            let tlayers = output_tlayers(&packets);
            for n in 0..=max_tlayer {
                let want = frames_up_to(&expected, &tlayers, n);
                assert_same_samples(
                    &decode_operating_point(&units, n),
                    &want,
                    &format!("{chroma:?} {bit_depth:?} local:0:0:{n}"),
                );
            }
        }
        if chroma == PixelFormat::Yuv420 && mode == 2 {
            for threads in [2, 8] {
                let other: Vec<u8> = layer_stream(chroma, bit_depth, mode, max_tlayer, threads)
                    .1
                    .iter()
                    .flat_map(|p| p.data.clone())
                    .collect();
                assert!(
                    other == units,
                    "layer_records=2 must match on {threads} threads"
                );
            }
        }
    });
}

/// Checks interactions with `--still`, `--multi-frame-header`,
/// `--decoder-model`, and explicit `--profile`/`--level`/`--tier high`.
#[test]
fn layer_records_interactions_with_still_mfh_and_decoder_model() {
    let mut still = config(72, 40, BitDepth::Eight, 6, 150);
    still.single_picture = true;
    still.preset_overrides = vec![("layer_records".to_owned(), "1".to_owned())];
    assert!(matches!(
        still.validate(),
        Err(Error::SinglePictureWith { .. })
    ));
    still.preset_overrides = vec![("layer_records".to_owned(), "2".to_owned())];
    assert!(matches!(
        still.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut mfh = config(72, 40, BitDepth::Eight, 6, 150);
    mfh.multi_frame_header = true;
    mfh.keyint = core::num::NonZeroU32::new(6).unwrap();
    mfh.preset_overrides = vec![("layer_records".to_owned(), "2".to_owned())];
    let (packets, expected) = carry::encoder_packets(&mfh, 12, panning_frame);
    assert_key_prefix_and_ptl(&packets, 2, 0);
    let key_types: Vec<_> = parse_annex_b_obus_partial(&packets[0].data)
        .obus
        .iter()
        .map(|o| o.header.obu_type)
        .collect();
    assert_eq!(
        &key_types[..5],
        &[
            ObuType::TemporalDelimiter,
            ObuType::LayerConfigurationRecord,
            ObuType::OperatingPointSet,
            ObuType::SequenceHeader,
            ObuType::MultiFrameHeader,
        ]
    );
    let units: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    assert_same_samples(&decode(&units), &expected, "mfh + layer_records=2");

    let mut dm = config(72, 40, BitDepth::Eight, 6, 150);
    dm.profile = Some(ProfileIdc::from_bits(0));
    dm.level = Some(LevelIdx::from_bits(4));
    dm.tier = Some(Tier::High);
    dm.content.timing_info = true;
    dm.decoder_model = true;
    dm.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 500,
        buffer_ms: 500,
        initial_ms: 250,
    };
    dm.keyint = core::num::NonZeroU32::new(6).unwrap();
    dm.preset_overrides = vec![("layer_records".to_owned(), "2".to_owned())];
    let (packets, expected) = carry::encoder_packets(&dm, 12, panning_frame);
    assert_key_prefix_and_ptl(&packets, 2, 0);
    let units: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    assert_same_samples(
        &decode(&units),
        &expected,
        "decoder_model + layer_records=2",
    );
}

/// AVM decodes local LCR streams and matches `splot decode --operating-point
/// local:0:0:N` with `--select-local-ops=0,0,N` for each temporal layer `N`.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_layer_records_and_local_operating_points() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (chroma, bit_depth, mode, max_tlayer, tag) in [
        (PixelFormat::Yuv420, BitDepth::Eight, 1u8, 0u8, "lcr420"),
        (PixelFormat::Yuv444, BitDepth::Ten, 1u8, 0u8, "lcr444"),
        (PixelFormat::Yuv420, BitDepth::Eight, 2u8, 2u8, "ops420"),
        (PixelFormat::Yuv444, BitDepth::Ten, 2u8, 2u8, "ops444"),
    ] {
        let (cfg, packets, expected) = layer_stream(chroma, bit_depth, mode, max_tlayer, 1);
        let units: Vec<Vec<u8>> = packets.iter().map(|p| p.data.clone()).collect();
        let full: Vec<u8> = units.concat();
        let size = (cfg.width, cfg.height);
        let avm_full = avm_decode_with_args(&avmdec, &units, size, cfg.bit_depth, tag, &[]);
        assert_same_samples(&avm_full, &expected, &format!("{tag}: avm default"));
        if mode == 2 {
            let tlayers = output_tlayers(&packets);
            for n in 0..=max_tlayer {
                let want = frames_up_to(&expected, &tlayers, n);
                let splot_out = decode_operating_point(&full, n);
                let arg = format!("--select-local-ops=0,0,{n}");
                let avm_out = avm_decode_with_args(
                    &avmdec,
                    &units,
                    size,
                    cfg.bit_depth,
                    &format!("{tag}-op{n}"),
                    &[&arg],
                );
                assert_same_samples(&splot_out, &want, &format!("{tag}: splot op {n}"));
                assert_same_samples(&avm_out, &want, &format!("{tag}: avm op {n}"));
                assert_same_samples(&splot_out, &avm_out, &format!("{tag}: splot vs avm op {n}"));
            }
        }
    }
}
