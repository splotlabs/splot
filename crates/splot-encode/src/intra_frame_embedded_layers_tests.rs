// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::gop::GopPlanner;
use crate::test_support::{
    avm_decode_annexb, coded_frame_headers, decode_local_op, decode_with_options, encode_layers,
    encode_layers_with_attempts,
};
use crate::{FrameHash, Packet, Preset, RateControlMode};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record,
};
use splot_core::headers::operating_point_set::{OpsMlayerSource, parse_operating_point_set};
use splot_core::headers::sequence::{ProfileIdc, Tier, parse_sequence_header};
use splot_core::obu::finish_obu_payload;
use splot_core::types::{EmbeddedLayerId, ObuType};
use splot_decode::{DecodeOptions, EmbeddedLayerSelection};
use splot_parallel::ThreadCount;

const FRAMES: u32 = 8;

struct LayeredOutput {
    packets: Vec<Packet>,
    sources: Vec<SourceFrame>,
    ml0_recon: Vec<u8>,
    ml1_recon: Vec<u8>,
    all_recon: Vec<u8>,
}

fn split_layer_recons(
    map: &std::collections::BTreeMap<(u64, u8), Vec<u8>>,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let collect = |layer: Option<u8>| -> Vec<u8> {
        map.iter()
            .filter(|&(&(_, m), _)| layer.is_none_or(|want| m == want))
            .flat_map(|(_, bytes)| bytes.iter().copied())
            .collect()
    };
    (collect(Some(0)), collect(Some(1)), collect(None))
}

fn encode_layered(cfg: &Config, frames: u32) -> LayeredOutput {
    let sources: Vec<_> = (0..frames).map(|index| panning_frame(cfg, index)).collect();
    let (packets, map) = encode_layers(cfg, sources.iter().cloned());
    let (ml0_recon, ml1_recon, all_recon) = split_layer_recons(&map);
    LayeredOutput {
        packets,
        sources,
        ml0_recon,
        ml1_recon,
        all_recon,
    }
}

fn decode_with_selection(annexb: &[u8], selection: EmbeddedLayerSelection) -> Vec<u8> {
    decode_with_options(
        annexb,
        &DecodeOptions::default().with_embedded_layer_selection(selection),
    )
}

fn assert_layers_decode(
    annexb: &[u8],
    ml0_recon: &[u8],
    ml1_recon: &[u8],
    all_recon: &[u8],
    label: &str,
) -> (Vec<u8>, Vec<u8>) {
    let ml0_dec = decode_with_selection(annexb, EmbeddedLayerSelection::BASE_ONLY);
    let ml1_dec = decode_with_selection(
        annexb,
        EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(1)),
    );
    let all_dec = decode_with_selection(annexb, EmbeddedLayerSelection::All);
    assert_same_samples(&ml0_dec, ml0_recon, &format!("{label} ML0"));
    assert_same_samples(&ml1_dec, ml1_recon, &format!("{label} ML1"));
    assert_same_samples(&all_dec, all_recon, &format!("{label} ALL"));
    (ml0_dec, ml1_dec)
}

fn strip_enhancement_obus(annexb: &[u8]) -> Vec<u8> {
    let parsed = parse_annex_b_obus_partial(annexb);
    assert!(parsed.error.is_none());
    let mut out = Vec::new();
    let mut prev_end = 0usize;
    for obu in parsed.obus {
        let end = obu.offset.get() as usize + obu.size as usize;
        if obu.header.embedded_layer_id.get() == 0 {
            out.extend_from_slice(&annexb[prev_end..end]);
        }
        prev_end = end;
    }
    out
}

