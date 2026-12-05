// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::FrameHash;
use crate::test_support::avm_decode_with_args;
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::atlas_segment::{
    AtlasModeInfo, AtlasSegmentMode, parse_scoped_atlas_segment,
};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record,
};
use splot_core::headers::operating_point_set::parse_operating_point_set;
use splot_core::obu::finish_obu_payload;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};
use splot_decode::{
    DecodeContext, DecodeOptions, DecodeRuntimeConfig, EmbeddedLayerSelection,
    ExtendedLayerSelection,
};
use splot_parallel::ThreadCount;

fn panning_source(cfg: &Config, index: u32) -> SourceFrame {
    let max = cfg.bit_depth.max_sample() as f64;
    let sizes = cfg.plane_sizes().unwrap();
    let shift = f64::from(index) * 3.0;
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
                    + 0.15 * (v * (1.5 * core::f64::consts::TAU) + f64::from(index) * 0.2).cos();
                (wave.clamp(0.05, 0.95) * max).round() as u16
            })
            .collect()
    });
    SourceFrame::new(cfg, u64::from(index), planes).unwrap()
}

struct Recording {
    coder: IntraFrameCoder,
    bit_depth: BitDepth,
    recons: Arc<Mutex<BTreeMap<u64, Vec<u8>>>>,
}

impl FrameCoder for Recording {
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        let coded = self.coder.encode_wave(wave)?;
        for ((_, plan, _), frame) in wave.iter().zip(&coded) {
            if plan.mlayer == EmbeddedLayerId::BASE {
                let bytes = recon_bytes(frame, self.bit_depth);
                self.recons
                    .lock()
                    .unwrap()
                    .insert(plan.display_index, bytes);
            }
        }
        Ok(coded)
    }
    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        self.coder.commit(frame)
    }
    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        self.coder.start_wave(first)
    }
    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: gop::ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        self.coder
            .show_existing_frame(slot, order_hint, flags, display_index)
    }
    fn set_block_importance(&mut self, importance: crate::tpl::BlockImportance) {
        self.coder.set_block_importance(importance);
    }
    fn pool(&self) -> Option<splot_parallel::WorkerPool> {
        self.coder.pool()
    }
    fn set_open_loop_motion(&mut self, motion: crate::lookahead::OpenLoopMotion) {
        self.coder.set_open_loop_motion(motion);
    }
    fn start_sequence(
        &mut self,
        first: &SourceFrame,
        original: Option<&SourceFrame>,
    ) -> Result<()> {
        self.coder.start_sequence(first, original)
    }
    fn start_grain_wave(&mut self) {
        self.coder.start_grain_wave();
    }
    fn prepare_frame_grain(
        &mut self,
        source: &SourceFrame,
        original: Option<&SourceFrame>,
        plan: &GopFrame,
    ) -> Result<()> {
        self.coder.prepare_frame_grain(source, original, plan)
    }
    fn prepare_sef_grain(
        &mut self,
        source: &SourceFrame,
        original: Option<&SourceFrame>,
        slot: u32,
        leading: bool,
    ) -> Result<()> {
        self.coder
            .prepare_sef_grain(source, original, slot, leading)
    }
    fn set_decision_trace(&mut self, spec: Option<crate::trace::FrameSpec>) {
        self.coder.set_decision_trace(spec);
    }
}

