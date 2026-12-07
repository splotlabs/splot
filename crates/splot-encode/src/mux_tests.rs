// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use super::*;
use crate::encoder::{CodedFrame, FrameCoder};
use crate::gop::GopFrame;
use crate::intra_frame::IntraFrameCoder;
use crate::test_support::{assert_same_samples, avm_decoder, raw_bytes};
use crate::{BitDepth, Config, Encoder, PixelFormat, Preset, RateControlMode, SourceFrame};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegmentMode};
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::sequence::TimingInfo;
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::{GLOBAL_XLAYER_ID, ObuType};
use splot_decode::{
    AtlasCompositor, DataProps, DecodeContext, DecodeLimits, DecodeOptions, DecodeRuntimeConfig,
    Decoder, DecoderSettings, ExtendedLayerSelection, OperatingPointSelection, Picture,
    PictureSamples, PlaneId, SendStatus, ThreadCount,
};

fn pattern_source(cfg: &Config, index: u32, seed: u32) -> SourceFrame {
    let max = cfg.bit_depth.max_sample() as f64;
    let sizes = cfg.plane_sizes().unwrap();
    let shift = f64::from(index) * 3.0 + f64::from(seed) * 7.0;
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width() as f64, size.height() as f64);
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (x as f64, y as f64)))
            .map(|(x, y)| {
                let u = (x + shift) / w;
                let v = (y + shift * 0.5 + f64::from(seed)) / h;
                let wave = 0.5
                    + 0.25 * (u * core::f64::consts::TAU + plane as f64).sin()
                    + 0.15 * (v * (1.5 * core::f64::consts::TAU) + f64::from(index) * 0.2).cos();
                (wave.clamp(0.05, 0.95) * max).round() as u16
            })
            .collect()
    });
    SourceFrame::new(cfg, u64::from(index), planes).unwrap()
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
                let bytes = raw_bytes(frame.recon.iter().map(Vec::as_slice), self.bit_depth);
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
        flags: crate::gop::ShowExistingFlags,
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
    fn start_sequence(&mut self, first: crate::grain::GrainInput<'_>) -> Result<()> {
        self.coder.start_sequence(first)
    }
    fn start_grain_wave(&mut self) {
        self.coder.start_grain_wave();
    }
    fn prepare_frame_grain(
        &mut self,
        input: crate::grain::GrainInput<'_>,
        plan: &GopFrame,
    ) -> Result<()> {
        self.coder.prepare_frame_grain(input, plan)
    }
    fn prepare_sef_grain(
        &mut self,
        input: crate::grain::GrainInput<'_>,
        slot: u32,
        leading: bool,
    ) -> Result<()> {
        self.coder.prepare_sef_grain(input, slot, leading)
    }
    fn set_decision_trace(&mut self, spec: Option<crate::trace::FrameSpec>) {
        self.coder.set_decision_trace(spec);
    }
}

fn encode_stream(cfg: &Config, frames: u32, seed: u32) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut cfg = cfg.clone();
    cfg.threads = ThreadCount::from(1);
    let recons: Arc<Mutex<BTreeMap<u64, Vec<u8>>>> = Arc::default();
    let coder = RecordingCoder {
        coder: IntraFrameCoder::new(&cfg).unwrap(),
        bit_depth: cfg.bit_depth,
        recons: Arc::clone(&recons),
    };
    let mut enc = Encoder::with_coder(cfg.clone(), Box::new(coder)).unwrap();
    let mut annexb = Vec::new();
    for i in 0..frames {
        enc.send_frame(pattern_source(&cfg, i, seed)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            annexb.extend_from_slice(&pkt.data);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        annexb.extend_from_slice(&pkt.data);
    }
    let ordered: Vec<Vec<u8>> = recons.lock().unwrap().values().cloned().collect();
    (annexb, ordered)
}

fn quick_config(
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    bit_depth: BitDepth,
    keyint: u32,
) -> Config {
    let mut cfg = Config::new(width, height);
    cfg.chroma = pixel_format;
    cfg.bit_depth = bit_depth;
    cfg.preset = Preset::new(10).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    cfg.keyint = NonZeroU32::new(keyint).unwrap();
    cfg
}

fn decode_selected(annexb: &[u8], opts: &DecodeOptions) -> Vec<u8> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1))).unwrap();
    let mut out = Vec::new();
    ctx.decode_raw_bytes(annexb, *opts, &mut out).unwrap();
    out
}

fn decode_pictures(annexb: &[u8]) -> Vec<Picture> {
    let mut decoder =
        Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1))).unwrap();
    let mut reader = TemporalUnitReader::new(annexb);
    let mut pics = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        let idx = unit.index as u64;
        let props = DataProps::default()
            .with_pts(i64::try_from(idx).unwrap())
            .with_user_data(idx);
        loop {
            match decoder.send_data(unit.bytes, props).unwrap() {
                SendStatus::Accepted => break,
                SendStatus::Full => {
                    while let Some(p) = decoder.get_picture().unwrap() {
                        pics.push(p);
                    }
                }
            }
        }
        while let Some(p) = decoder.get_picture().unwrap() {
            pics.push(p);
        }
    }
    decoder.drain();
    while let Some(p) = decoder.get_picture().unwrap() {
        pics.push(p);
    }
    pics
}