fn luma_psnr(sources: &[SourceFrame], decoded: &[u8], cfg: &Config) -> f64 {
    let (w, h) = (cfg.width as usize, cfg.height as usize);
    let y_samples = w * h;
    let frame_samples = match cfg.chroma {
        PixelFormat::Monochrome => y_samples,
        PixelFormat::Yuv420 => y_samples + (w.div_ceil(2) * h.div_ceil(2)) * 2,
        PixelFormat::Yuv422 => y_samples + (w.div_ceil(2) * h) * 2,
        PixelFormat::Yuv444 => y_samples * 3,
    };
    let bpp = match cfg.bit_depth {
        BitDepth::Eight => 1usize,
        BitDepth::Ten => 2usize,
    };
    let frame_bytes = frame_samples * bpp;
    assert_eq!(decoded.len(), sources.len() * frame_bytes);
    let mut sse = 0.0f64;
    for (src, chunk) in sources.iter().zip(decoded.chunks_exact(frame_bytes)) {
        let y_src = &src.samples()[0];
        for (i, &orig) in y_src.iter().enumerate() {
            let rec = match cfg.bit_depth {
                BitDepth::Eight => u16::from(chunk[i]),
                BitDepth::Ten => u16::from_le_bytes([chunk[i * 2], chunk[i * 2 + 1]]),
            };
            let d = f64::from(orig) - f64::from(rec);
            sse += d * d;
        }
    }
    if sse == 0.0 {
        return f64::INFINITY;
    }
    let peak = f64::from(cfg.bit_depth.max_sample());
    let n = (sources.len() * y_samples) as f64;
    10.0 * (peak * peak * n / sse).log10()
}

fn layered_config(
    chroma: PixelFormat,
    bit_depth: BitDepth,
    layer_records: u8,
    threads: usize,
) -> Config {
    let mut cfg = config(72, 40, bit_depth, 6, 150);
    cfg.chroma = chroma;
    cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    cfg.threads = ThreadCount::from(threads);
    cfg.embedded_layers = 2;
    if layer_records > 0 {
        cfg.preset_overrides
            .push(("layer_records".to_owned(), layer_records.to_string()));
    }
    cfg
}