fn encode_and_record(cfg: &Config, frames: u32) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut cfg = cfg.clone();
    if cfg.threads == ThreadCount::Auto {
        cfg.threads = ThreadCount::from(1);
    }
    let recons: Arc<Mutex<BTreeMap<u64, Vec<u8>>>> = Arc::default();
    let coder = Recording {
        coder: IntraFrameCoder::new(&cfg).unwrap(),
        bit_depth: cfg.bit_depth,
        recons: Arc::clone(&recons),
    };
    let mut encoder = Encoder::with_coder(cfg.clone(), Box::new(coder)).unwrap();
    let mut units = Vec::new();
    for i in 0..frames {
        encoder.send_frame(panning_source(&cfg, i)).unwrap();
        while let Some(pkt) = encoder.receive_packet().unwrap() {
            units.push(pkt.data);
        }
    }
    encoder.flush().unwrap();
    while let Some(pkt) = encoder.receive_packet().unwrap() {
        units.push(pkt.data);
    }
    let recon: Vec<u8> = recons
        .lock()
        .unwrap()
        .values()
        .flat_map(|v| v.iter().copied())
        .collect();
    (units, recon)
}

fn decode_selected(
    annexb: &[u8],
    xlayer: ExtendedLayerSelection,
    mlayer: EmbeddedLayerSelection,
) -> std::result::Result<Vec<u8>, splot_decode::DecodeError> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1))).unwrap();
    let mut out = Vec::new();
    let opts = DecodeOptions::default()
        .with_extended_layer_selection(xlayer)
        .with_embedded_layer_selection(mlayer);
    ctx.decode_raw_bytes(annexb, opts, &mut out)?;
    Ok(out)
}