fn picture_raw(pic: &Picture) -> Vec<u8> {
    let mut out = Vec::new();
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        match pic.plane(plane) {
            Some(PictureSamples::Eight(p)) => {
                for row in p.visible_rows() {
                    out.extend_from_slice(row);
                }
            }
            Some(PictureSamples::Ten(p)) => {
                for sample in p.visible_rows().flatten() {
                    out.extend_from_slice(&sample.to_le_bytes());
                }
            }
            None => {}
        }
    }
    out
}

#[test]
fn mux_validation_rejects_invalid_inputs() {
    let cfg = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 3);
    let (stream_a, _) = encode_stream(&cfg, 3, 1);
    let (stream_b, _) = encode_stream(&cfg, 3, 2);
    let (stream_short, _) = encode_stream(&cfg, 2, 3);
    let opts = MuxOptions::default();

    assert!(matches!(
        mux_streams(&[], &opts),
        Err(Error::InvalidMuxStreamCount { count: 0 })
    ));
    assert!(matches!(
        mux_streams(
            &[MuxStream {
                xlayer: 0,
                data: &stream_a
            }],
            &opts
        ),
        Err(Error::InvalidMuxStreamCount { count: 1 })
    ));
    let nine: Vec<MuxStream<'_>> = (0..9u8)
        .map(|x| MuxStream {
            xlayer: x,
            data: &stream_a,
        })
        .collect();
    assert!(matches!(
        mux_streams(&nine, &opts),
        Err(Error::InvalidMuxStreamCount { count: 9 })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 3,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 3,
                    data: &stream_b
                },
            ],
            &opts
        ),
        Err(Error::DuplicateMuxExtendedLayer { id: 3 })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 31,
                    data: &stream_b
                },
            ],
            &opts
        ),
        Err(Error::InvalidExtendedLayer { id: 31 })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &stream_b
                },
            ],
            &MuxOptions {
                layer_records: 3,
                ..opts
            }
        ),
        Err(Error::InvalidMuxLayerRecords { value: 3 })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &stream_short
                },
            ],
            &opts
        ),
        Err(Error::MuxTemporalUnitCountMismatch {
            xlayer: 1,
            actual: 2,
            expected: 3
        })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &[]
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));
    let truncated = &stream_b[..stream_b.len() / 2];
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: truncated
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let mut still_cfg = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 1);
    still_cfg.single_picture = true;
    let (still_stream, _) = encode_stream(&still_cfg, 1, 5);
    let (one_frame, _) = encode_stream(&cfg, 1, 6);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &one_frame
                },
                MuxStream {
                    xlayer: 1,
                    data: &still_stream
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let already_muxed = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &stream_a,
            },
            MuxStream {
                xlayer: 1,
                data: &stream_b,
            },
        ],
        &opts,
    )
    .unwrap();
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &already_muxed
                },
                MuxStream {
                    xlayer: 1,
                    data: &stream_b
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 0, .. })
    ));

    let mut atlas_cfg = cfg.clone();
    atlas_cfg.atlas = true;
    let (atlas_sub, _) = encode_stream(&atlas_cfg, 3, 7);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &atlas_sub
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let cfg_k2 = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 2);
    let cfg_k6 = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 6);
    let (s_k2, _) = encode_stream(&cfg_k2, 4, 1);
    let (s_k6, _) = encode_stream(&cfg_k6, 4, 2);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &s_k2
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_k6
                },
            ],
            &MuxOptions {
                doh_constraint: true,
                ..opts
            }
        ),
        Err(Error::MuxInputInvalid { .. })
    ));

    let mut cfg_oh9 = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 300);
    cfg_oh9
        .preset_overrides
        .push(("max_tlayer_id".into(), "1".into()));
    let (s_oh9, _) = encode_stream(&cfg_oh9, 3, 9);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_oh9
                },
            ],
            &MuxOptions {
                doh_constraint: true,
                ..opts
            }
        ),
        Err(Error::MuxInputInvalid { .. })
    ));

    let mut cfg_imp = cfg.clone();
    cfg_imp
        .preset_overrides
        .push(("implicit_output".into(), "true".into()));
    let (s_imp, _) = encode_stream(&cfg_imp, 3, 4);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_imp
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let obus_a = parse_annex_b_obus(&stream_a).unwrap();
    let mut header_only = BitWriter::new();
    for obu in &obus_a[..2] {
        write_annexb_obu(&mut header_only, &obu.header, obu.payload).unwrap();
    }
    let header_only_bytes = header_only.into_bytes();
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &one_frame
                },
                MuxStream {
                    xlayer: 1,
                    data: &header_only_bytes
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let mut mixed_src = BitWriter::new();
    for (idx, obu) in obus_a.iter().enumerate() {
        let mut hdr = obu.header;
        if hdr.obu_type != ObuType::TemporalDelimiter && idx % 2 == 1 {
            hdr.has_header_extension = true;
            hdr.header_size_bytes = 2;
            hdr.extended_layer_id = ExtendedLayerId::from_bits(2);
        }
        write_annexb_obu(&mut mixed_src, &hdr, obu.payload).unwrap();
    }
    let mixed_src_bytes = mixed_src.into_bytes();
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &mixed_src_bytes
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let cfg_10 = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Ten, 3);
    let (stream_10, _) = encode_stream(&cfg_10, 3, 12);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &stream_a
                },
                MuxStream {
                    xlayer: 1,
                    data: &stream_10
                },
            ],
            &MuxOptions {
                atlas: true,
                ..opts
            }
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));
}