fn assert_embedded_headers(packets: &[Packet], ops_enabled: bool) {
    let mut key_count = 0usize;
    let mut ml1_frame_count = 0usize;
    for packet in packets {
        let parsed = parse_annex_b_obus_partial(&packet.data);
        assert!(parsed.error.is_none(), "parse error: {:?}", parsed.error);
        let is_key = parsed
            .obus
            .iter()
            .any(|o| o.header.obu_type == ObuType::ClosedLoopKey);
        let ml1_frames: Vec<_> = parsed
            .obus
            .iter()
            .filter(|o| o.header.embedded_layer_id.get() == 1 && o.header.obu_type.is_tile_group())
            .collect();
        assert_eq!(ml1_frames.len(), 1, "each TU must carry one ML1 frame");
        assert!(ml1_frames[0].header.has_header_extension);
        assert_eq!(ml1_frames[0].header.extended_layer_id.get(), 0);
        ml1_frame_count += 1;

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
        let seq_pos = if ops_enabled {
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
        } else {
            assert_eq!(
                &types[..3],
                &[
                    ObuType::TemporalDelimiter,
                    ObuType::LayerConfigurationRecord,
                    ObuType::SequenceHeader,
                ]
            );
            2
        };

        let seq_obu = &parsed.obus[seq_pos];
        let mut r = BitReader::new(seq_obu.payload, seq_obu.payload_offset());
        let seq = parse_sequence_header(&mut r).unwrap();
        assert_eq!(seq.general.seq_lcr_id.get(), 1);
        assert_eq!(seq.general.max_mlayer_id.get(), 1);
        assert_eq!(seq.general.seq_max_mlayer_count.get(), 2);
        assert_ne!(seq.general.seq_profile_idc, ProfileIdc::Main420Ip0);

        let lcr_obu = &parsed.obus[1];
        let mut r = BitReader::new(lcr_obu.payload, lcr_obu.payload_offset());
        let lcr = parse_layer_config_record(&mut r, lcr_obu.header.extended_layer_id).unwrap();
        finish_obu_payload(&mut r, lcr_obu.payload, true).unwrap();
        let LayerConfigurationRecord::Local(local) = lcr else {
            panic!("expected local LCR");
        };
        assert_eq!(local.seq_ptl_info.unwrap().max_mlayer_count, 2);
        let embedded = local
            .xlayer_info
            .embedded_layer_info
            .expect("local LCR must carry embedded_layer_info");
        assert_eq!(embedded.mlayer_map, 0b11);
        assert_eq!(embedded.layers.len(), 2);
        assert_eq!(embedded.layers[0].mlayer_index, 0);
        assert_eq!(embedded.layers[1].mlayer_index, 1);

        if ops_enabled {
            let ops_obu = &parsed.obus[2];
            let mut r = BitReader::new(ops_obu.payload, ops_obu.payload_offset());
            let ops = parse_operating_point_set(&mut r, ops_obu.header.extended_layer_id).unwrap();
            finish_obu_payload(&mut r, ops_obu.payload, true).unwrap();
            assert_eq!(ops.ops_cnt, 2);
            let op0 = &ops.payloads[0].xlayer_entries[0];
            assert_eq!(op0.ptl_info.as_ref().unwrap().mlayer_count, 1);
            assert!(matches!(
                op0.mlayer,
                OpsMlayerSource::Explicit(ref m) if m.mlayer_map == 0b01
            ));
            let op1 = &ops.payloads[1].xlayer_entries[0];
            assert_eq!(op1.ptl_info.as_ref().unwrap().mlayer_count, 2);
            assert!(matches!(
                op1.mlayer,
                OpsMlayerSource::Explicit(ref m) if m.mlayer_map == 0b11
            ));
            assert_eq!(
                op1.ptl_info.as_ref().unwrap().tier_flag,
                seq.general.seq_tier == Tier::High
            );
        }
    }
    assert!(key_count >= 2, "expected multiple key frames");
    assert_eq!(ml1_frame_count, packets.len());
}

/// Config validation accepts `embedded_layers` in `1..=2`, upgrades default
/// 4:2:0 profile to IOP 1+, and refuses unsupported combinations cleanly.
#[test]
fn embedded_layers_config_validation() {
    for bad in [0u8, 3u8, 8u8] {
        let mut cfg = config(72, 40, BitDepth::Eight, 6, 150);
        cfg.embedded_layers = bad;
        assert!(matches!(
            cfg.validate(),
            Err(Error::InvalidEmbeddedLayers { count }) if count == bad
        ));
    }

    let mut base = config(72, 40, BitDepth::Eight, 6, 150);
    base.embedded_layers = 2;
    assert!(base.validate().is_ok());
    base.profile = Some(ProfileIdc::Main420Ip1);
    assert!(base.validate().is_ok());

    let mut p0 = config(72, 40, BitDepth::Eight, 6, 150);
    p0.embedded_layers = 2;
    p0.profile = Some(ProfileIdc::Main420Ip0);
    assert!(matches!(
        p0.validate(),
        Err(Error::EmbeddedLayersWith { .. })
    ));

    let mut still = config(72, 40, BitDepth::Eight, 6, 150);
    still.embedded_layers = 2;
    still.single_picture = true;
    assert!(still.validate().is_err());

    let mut lossless = config(72, 40, BitDepth::Eight, 6, 150);
    lossless.embedded_layers = 2;
    lossless.rate_control = RateControlMode::ConstantQp { qp: 0 };
    assert!(matches!(
        lossless.validate(),
        Err(Error::EmbeddedLayersWith { .. })
    ));

    let mut dm = config(72, 40, BitDepth::Eight, 6, 150);
    dm.embedded_layers = 2;
    dm.content.timing_info = true;
    dm.decoder_model = true;
    dm.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 500,
        buffer_ms: 500,
        initial_ms: 250,
    };
    assert!(matches!(
        dm.validate(),
        Err(Error::EmbeddedLayersWith { .. })
    ));

    for overrides in [
        &[("open_loop_key", "1")][..],
        &[("switch_frames", "1")][..],
        &[("sef_repeat", "true")][..],
        &[("implicit_output", "true"), ("max_tlayer_id", "1")][..],
        &[
            ("mini_gop_size", "1"),
            ("bitrate_mini_gop_size", "1"),
            ("num_ref_frames", "1"),
        ][..],
    ] {
        let mut cfg = config(72, 40, BitDepth::Eight, 6, 150);
        cfg.embedded_layers = 2;
        for &(key, val) in overrides {
            cfg.preset_overrides.push((key.to_owned(), val.to_owned()));
        }
        assert!(
            matches!(cfg.validate(), Err(Error::EmbeddedLayersWith { .. })),
            "expected EmbeddedLayersWith refusal for {overrides:?}, got {:?}",
            cfg.validate()
        );
    }
}