#[test]
fn extended_layer_and_atlas_config_validation() {
    let mut cfg = Config::new(64, 64);
    for id in [0u8, 1, 3, 7, 30] {
        cfg.extended_layer = id;
        assert!(cfg.validate().is_ok(), "xlayer {id} should validate");
    }
    for bad in [31u8, 32, 255] {
        cfg.extended_layer = bad;
        assert!(matches!(
            cfg.validate(),
            Err(Error::InvalidExtendedLayer { id }) if id == bad
        ));
    }

    let mut sp_xl = Config::new(64, 64);
    sp_xl.single_picture = true;
    sp_xl.extended_layer = 3;
    assert!(matches!(
        sp_xl.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut sp_atlas = Config::new(64, 64);
    sp_atlas.single_picture = true;
    sp_atlas.atlas = true;
    assert!(matches!(
        sp_atlas.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut both = Config::new(64, 64);
    both.extended_layer = 3;
    both.atlas = true;
    assert!(matches!(both.validate(), Err(Error::AtlasWith { .. })));

    let mut fp_xl = Config::new(64, 64);
    fp_xl.extended_layer = 7;
    let first = fp_xl.first_pass_config().unwrap();
    assert_eq!(first.extended_layer, 0);
    assert!(!first.atlas);
    assert!(first.validate().is_ok());

    let mut fp_atlas = Config::new(64, 64);
    fp_atlas.atlas = true;
    let first = fp_atlas.first_pass_config().unwrap();
    assert_eq!(first.extended_layer, 0);
    assert!(!first.atlas);
    assert!(first.validate().is_ok());
}

#[test]
fn extended_layer_streams_tag_every_celu_obu_and_decode_exact() {
    let frames = 6u32;
    for (name, xid, chroma, bit_depth, embedded_layers, cbr_padding) in [
        (
            "xl3-420-8b",
            3u8,
            PixelFormat::Yuv420,
            BitDepth::Eight,
            1u8,
            false,
        ),
        (
            "xl7-444-10b",
            7,
            PixelFormat::Yuv444,
            BitDepth::Ten,
            1,
            false,
        ),
        (
            "xl3-embedded2",
            3,
            PixelFormat::Yuv420,
            BitDepth::Eight,
            2,
            false,
        ),
        (
            "xl5-cbr-pad",
            5,
            PixelFormat::Yuv420,
            BitDepth::Eight,
            1,
            true,
        ),
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.preset = Preset::new(10).unwrap();
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        cfg.extended_layer = xid;
        cfg.embedded_layers = embedded_layers;
        cfg.multi_frame_header = true;
        cfg.frame_metadata.decoded_frame_hash = Some(FrameHash::Frame);
        cfg.preset_overrides
            .push(("layer_records".to_owned(), "2".to_owned()));
        if cbr_padding {
            cfg.rate_control = RateControlMode::Cbr {
                bitrate_kbps: 2000,
                buffer_ms: 100,
                initial_ms: 80,
            };
            cfg.cbr_padding = true;
        } else {
            cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        }
        let (units, recon) = encode_and_record(&cfg, frames);
        let annexb: Vec<u8> = units.iter().flatten().copied().collect();
        let parsed = parse_annex_b_obus_partial(&annexb);
        assert!(parsed.error.is_none(), "{name}: {:?}", parsed.error);

        let xlayer = ExtendedLayerId::from_bits(xid);
        let mut saw_seq = 0usize;
        let mut saw_lcr = 0usize;
        let mut saw_ops = 0usize;
        let mut saw_mfh = 0usize;
        let mut saw_inter = 0usize;
        let mut saw_padding = 0usize;
        for obu in &parsed.obus {
            if obu.header.obu_type == ObuType::TemporalDelimiter {
                assert!(!obu.header.has_header_extension, "{name}: TD ext");
                assert_eq!(obu.header.extended_layer_id, GLOBAL_XLAYER_ID, "{name}: TD");
                continue;
            }
            assert!(
                obu.header.has_header_extension,
                "{name}: {:?} must carry extension",
                obu.header.obu_type
            );
            assert_eq!(obu.header.header_size_bytes, 2, "{name}");
            assert_eq!(
                obu.header.extended_layer_id, xlayer,
                "{name}: {:?} xlayer mismatch",
                obu.header.obu_type
            );
            match obu.header.obu_type {
                ObuType::SequenceHeader => saw_seq += 1,
                ObuType::LayerConfigurationRecord => {
                    saw_lcr += 1;
                    let mut r = BitReader::new(obu.payload, obu.payload_offset());
                    let LayerConfigurationRecord::Local(local) =
                        parse_layer_config_record(&mut r, xlayer).unwrap()
                    else {
                        panic!("{name}: expected local LCR");
                    };
                    finish_obu_payload(&mut r, obu.payload, true).unwrap();
                    assert_eq!(local.xlayer_id, xid);
                }
                ObuType::OperatingPointSet => {
                    saw_ops += 1;
                    let mut r = BitReader::new(obu.payload, obu.payload_offset());
                    let ops = parse_operating_point_set(&mut r, xlayer).unwrap();
                    finish_obu_payload(&mut r, obu.payload, true).unwrap();
                    assert_eq!(ops.xlayer_id, xlayer);
                }
                ObuType::MultiFrameHeader => saw_mfh += 1,
                ObuType::RegularTileGroup => saw_inter += 1,
                ObuType::Padding => saw_padding += 1,
                _ => {}
            }
        }
        assert_eq!(saw_seq, 2, "{name}: 2 key TUs");
        assert_eq!(saw_lcr, 2, "{name}: 2 local LCRs");
        assert_eq!(saw_ops, 2, "{name}: 2 local OPSs");
        assert_eq!(saw_mfh, 2, "{name}: 2 MFHs");
        assert!(saw_inter > 0, "{name}: must code inter frames");
        if cbr_padding {
            assert!(
                saw_padding > 0,
                "{name}: CBR padding must emit at least one OBU_PADDING"
            );
        }

        let decoded = decode_selected(
            &annexb,
            ExtendedLayerSelection::Target(xlayer),
            EmbeddedLayerSelection::BASE_ONLY,
        )
        .unwrap();
        assert_same_samples(&decoded, &recon, name);

        assert!(
            decode_selected(
                &annexb,
                ExtendedLayerSelection::Target(ExtendedLayerId::BASE),
                EmbeddedLayerSelection::BASE_ONLY,
            )
            .is_err(),
            "{name}: xlayer 0 must be absent"
        );

        if xid == 3 && embedded_layers == 1 {
            for threads in [2usize, 8] {
                let mut tcfg = cfg.clone();
                tcfg.threads = ThreadCount::from(threads);
                let (tunits, _) = encode_and_record(&tcfg, frames);
                assert_eq!(tunits, units, "{name}: {threads} threads must match");
            }
        }
    }
}

#[test]
fn single_atlas_streams_emit_global_atlas_and_decode_exact() {
    let frames = 6u32;
    for (name, width, height, chroma, bit_depth, layer_records) in [
        (
            "atlas-420-8b",
            64u32,
            64u32,
            PixelFormat::Yuv420,
            BitDepth::Eight,
            0u8,
        ),
        (
            "atlas-444-10b-lcr",
            80,
            48,
            PixelFormat::Yuv444,
            BitDepth::Ten,
            2,
        ),
    ] {
        let mut cfg = Config::new(width, height);
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.preset = Preset::new(10).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        cfg.atlas = true;
        if layer_records > 0 {
            cfg.preset_overrides
                .push(("layer_records".to_owned(), layer_records.to_string()));
        }
        let (units, recon) = encode_and_record(&cfg, frames);
        let annexb: Vec<u8> = units.iter().flatten().copied().collect();
        let parsed = parse_annex_b_obus_partial(&annexb);
        assert!(parsed.error.is_none(), "{name}: {:?}", parsed.error);

        let mut atlas_count = 0usize;
        for (i, obu) in parsed.obus.iter().enumerate() {
            if obu.header.obu_type != ObuType::AtlasSegment {
                continue;
            }
            atlas_count += 1;
            assert!(obu.header.has_header_extension, "{name}");
            assert_eq!(obu.header.header_size_bytes, 2, "{name}");
            assert_eq!(obu.header.extended_layer_id, GLOBAL_XLAYER_ID, "{name}");
            assert_eq!(obu.header.embedded_layer_id, EmbeddedLayerId::BASE);
            assert_eq!(obu.header.temporal_layer_id, TemporalLayerId::BASE);
            assert_eq!(
                parsed.obus[i - 1].header.obu_type,
                ObuType::TemporalDelimiter,
                "{name}: global atlas must immediately follow TD (§ 7.3.7)"
            );
            let next_type = parsed.obus[i + 1].header.obu_type;
            let expected_next = if layer_records > 0 {
                ObuType::LayerConfigurationRecord
            } else {
                ObuType::SequenceHeader
            };
            assert_eq!(next_type, expected_next, "{name}: atlas must precede CELU");

            let mut r = BitReader::new(obu.payload, obu.payload_offset());
            let atlas = parse_scoped_atlas_segment(&mut r, GLOBAL_XLAYER_ID).unwrap();
            finish_obu_payload(&mut r, obu.payload, true).unwrap();
            assert_eq!(atlas.atlas_segment_id, 0);
            assert_eq!(atlas.mode, AtlasSegmentMode::Single);
            assert_eq!(atlas.num_segments, 1);
            let AtlasModeInfo::Single(single) = atlas.mode_info else {
                panic!("{name}: expected SINGLE_ATLAS");
            };
            assert_eq!(single.nominal_width_minus_1, width - 1);
            assert_eq!(single.nominal_height_minus_1, height - 1);
            assert!(!atlas.label.signaled_atlas_segment_ids);
            assert_eq!(atlas.label.segment_ids, vec![0]);
        }
        assert_eq!(atlas_count, 2, "{name}: 2 key TUs must emit 2 atlas OBUs");

        let decoded = decode(&annexb);
        assert_same_samples(&decoded, &recon, name);

        if layer_records == 0 {
            for threads in [2usize, 8] {
                let mut tcfg = cfg.clone();
                tcfg.threads = ThreadCount::from(threads);
                let (tunits, _) = encode_and_record(&tcfg, frames);
                assert_eq!(tunits, units, "{name}: {threads} threads must match");
            }
        }
    }
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER=<avm>/build/avmdec"]
fn avm_decodes_extended_layer_and_single_atlas_streams() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let frames = 6u32;

    for (name, xid, chroma, bit_depth) in [
        ("avm-xl3-420-8b", 3u8, PixelFormat::Yuv420, BitDepth::Eight),
        ("avm-xl7-444-10b", 7, PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.preset = Preset::new(10).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        cfg.extended_layer = xid;
        cfg.preset_overrides
            .push(("layer_records".to_owned(), "2".to_owned()));
        let (units, recon) = encode_and_record(&cfg, frames);
        let annexb: Vec<u8> = units.iter().flatten().copied().collect();
        let splot_out = decode_selected(
            &annexb,
            ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(xid)),
            EmbeddedLayerSelection::BASE_ONLY,
        )
        .unwrap();
        assert_same_samples(&splot_out, &recon, name);
        let avm_out = avm_decode_with_args(
            &avmdec,
            &units,
            (cfg.width, cfg.height),
            bit_depth,
            name,
            &["--all-layers"],
        );
        assert_same_samples(&avm_out, &recon, name);
    }

    let mut cfg_ml = Config::new(64, 64);
    cfg_ml.preset = Preset::new(10).unwrap();
    cfg_ml.rate_control = RateControlMode::ConstantQp { qp: 100 };
    cfg_ml.keyint = core::num::NonZeroU32::new(3).unwrap();
    cfg_ml.extended_layer = 3;
    cfg_ml.embedded_layers = 2;
    cfg_ml
        .preset_overrides
        .push(("layer_records".to_owned(), "2".to_owned()));
    let (units_ml, recon_ml0) = encode_and_record(&cfg_ml, frames);
    let annexb_ml: Vec<u8> = units_ml.iter().flatten().copied().collect();
    let splot_ml0 = decode_selected(
        &annexb_ml,
        ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(3)),
        EmbeddedLayerSelection::BASE_ONLY,
    )
    .unwrap();
    assert_same_samples(&splot_ml0, &recon_ml0, "avm-xl3-ml2-ml0");
    let splot_all = decode_selected(
        &annexb_ml,
        ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(3)),
        EmbeddedLayerSelection::All,
    )
    .unwrap();
    let avm_op0 = avm_decode_with_args(
        &avmdec,
        &units_ml,
        (cfg_ml.width, cfg_ml.height),
        BitDepth::Eight,
        "avm-xl3-ml2-op0",
        &["--select-local-ops=3,0,0"],
    );
    assert_same_samples(&avm_op0, &recon_ml0, "avm-xl3-ml2-op0");
    let avm_all = avm_decode_with_args(
        &avmdec,
        &units_ml,
        (cfg_ml.width, cfg_ml.height),
        BitDepth::Eight,
        "avm-xl3-ml2-all",
        &["--all-layers"],
    );
    assert_same_samples(&avm_all, &splot_all, "avm-xl3-ml2-all");

    for (name, chroma, bit_depth, layer_records) in [
        (
            "avm-atlas-420-8b",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            0u8,
        ),
        (
            "avm-atlas-444-10b-lcr",
            PixelFormat::Yuv444,
            BitDepth::Ten,
            2,
        ),
    ] {
        let mut cfg = Config::new(64, 64);
        cfg.chroma = chroma;
        cfg.bit_depth = bit_depth;
        cfg.preset = Preset::new(10).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        cfg.atlas = true;
        if layer_records > 0 {
            cfg.preset_overrides
                .push(("layer_records".to_owned(), layer_records.to_string()));
        }
        let (units, recon) = encode_and_record(&cfg, frames);
        let annexb: Vec<u8> = units.iter().flatten().copied().collect();
        let splot_out = decode(&annexb);
        assert_same_samples(&splot_out, &recon, name);
        let avm_out = avm_decode(&avmdec, &units, (cfg.width, cfg.height), bit_depth, name);
        assert_same_samples(&avm_out, &recon, name);
    }
}