#[test]
fn mux_two_and_three_streams_decode_exact_and_compose() {
    let cfg_a = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 3);
    let cfg_b = quick_config(80, 64, PixelFormat::Yuv420, BitDepth::Eight, 3);
    let (bin_a, recon_a) = encode_stream(&cfg_a, 6, 11);
    let (bin_b, recon_b) = encode_stream(&cfg_b, 6, 29);

    for opts in [
        MuxOptions {
            layer_records: 0,
            atlas: false,
            doh_constraint: false,
        },
        MuxOptions {
            layer_records: 1,
            atlas: false,
            doh_constraint: true,
        },
        MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    ] {
        let muxed = mux_streams(
            &[
                MuxStream {
                    xlayer: 7,
                    data: &bin_b,
                },
                MuxStream {
                    xlayer: 3,
                    data: &bin_a,
                },
            ],
            &opts,
        )
        .unwrap();

        let obus = parse_annex_b_obus(&muxed).unwrap();
        let tu0: Vec<_> = obus
            .iter()
            .skip(1)
            .take_while(|o| o.header.obu_type != ObuType::TemporalDelimiter)
            .collect();
        assert_eq!(tu0[0].header.obu_type, ObuType::Msdo);
        assert_eq!(tu0[0].header.extended_layer_id, GLOBAL_XLAYER_ID);
        let mut cursor = 1;
        if opts.layer_records >= 1 {
            assert_eq!(
                tu0[cursor].header.obu_type,
                ObuType::LayerConfigurationRecord
            );
            assert_eq!(tu0[cursor].header.extended_layer_id, GLOBAL_XLAYER_ID);
            let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(lcr)) =
                tu0[cursor].payload_status().unwrap()
            else {
                panic!("expected global LCR");
            };
            let LayerConfigurationRecord::Global(g) = *lcr else {
                panic!("expected global LCR");
            };
            assert_eq!(g.xlayer_map, (1 << 3) | (1 << 7));
            assert_eq!(g.doh_constraint_flag, opts.doh_constraint);
            cursor += 1;
        }
        if opts.layer_records >= 2 {
            assert_eq!(tu0[cursor].header.obu_type, ObuType::OperatingPointSet);
            assert_eq!(tu0[cursor].header.extended_layer_id, GLOBAL_XLAYER_ID);
            cursor += 1;
        }
        if opts.atlas {
            assert_eq!(tu0[cursor].header.obu_type, ObuType::AtlasSegment);
            assert_eq!(tu0[cursor].header.extended_layer_id, GLOBAL_XLAYER_ID);
            let PayloadStatus::Parsed(ParsedObu::AtlasSegment(atlas)) =
                tu0[cursor].payload_status().unwrap()
            else {
                panic!("expected atlas");
            };
            assert_eq!(atlas.mode, AtlasSegmentMode::Multistream);
            let AtlasModeInfo::Multistream(info) = atlas.mode_info else {
                panic!("expected multistream atlas");
            };
            assert_eq!((info.width, info.height), (144, 64));
            cursor += 1;
        }
        assert_eq!(tu0[cursor].header.extended_layer_id.get(), 3);

        let exp_a: Vec<u8> = recon_a.iter().flatten().copied().collect();
        let exp_b: Vec<u8> = recon_b.iter().flatten().copied().collect();
        let dec_3 = decode_selected(
            &muxed,
            &DecodeOptions::DEFAULT
                .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << 3)),
        );
        let dec_7 = decode_selected(
            &muxed,
            &DecodeOptions::DEFAULT
                .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << 7)),
        );
        assert_same_samples(&dec_3, &exp_a, "xlayer 3");
        assert_same_samples(&dec_7, &exp_b, "xlayer 7");

        if opts.layer_records >= 2 {
            let op_1 = decode_selected(
                &muxed,
                &DecodeOptions::DEFAULT.with_operating_point_selection(
                    OperatingPointSelection::Global {
                        ops_id: 0,
                        op_index: 1,
                    },
                ),
            );
            let op_2 = decode_selected(
                &muxed,
                &DecodeOptions::DEFAULT.with_operating_point_selection(
                    OperatingPointSelection::Global {
                        ops_id: 0,
                        op_index: 2,
                    },
                ),
            );
            assert_same_samples(&op_1, &exp_a, "global op 0:1");
            assert_same_samples(&op_2, &exp_b, "global op 0:2");
        }

        if opts.atlas {
            let pics = decode_pictures(&muxed);
            assert_eq!(pics.len(), 12);
            let mut compositor = AtlasCompositor::new(DecodeLimits::default());
            for frame_idx in 0..6usize {
                let p_a = &pics[frame_idx * 2];
                let p_b = &pics[frame_idx * 2 + 1];
                let layout = p_a.atlas_associations()[0].layout.as_ref().unwrap();
                let canvas = compositor
                    .compose(layout, frame_idx as i64, &[p_a, p_b])
                    .unwrap();
                let mut composed = Vec::new();
                canvas.write_raw(&mut composed).unwrap();
                assert_eq!(composed.len(), 144 * 64 * 3 / 2);
                let raw_a = picture_raw(p_a);
                let raw_b = picture_raw(p_b);
                for row in 0..64usize {
                    let c_row = &composed[row * 144..(row + 1) * 144];
                    assert_eq!(&c_row[..64], &raw_a[row * 64..(row + 1) * 64]);
                    assert_eq!(&c_row[64..144], &raw_b[row * 80..(row + 1) * 80]);
                }
            }
        }
    }

    let mut cfg_10 = quick_config(64, 64, PixelFormat::Yuv444, BitDepth::Ten, 3);
    cfg_10
        .preset_overrides
        .push(("layer_records".into(), "2".into()));
    let (s0, r0) = encode_stream(&cfg_10, 6, 1);
    let (s1, r1) = encode_stream(&cfg_10, 6, 2);
    let (s2, r2) = encode_stream(&cfg_10, 6, 3);
    let mux3 = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &s0,
            },
            MuxStream {
                xlayer: 2,
                data: &s1,
            },
            MuxStream {
                xlayer: 5,
                data: &s2,
            },
        ],
        &MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    )
    .unwrap();
    let mux3_obus = parse_annex_b_obus(&mux3).unwrap();
    let msdo3 = mux3_obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::Msdo)
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::Msdo(msdo3)) = msdo3.payload_status().unwrap() else {
        panic!("expected MSDO");
    };
    assert!(msdo3.multistream_level_idx >= 2);
    let global_lcr3 = mux3_obus
        .iter()
        .find(|o| {
            o.header.obu_type == ObuType::LayerConfigurationRecord
                && o.header.extended_layer_id == GLOBAL_XLAYER_ID
        })
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(lcr3)) =
        global_lcr3.payload_status().unwrap()
    else {
        panic!("expected global LCR");
    };
    let LayerConfigurationRecord::Global(g3) = *lcr3 else {
        panic!("expected global variant");
    };
    assert_eq!(g3.global_config_record_id, 2);
    for (xlayer, recon) in [(0u8, r0), (2u8, r1), (5u8, r2)] {
        let exp: Vec<u8> = recon.into_iter().flatten().collect();
        let dec = decode_selected(
            &mux3,
            &DecodeOptions::DEFAULT
                .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << xlayer)),
        );
        assert_same_samples(&dec, &exp, &format!("10-bit 444 xlayer {xlayer}"));
    }
}