/// `GopPlanner` with 2 embedded layers emits ascending `(ML0, ML1)` pairs per
/// TU sharing `display_index` and `order_hint`, using disjoint DPB slot pools.
#[test]
fn embedded_layers_gop_uses_disjoint_slot_pools() {
    let mut planner = GopPlanner::new(core::num::NonZeroU32::new(4).unwrap(), 1)
        .with_ref_slots(8)
        .with_embedded_layers(2);
    let mut steps = Vec::new();
    for _ in 0..6 {
        steps.extend(planner.plan(1).unwrap());
    }
    assert_eq!(steps.len(), 12);
    for (tu, pair) in steps.chunks_exact(2).enumerate() {
        let [GopStep::Code(ml0), GopStep::Code(ml1)] = pair else {
            panic!("expected coded ML0+ML1 pair");
        };
        assert_eq!(ml0.mlayer, EmbeddedLayerId::BASE);
        assert_eq!(ml1.mlayer, EmbeddedLayerId::from_bits(1));
        assert_eq!(ml0.display_index, tu as u64);
        assert_eq!(ml1.display_index, tu as u64);
        assert_eq!(ml0.order_hint, ml1.order_hint);
        assert!(ml0.opens_temporal_unit && !ml0.closes_temporal_unit);
        assert!(!ml1.opens_temporal_unit && ml1.closes_temporal_unit);
        assert_eq!(ml0.refresh_frame_flags & 0xF0, 0, "ML0 must stay in 0..4");
        assert_ne!(
            ml0.refresh_frame_flags & 0x0F,
            0,
            "ML0 must refresh in 0..4"
        );
        assert_eq!(ml1.refresh_frame_flags & 0x0F, 0, "ML1 must stay in 4..8");
        assert_ne!(
            ml1.refresh_frame_flags & 0xF0,
            0,
            "ML1 must refresh in 4..8"
        );
        if tu % 4 == 0 {
            assert_eq!(ml0.frame_type, FrameType::Key);
            assert_eq!(ml1.frame_type, FrameType::Inter);
            assert_eq!(ml0.refresh_frame_flags, 1);
            assert_eq!(ml1.primary_slot, Some(0));
        }
    }
}

/// 2-layer embedded streams decode identically to encoder recon for ML0-only,
/// ML1-only, and all-layers across 4:2:0/4:4:4 and 8/10-bit with all loop
/// filters active, improve PSNR on ML1, match across 1/2/8 threads, and carry
/// per-layer metadata, frame hashes, and local OPS operating points.
#[test]
fn embedded_layers_streams_decode_and_improve_quality() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 0u8),
        (PixelFormat::Yuv420, BitDepth::Ten, 0u8),
        (PixelFormat::Yuv444, BitDepth::Eight, 0u8),
        (PixelFormat::Yuv444, BitDepth::Ten, 2u8),
    ];
    each_case(cases, |(chroma, bit_depth, layer_records)| {
        let cfg = layered_config(chroma, bit_depth, layer_records, 1);
        let out = encode_layered(&cfg, FRAMES);
        assert_embedded_headers(&out.packets, layer_records == 2);

        let annexb: Vec<u8> = out.packets.iter().flat_map(|p| p.data.clone()).collect();
        let label = format!("{chroma:?} {bit_depth:?} lcr={layer_records}");
        let (ml0_dec, ml1_dec) = assert_layers_decode(
            &annexb,
            &out.ml0_recon,
            &out.ml1_recon,
            &out.all_recon,
            &label,
        );

        let stripped = strip_enhancement_obus(&annexb);
        assert!(
            stripped.len() < annexb.len(),
            "{label}: ML1 must add bitstream bytes"
        );
        let stripped_dec = decode(&stripped);
        assert_same_samples(&stripped_dec, &out.ml0_recon, &format!("{label} stripped"));

        let psnr_ml0 = luma_psnr(&out.sources, &ml0_dec, &cfg);
        let psnr_ml1 = luma_psnr(&out.sources, &ml1_dec, &cfg);
        assert!(
            psnr_ml1 > psnr_ml0,
            "{label}: ML1 PSNR ({psnr_ml1:.2} dB) must exceed ML0 ({psnr_ml0:.2} dB)"
        );

        if layer_records == 2 {
            assert_same_samples(
                &decode_local_op(&annexb, 0),
                &out.ml0_recon,
                &format!("{label} local:0:0:0"),
            );
            assert_same_samples(
                &decode_local_op(&annexb, 1),
                &out.all_recon,
                &format!("{label} local:0:0:1"),
            );
        }

        if chroma == PixelFormat::Yuv420 && bit_depth == BitDepth::Eight {
            for threads in [2, 8] {
                let other_cfg = layered_config(chroma, bit_depth, layer_records, threads);
                let other: Vec<u8> = encode_layered(&other_cfg, FRAMES)
                    .packets
                    .iter()
                    .flat_map(|p| p.data.clone())
                    .collect();
                assert!(
                    other == annexb,
                    "embedded_layers=2 must match on {threads} threads"
                );
            }
        }
    });
}

/// Per-frame metadata and MD5 frame hashes on ML1 carry `obu_mlayer_id = 1`
/// and decode cleanly under both base-only and all-layers selection.
#[test]
fn embedded_layers_metadata_and_frame_hash_tag_mlayer() {
    let mut cfg = layered_config(PixelFormat::Yuv420, BitDepth::Eight, 2, 1);
    cfg.frame_metadata.decoded_frame_hash = Some(FrameHash::Frame);
    cfg.frame_metadata.scan_type = true;
    let out = encode_layered(&cfg, 4);
    let annexb: Vec<u8> = out.packets.iter().flat_map(|p| p.data.clone()).collect();
    let parsed = parse_annex_b_obus_partial(&annexb);
    assert!(parsed.error.is_none());
    let ml1_meta = parsed
        .obus
        .iter()
        .filter(|o| {
            matches!(
                o.header.obu_type,
                ObuType::MetadataShort | ObuType::MetadataGroup
            ) && o.header.embedded_layer_id.get() == 1
        })
        .count();
    assert!(
        ml1_meta >= 4,
        "expected ML1 per-frame metadata/hash OBUs, got {ml1_meta}"
    );
    assert_same_samples(
        &decode_with_selection(&annexb, EmbeddedLayerSelection::BASE_ONLY),
        &out.ml0_recon,
        "meta+hash ML0",
    );
    assert_same_samples(
        &decode_with_selection(&annexb, EmbeddedLayerSelection::All),
        &out.all_recon,
        "meta+hash ALL",
    );
}