#[test]
fn mux_four_and_eight_streams_structure_and_decode() {
    let cfg = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 2);
    let (base, recon) = encode_stream(&cfg, 2, 19);
    let exp: Vec<u8> = recon.into_iter().flatten().collect();

    let four: Vec<MuxStream<'_>> = [1u8, 5, 12, 20]
        .into_iter()
        .map(|xlayer| MuxStream {
            xlayer,
            data: &base,
        })
        .collect();
    let mux4 = mux_streams(
        &four,
        &MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    )
    .unwrap();
    for xlayer in [1u8, 5, 12, 20] {
        let dec = decode_selected(
            &mux4,
            &DecodeOptions::DEFAULT
                .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << xlayer)),
        );
        assert_same_samples(&dec, &exp, &format!("4-stream xlayer {xlayer}"));
    }

    let eight: Vec<MuxStream<'_>> = (0..8u8)
        .map(|i| MuxStream {
            xlayer: i * 2,
            data: &base,
        })
        .collect();
    let mux8 = mux_streams(
        &eight,
        &MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    )
    .unwrap();
    let obus = parse_annex_b_obus(&mux8).unwrap();
    let global_ops_count = obus
        .iter()
        .take_while(|o| o.header.extended_layer_id.is_global())
        .filter(|o| o.header.obu_type == ObuType::OperatingPointSet)
        .count();
    assert_eq!(global_ops_count, 2);
    let msdo_obu = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::Msdo)
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::Msdo(msdo)) = msdo_obu.payload_status().unwrap() else {
        panic!("expected MSDO");
    };
    assert_eq!(msdo.num_streams(), 8);
    let atlas_obu = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::AtlasSegment)
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::AtlasSegment(atlas)) = atlas_obu.payload_status().unwrap()
    else {
        panic!("expected atlas");
    };
    assert_eq!(atlas.num_segments, 8);
}

fn inject_ci_timing(annexb: &[u8], per_tu: &[Option<TimingInfo>]) -> Vec<u8> {
    let obus = parse_annex_b_obus(annexb).unwrap();
    let mut out = BitWriter::new();
    let mut tu_idx = 0usize;
    let mut saw_first_td = false;
    for obu in obus {
        if obu.header.obu_type == ObuType::SequenceHeader {
            let PayloadStatus::Parsed(ParsedObu::SequenceHeader(mut seq)) =
                obu.payload_status().unwrap()
            else {
                panic!("expected sequence header");
            };
            seq.general.seq_level_idx = LevelIdx::from_bits(0);
            let mut seq_payload = BitWriter::new();
            write_obu_payload(
                &mut seq_payload,
                &ParsedObu::SequenceHeader(seq),
                ObuType::SequenceHeader.is_extensible_obu(),
                &[],
            )
            .unwrap();
            write_annexb_obu(&mut out, &obu.header, &seq_payload.into_bytes()).unwrap();
            if let Some(Some(ti)) = per_tu.get(tu_idx) {
                let mut ci = ContentInterpretation::progressive();
                ci.timing_info = Some(*ti);
                let mut payload = BitWriter::new();
                write_obu_payload(
                    &mut payload,
                    &ParsedObu::ContentInterpretation(ci),
                    ObuType::ContentInterpretation.is_extensible_obu(),
                    &[],
                )
                .unwrap();
                let hdr = ObuHeader {
                    obu_type: ObuType::ContentInterpretation,
                    has_header_extension: false,
                    temporal_layer_id: TemporalLayerId::BASE,
                    embedded_layer_id: EmbeddedLayerId::BASE,
                    extended_layer_id: ExtendedLayerId::from_bits(0),
                    header_size_bytes: 1,
                };
                write_annexb_obu(&mut out, &hdr, &payload.into_bytes()).unwrap();
            }
            continue;
        }
        write_annexb_obu(&mut out, &obu.header, obu.payload).unwrap();
        if obu.header.obu_type == ObuType::TemporalDelimiter {
            if saw_first_td {
                tu_idx += 1;
            }
            saw_first_td = true;
        }
    }
    out.into_bytes()
}