/// AVM decodes raw Annex B `.obu` embedded-layer streams with `--all-layers`,
/// ML0-only stripped sub-bitstreams, and `--select-local-ops=0,0,{0,1}`
/// byte-for-byte equal to both `splot decode` and encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_embedded_layers_annexb_and_stripped_ml0() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, tag) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "ml2-420-8b"),
        (PixelFormat::Yuv444, BitDepth::Ten, "ml2-444-10b"),
    ] {
        let cfg = layered_config(chroma, bit_depth, 2, 1);
        let out = encode_layered(&cfg, FRAMES);
        let annexb: Vec<u8> = out.packets.iter().flat_map(|p| p.data.clone()).collect();

        let splot_all = decode_with_selection(&annexb, EmbeddedLayerSelection::All);
        let avm_all = avm_decode_annexb(&avmdec, &annexb, bit_depth, tag, &["--all-layers"]);
        assert_same_samples(
            &splot_all,
            &out.all_recon,
            &format!("{tag}: splot all vs recon"),
        );
        assert_same_samples(
            &avm_all,
            &out.all_recon,
            &format!("{tag}: avm all vs recon"),
        );
        assert_same_samples(
            &avm_all,
            &splot_all,
            &format!("{tag}: avm all vs splot all"),
        );

        let stripped = strip_enhancement_obus(&annexb);
        let splot_ml0 = decode_with_selection(&annexb, EmbeddedLayerSelection::BASE_ONLY);
        let avm_stripped =
            avm_decode_annexb(&avmdec, &stripped, bit_depth, &format!("{tag}-ml0"), &[]);
        assert_same_samples(
            &avm_stripped,
            &out.ml0_recon,
            &format!("{tag}: avm stripped vs recon"),
        );
        assert_same_samples(
            &avm_stripped,
            &splot_ml0,
            &format!("{tag}: avm stripped vs splot ml0"),
        );

        let avm_op0 = avm_decode_annexb(
            &avmdec,
            &annexb,
            bit_depth,
            &format!("{tag}-op0"),
            &["--select-local-ops=0,0,0"],
        );
        assert_same_samples(
            &avm_op0,
            &out.ml0_recon,
            &format!("{tag}: avm op0 vs recon"),
        );

        let avm_op1 = avm_decode_annexb(
            &avmdec,
            &annexb,
            bit_depth,
            &format!("{tag}-op1"),
            &["--all-layers", "--select-local-ops=0,0,1"],
        );
        assert_same_samples(
            &avm_op1,
            &out.all_recon,
            &format!("{tag}: avm op1 vs recon"),
        );
    }
}

/// When rate control recodes a base-layer frame coarser via `fit_room`, the
/// enhancement layer of the same temporal unit derives its `base_q_idx` from
/// the recoded base qindex rather than the stale planned qindex, decodes
/// cleanly, and is identical across thread counts.
#[test]
fn embedded_layer_enhancement_qindex_tracks_base_recode() {
    let cases = [
        (
            "capped-crf",
            RateControlMode::CappedCrf {
                crf: 15,
                max_bitrate_kbps: 60,
                buffer_ms: 500,
                initial_ms: 250,
            },
        ),
        (
            "cbr",
            RateControlMode::Cbr {
                bitrate_kbps: 40,
                buffer_ms: 200,
                initial_ms: 100,
            },
        ),
    ];
    for (label, mode) in cases {
        let mut cfg = Config::new(192, 128);
        cfg.preset = Preset::new(9).unwrap();
        cfg.rate_control = mode;
        cfg.embedded_layers = 2;
        cfg.threads = ThreadCount::from(1);
        let sizes = cfg.plane_sizes().unwrap();
        let sources: Vec<_> = (0..4u64)
            .map(|index| {
                let planes = core::array::from_fn(|p| {
                    let count = (sizes[p].width() * sizes[p].height()) as u32;
                    (0..count)
                        .map(|i| {
                            let mix = i
                                .wrapping_add((index as u32).wrapping_mul(7919))
                                .wrapping_mul(2_654_435_761);
                            64 + (mix >> 25) as u16
                        })
                        .collect()
                });
                SourceFrame::new(&cfg, index, planes).unwrap()
            })
            .collect();

        let (packets, map, attempts) = encode_layers_with_attempts(&cfg, sources.iter().cloned());
        let mut by_layer: std::collections::BTreeMap<(u64, u8), Vec<u16>> =
            std::collections::BTreeMap::new();
        for (display, layer, qp) in attempts {
            by_layer.entry((display, layer)).or_default().push(qp);
        }

        let annexb: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
        let coded_q: Vec<(u8, u16)> = coded_frame_headers(&annexb)
            .into_iter()
            .map(|(header, core)| {
                (
                    header.embedded_layer_id.get(),
                    u16::try_from(core.quantization_params.unwrap().base_q_idx).unwrap(),
                )
            })
            .collect();
        assert_eq!(coded_q.len(), packets.len() * 2, "{label}");
        let mut verified_recode = false;
        for (tu, (pkt, pair)) in packets.iter().zip(coded_q.chunks_exact(2)).enumerate() {
            let [(0, ml0_q), (1, ml1_q)] = *pair else {
                panic!("{label} TU {tu}: expected (ML0, ML1) pair, got {pair:?}");
            };
            assert_eq!(pkt.stats.len(), 2, "{label} TU {tu}");
            // Every frame has TCQ, whose step is not in the planned quantizer
            // and not in the key frame.
            let coded = [ml0_q, ml1_q];
            let [ml0_q, ml1_q] = [0, 1].map(|layer| pkt.stats[layer].qp);
            let step = |key| if key { 0 } else { TCQ_QINDEX_OFFSET };
            let with_tcq =
                [(ml0_q, tu == 0), (ml1_q, false)].map(|(q, key)| (q + step(key)).min(255));
            assert_eq!(coded, with_tcq, "{label} TU {tu}");
            let ml0_tries = &by_layer[&(tu as u64, 0)];
            let ml1_tries = &by_layer[&(tu as u64, 1)];
            assert_eq!(*ml0_tries.last().unwrap(), ml0_q, "{label} TU {tu}");
            let expected_ml1 = ml0_q.saturating_sub((ml0_q / 4).clamp(1, 24)).max(1);
            assert_eq!(
                ml1_tries[0], expected_ml1,
                "{label} TU {tu}: ML0 tries={ml0_tries:?} -> expected initial ML1 {expected_ml1}, got {}",
                ml1_tries[0]
            );
            if ml1_tries.len() == 1 {
                assert_eq!(ml1_q, expected_ml1, "{label} TU {tu}: coded ML1 base_q_idx");
            }
            if ml0_tries.len() > 1 {
                let planned_q = ml0_tries[0];
                assert!(
                    ml0_q > planned_q,
                    "{label} TU {tu}: recode must coarsen ML0"
                );
                let stale_ml1 = planned_q
                    .saturating_sub((planned_q / 4).clamp(1, 24))
                    .max(1);
                if expected_ml1 != stale_ml1 {
                    verified_recode = true;
                }
            }
        }
        assert!(
            verified_recode,
            "{label}: test must trigger a base-layer fit_room recode that shifts ML1 qindex: {by_layer:?}"
        );

        let (ml0_recon, ml1_recon, all_recon) = split_layer_recons(&map);
        assert_layers_decode(
            &annexb,
            &ml0_recon,
            &ml1_recon,
            &all_recon,
            &format!("{label} recode"),
        );

        let mut cfg4 = cfg;
        cfg4.threads = ThreadCount::from(4);
        let (packets4, _) = encode_layers(&cfg4, sources);
        let bytes4: Vec<u8> = packets4.iter().flat_map(|p| p.data.clone()).collect();
        assert!(
            bytes4 == annexb,
            "{label}: embedded_layers=2 recode must match on 4 threads"
        );
    }
}