#[test]
fn mux_timing_and_truncated_frame_checks() {
    let cfg_inter = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 2);
    let (base_inter, _) = encode_stream(&cfg_inter, 2, 5);
    let cfg_key = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 1);
    let (base_key, _) = encode_stream(&cfg_key, 2, 7);
    let opts = MuxOptions::default();

    let ti_90k_30fps = TimingInfo {
        num_units_in_display_tick: 1,
        time_scale: 90_000,
        equal_picture_interval: true,
        num_ticks_per_picture_minus_1: Some(2_999),
    };
    let ti_3k_30fps = TimingInfo {
        num_units_in_display_tick: 100,
        time_scale: 3_000,
        equal_picture_interval: true,
        num_ticks_per_picture_minus_1: Some(0),
    };
    let ti_60fps = TimingInfo {
        num_units_in_display_tick: 1,
        time_scale: 60,
        equal_picture_interval: true,
        num_ticks_per_picture_minus_1: Some(0),
    };
    let ti_var = TimingInfo {
        num_units_in_display_tick: 1,
        time_scale: 90_000,
        equal_picture_interval: false,
        num_ticks_per_picture_minus_1: None,
    };

    let s_90k = inject_ci_timing(&base_inter, &[Some(ti_90k_30fps), None]);
    let s_3k = inject_ci_timing(&base_inter, &[Some(ti_3k_30fps), None]);
    let s_60 = inject_ci_timing(&base_inter, &[Some(ti_60fps), None]);
    let s_var = inject_ci_timing(&base_inter, &[Some(ti_var), None]);

    let eq_mux = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &s_90k,
            },
            MuxStream {
                xlayer: 1,
                data: &s_3k,
            },
        ],
        &opts,
    )
    .unwrap();
    let eq_obus = parse_annex_b_obus(&eq_mux).unwrap();
    let PayloadStatus::Parsed(ParsedObu::Msdo(eq_msdo)) = eq_obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::Msdo)
        .unwrap()
        .payload_status()
        .unwrap()
    else {
        panic!("expected MSDO");
    };
    assert!(eq_msdo.multistream_level_idx < 31);

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &s_90k
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_60
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &s_90k
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_var
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let s_key_both = inject_ci_timing(&base_key, &[Some(ti_90k_30fps), Some(ti_90k_30fps)]);
    let s_key_reset = inject_ci_timing(&base_key, &[Some(ti_90k_30fps), None]);
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &s_key_both
                },
                MuxStream {
                    xlayer: 1,
                    data: &s_key_reset
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let ti_fast = TimingInfo {
        num_units_in_display_tick: 1,
        time_scale: 5_000,
        equal_picture_interval: true,
        num_ticks_per_picture_minus_1: Some(0),
    };
    let s_fast_then_slow = inject_ci_timing(&base_key, &[Some(ti_fast), Some(ti_90k_30fps)]);
    let fs_mux = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &s_fast_then_slow,
            },
            MuxStream {
                xlayer: 1,
                data: &s_fast_then_slow,
            },
        ],
        &opts,
    )
    .unwrap();
    let fs_obus = parse_annex_b_obus(&fs_mux).unwrap();
    let PayloadStatus::Parsed(ParsedObu::Msdo(fs_msdo)) = fs_obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::Msdo)
        .unwrap()
        .payload_status()
        .unwrap()
    else {
        panic!("expected MSDO");
    };
    assert!(fs_msdo.multistream_level_idx > eq_msdo.multistream_level_idx);

    let key_obus = parse_annex_b_obus(&base_key).unwrap();
    let mut key_no_seq2 = BitWriter::new();
    let mut key_tds = 0usize;
    for obu in &key_obus {
        if obu.header.obu_type == ObuType::TemporalDelimiter {
            key_tds += 1;
        }
        if key_tds == 2 && obu.header.obu_type == ObuType::SequenceHeader {
            continue;
        }
        write_annexb_obu(&mut key_no_seq2, &obu.header, obu.payload).unwrap();
    }
    let key_no_seq2_bytes = key_no_seq2.into_bytes();
    let rap_mux = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &key_no_seq2_bytes,
            },
            MuxStream {
                xlayer: 1,
                data: &key_no_seq2_bytes,
            },
        ],
        &opts,
    )
    .unwrap();
    let rap_msdo_count = parse_annex_b_obus(&rap_mux)
        .unwrap()
        .iter()
        .filter(|o| o.header.obu_type == ObuType::Msdo)
        .count();
    assert_eq!(rap_msdo_count, 2);

    let build_sef_stream = |src: &[u8], payload: &[u8]| -> (SequenceHeader, Vec<u8>) {
        let obus = parse_annex_b_obus(src).unwrap();
        let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) = obus
            .iter()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .unwrap()
            .payload_status()
            .unwrap()
        else {
            panic!("expected sequence header");
        };
        let mut out = BitWriter::new();
        let mut td_count = 0usize;
        for obu in obus {
            if obu.header.obu_type == ObuType::TemporalDelimiter {
                td_count += 1;
                write_annexb_obu(&mut out, &obu.header, obu.payload).unwrap();
                if td_count == 2 {
                    let sef_hdr = ObuHeader {
                        obu_type: ObuType::RegularSef,
                        has_header_extension: false,
                        temporal_layer_id: TemporalLayerId::BASE,
                        embedded_layer_id: EmbeddedLayerId::BASE,
                        extended_layer_id: ExtendedLayerId::from_bits(0),
                        header_size_bytes: 1,
                    };
                    write_annexb_obu(&mut out, &sef_hdr, payload).unwrap();
                    break;
                }
            } else if td_count == 1 {
                write_annexb_obu(&mut out, &obu.header, obu.payload).unwrap();
            }
        }
        (*seq, out.into_bytes())
    };

    let mut cfg_fg = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 2);
    cfg_fg.film_grain = true;
    let (base_fg, _) = encode_stream(&cfg_fg, 2, 9);
    let sef_fg_payload = [0xC6u8];
    let (seq_fg, trunc_sef_bytes) = build_sef_stream(&base_fg, &sef_fg_payload);
    let fg_core = parse_frame_header_core(
        &mut BitReader::new(&sef_fg_payload, splot_core::span::ByteOffset::new(0)),
        &FrameHeaderParseInput {
            obu_type: ObuType::RegularSef,
            obu_mlayer_id: EmbeddedLayerId::BASE,
            obu_tlayer_id: TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: Some(&seq_fg),
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    assert_eq!(
        fg_core.status,
        FrameHeaderParseStatus::StoppedInsideShowExistingFrame
    );
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &base_fg
                },
                MuxStream {
                    xlayer: 1,
                    data: &trunc_sef_bytes
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));

    let bad_trail_payload = [0xC4u8];
    let (seq_no_fg, bad_trail_bytes) = build_sef_stream(&base_inter, &bad_trail_payload);
    let trail_core = parse_frame_header_core(
        &mut BitReader::new(&bad_trail_payload, splot_core::span::ByteOffset::new(0)),
        &FrameHeaderParseInput {
            obu_type: ObuType::RegularSef,
            obu_mlayer_id: EmbeddedLayerId::BASE,
            obu_tlayer_id: TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: Some(&seq_no_fg),
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    assert_eq!(
        trail_core.status,
        FrameHeaderParseStatus::ShowExistingFrameComplete
    );
    assert_eq!(
        trail_core.sef_trailing_bits,
        Some(SefTrailingBits::MissingOneBit)
    );
    assert!(matches!(
        mux_streams(
            &[
                MuxStream {
                    xlayer: 0,
                    data: &base_inter
                },
                MuxStream {
                    xlayer: 1,
                    data: &bad_trail_bytes
                },
            ],
            &opts
        ),
        Err(Error::MuxInputInvalid { xlayer: 1, .. })
    ));
}

fn avm_decode_annexb(
    avmdec: &std::path::Path,
    annexb: &[u8],
    bit_depth: BitDepth,
    name: &str,
    extra_args: &[&str],
) -> Vec<u8> {
    let work = std::env::temp_dir().join(format!("splot-mux-avm-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let input = work.join(format!("{name}.obu"));
    let output = work.join(format!("{name}.yuv"));
    std::fs::write(&input, annexb).unwrap();
    let out = Command::new(avmdec)
        .arg(&input)
        .arg("--rawvideo")
        .arg(format!("--output-bit-depth={}", bit_depth.bits()))
        .args(extra_args)
        .arg("-o")
        .arg(&output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "avmdec failed on {name} {extra_args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&output).unwrap()
}

#[test]
#[ignore = "requires SPLOT_AVM_DECODER=<avm>/build/avmdec"]
fn avm_decodes_multistream_mux_all_layers_and_select_ops() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };

    let cfg_a = quick_config(64, 64, PixelFormat::Yuv420, BitDepth::Eight, 3);
    let cfg_b = quick_config(80, 64, PixelFormat::Yuv420, BitDepth::Eight, 3);
    let (s_a, r_a) = encode_stream(&cfg_a, 6, 3);
    let (s_b, r_b) = encode_stream(&cfg_b, 6, 17);
    let mux2 = mux_streams(
        &[
            MuxStream {
                xlayer: 3,
                data: &s_a,
            },
            MuxStream {
                xlayer: 7,
                data: &s_b,
            },
        ],
        &MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    )
    .unwrap();

    let mut interleaved2 = Vec::new();
    for i in 0..6usize {
        interleaved2.extend_from_slice(&r_a[i]);
        interleaved2.extend_from_slice(&r_b[i]);
    }
    let exp_a: Vec<u8> = r_a.iter().flatten().copied().collect();
    let exp_b: Vec<u8> = r_b.iter().flatten().copied().collect();

    let avm_all2 = avm_decode_annexb(
        &avmdec,
        &mux2,
        BitDepth::Eight,
        "mux2_all",
        &["--all-layers"],
    );
    assert_same_samples(&avm_all2, &interleaved2, "avm 2-stream --all-layers");

    let avm_op0 = avm_decode_annexb(
        &avmdec,
        &mux2,
        BitDepth::Eight,
        "mux2_op0",
        &["--select-ops=0,0"],
    );
    assert_same_samples(&avm_op0, &interleaved2, "avm 2-stream --select-ops=0,0");

    let avm_op1 = avm_decode_annexb(
        &avmdec,
        &mux2,
        BitDepth::Eight,
        "mux2_op1",
        &["--select-ops=0,1"],
    );
    assert_same_samples(&avm_op1, &exp_a, "avm 2-stream --select-ops=0,1");
    let splot_op1 = decode_selected(
        &mux2,
        &DecodeOptions::DEFAULT.with_operating_point_selection(OperatingPointSelection::Global {
            ops_id: 0,
            op_index: 1,
        }),
    );
    assert_same_samples(&splot_op1, &avm_op1, "splot vs avm 2-stream op 0:1");

    let avm_op2 = avm_decode_annexb(
        &avmdec,
        &mux2,
        BitDepth::Eight,
        "mux2_op2",
        &["--select-ops=0,2"],
    );
    assert_same_samples(&avm_op2, &exp_b, "avm 2-stream --select-ops=0,2");
    let splot_op2 = decode_selected(
        &mux2,
        &DecodeOptions::DEFAULT.with_operating_point_selection(OperatingPointSelection::Global {
            ops_id: 0,
            op_index: 2,
        }),
    );
    assert_same_samples(&splot_op2, &avm_op2, "splot vs avm 2-stream op 0:2");

    let cfg_10 = quick_config(64, 64, PixelFormat::Yuv444, BitDepth::Ten, 3);
    let (t0, tr0) = encode_stream(&cfg_10, 6, 10);
    let (t1, tr1) = encode_stream(&cfg_10, 6, 20);
    let (t2, tr2) = encode_stream(&cfg_10, 6, 30);
    let mux3 = mux_streams(
        &[
            MuxStream {
                xlayer: 0,
                data: &t0,
            },
            MuxStream {
                xlayer: 2,
                data: &t1,
            },
            MuxStream {
                xlayer: 5,
                data: &t2,
            },
        ],
        &MuxOptions {
            layer_records: 2,
            atlas: true,
            doh_constraint: true,
        },
    )
    .unwrap();

    let mut interleaved3 = Vec::new();
    for i in 0..6usize {
        interleaved3.extend_from_slice(&tr0[i]);
        interleaved3.extend_from_slice(&tr1[i]);
        interleaved3.extend_from_slice(&tr2[i]);
    }
    let avm_all3 = avm_decode_annexb(&avmdec, &mux3, BitDepth::Ten, "mux3_all", &["--all-layers"]);
    assert_same_samples(&avm_all3, &interleaved3, "avm 3-stream 10-bit --all-layers");

    for (op_idx, recon) in [(1, &tr0), (2, &tr1), (3, &tr2)] {
        let exp: Vec<u8> = recon.iter().flatten().copied().collect();
        let arg = format!("--select-ops=0,{op_idx}");
        let avm_op = avm_decode_annexb(
            &avmdec,
            &mux3,
            BitDepth::Ten,
            &format!("mux3_op{op_idx}"),
            &[&arg],
        );
        assert_same_samples(&avm_op, &exp, &format!("avm 3-stream 10-bit {arg}"));
        let splot_op = decode_selected(
            &mux3,
            &DecodeOptions::DEFAULT.with_operating_point_selection(
                OperatingPointSelection::Global {
                    ops_id: 0,
                    op_index: op_idx,
                },
            ),
        );
        assert_same_samples(
            &splot_op,
            &avm_op,
            &format!("splot vs avm 3-stream 10-bit {arg}"),
        );
    }
}

#[test]
fn inspect_frame_obu_preserves_inter_type_ref_count_and_distinct_counters() {
    let mut cfg = Config::new(64, 64);
    cfg.preset = Preset::new(10).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
    let (data, _) = encode_stream(&cfg, 3, 7);
    let mut seqs: [Option<SequenceHeader>; SEQ_SLOTS] = core::array::from_fn(|_| None);
    let mfhs: [Option<MultiFrameHeaderRecord>; MFH_SLOTS] = core::array::from_fn(|_| None);
    let mut active = None;
    let mut ref_order = ReferenceHeaderState::unknown();
    let (mut max_tiles, mut max_cols) = (0, 0);
    let mut first = true;
    for obu in parse_annex_b_obus(&data).unwrap() {
        match obu.header.obu_type {
            ObuType::TemporalDelimiter => first = true,
            ObuType::SequenceHeader => {
                if let PayloadStatus::Parsed(ParsedObu::SequenceHeader(s)) =
                    obu.payload_status().unwrap()
                {
                    let id = usize::from(s.general.seq_header_id.get());
                    seqs[id] = Some(*s);
                }
            }
            t if is_frame_bearing(t) => {
                let (mut dims, mut doh) = (None, TuDoh::default());
                inspect_frame_obu(
                    &obu,
                    0,
                    first,
                    &seqs,
                    &mfhs,
                    &mut active,
                    &mut ref_order,
                    &mut max_tiles,
                    &mut max_cols,
                    &mut dims,
                    &mut doh,
                )
                .unwrap();
                first = false;
            }
            _ => {}
        }
    }
    let inter_slots: Vec<_> = (0..ref_order.active_len())
        .filter_map(|i| {
            ref_order
                .valid_facts(i)
                .filter(|f| f.is_inter())
                .map(|f| (i, f.num_total_refs, ref_order.counters[i]))
        })
        .collect();
    assert!(!inter_slots.is_empty(), "expected refreshed inter slot");
    assert!(inter_slots.iter().all(|&(_, n, _)| n >= 1));
    assert!(ref_order.next_counter >= 3);
}

#[test]
fn inspect_frame_obu_applies_restricted_switch_before_tip_quantizer_inference() {
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, InterFrameParams, SwitchFrameParams,
        build_encoder_sequence_header, build_inter_frame_header, build_tip_output_frame_header,
        encode_inter_frame_obu_with_bru, encode_tip_output_frame_obu,
    };
    use splot_core::headers::frame::{FrameType, RefSlotFacts, RefSlotState};
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            ref_frame_mvs: true,
            tip: true,
            tip_output: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();

    for (restricted, expected_q) in [(true, 100u32), (false, 140u32)] {
        let mut seqs: [Option<SequenceHeader>; SEQ_SLOTS] = core::array::from_fn(|_| None);
        seqs[usize::from(seq.general.seq_header_id.get())] = Some(seq.clone());
        let mfhs: [Option<MultiFrameHeaderRecord>; MFH_SLOTS] = core::array::from_fn(|_| None);
        let mut active = None;
        let (mut max_tiles, mut max_cols) = (0, 0);

        let mut ref_order = ReferenceHeaderState::empty(8);
        let mut slot0 = RefSlotFacts::minimal(64, 64, 11);
        slot0.base_q_idx = 200;
        slot0.frame_type = FrameType::Inter;
        ref_order.slots[0] = RefSlotState::Valid(slot0);
        ref_order.next_counter = 1;

        let switch_params = InterFrameParams {
            base_q_idx: 80,
            order_hint: 8,
            refresh_frame_flags: 0b0010,
            show_frame: true,
            switch: Some(if restricted {
                SwitchFrameParams::Restricted
            } else {
                SwitchFrameParams::default()
            }),
            ..InterFrameParams::default()
        };
        let mut build_refs = ref_order.clone();
        if restricted {
            build_refs.restrict_for_switch(
                EmbeddedLayerId::BASE,
                seq.general.mlayer_dependency_map.presence_map(),
            );
        }
        let switch_hdr = build_inter_frame_header(&seq, &build_refs, &switch_params).unwrap();
        let switch_bytes =
            encode_inter_frame_obu_with_bru(&switch_hdr, &[&[0x80]], 1, None).unwrap();
        let switch_obu = &parse_annex_b_obus(&switch_bytes).unwrap()[0];
        let (mut dims, mut doh) = (None, TuDoh::default());
        inspect_frame_obu(
            switch_obu,
            0,
            true,
            &seqs,
            &mfhs,
            &mut active,
            &mut ref_order,
            &mut max_tiles,
            &mut max_cols,
            &mut dims,
            &mut doh,
        )
        .unwrap();

        let inter_params = InterFrameParams {
            base_q_idx: 120,
            order_hint: 12,
            refresh_frame_flags: 0b0100,
            show_frame: true,
            ..InterFrameParams::default()
        };
        let inter_hdr = build_inter_frame_header(&seq, &ref_order, &inter_params).unwrap();
        let inter_bytes = encode_inter_frame_obu_with_bru(&inter_hdr, &[&[0x80]], 1, None).unwrap();
        let inter_obu = &parse_annex_b_obus(&inter_bytes).unwrap()[0];
        inspect_frame_obu(
            inter_obu,
            0,
            true,
            &seqs,
            &mfhs,
            &mut active,
            &mut ref_order,
            &mut max_tiles,
            &mut max_cols,
            &mut dims,
            &mut doh,
        )
        .unwrap();

        let tip_params = InterFrameParams {
            order_hint: 10,
            refresh_frame_flags: 0b1000,
            show_frame: true,
            tip_weight: Some(3),
            tip_hole_fill: false,
            ..InterFrameParams::default()
        };
        let tip_refs: &[u32] = if restricted { &[1, 2] } else { &[1, 0, 2] };
        let tip_hdr =
            build_tip_output_frame_header(&seq, &ref_order, &tip_params, tip_refs).unwrap();
        let tip_bytes = encode_tip_output_frame_obu(&tip_hdr).unwrap();
        let tip_obu = &parse_annex_b_obus(&tip_bytes).unwrap()[0];
        inspect_frame_obu(
            tip_obu,
            0,
            true,
            &seqs,
            &mfhs,
            &mut active,
            &mut ref_order,
            &mut max_tiles,
            &mut max_cols,
            &mut dims,
            &mut doh,
        )
        .unwrap();

        let tip_facts = ref_order
            .valid_facts(3)
            .expect("TIP frame should refresh slot 3");
        assert_eq!(
            tip_facts.base_q_idx, expected_q,
            "restricted={restricted}: expected inferred TIP base_q_idx {expected_q}"
        );
    }
}
