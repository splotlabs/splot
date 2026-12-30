// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::encoder_syntax::LeafBlock;
use crate::headers::{FrameTiles, build_key_frame_header};

use crate::config::{RateControlMode, TileLayout};
use crate::encoder::Encoder;
use crate::encoder_syntax::{
    Bawp, COMPOUND_MODES, CompoundType, INTERINTRA_MODES, INTERP_FILTERS, InterIntra,
    JMVD_AMVD_SCALE_MODES, JMVD_SCALE_MODES, MAX_CWP_NUM, TxPartition,
};
use crate::gop::{GopFrame, GopStep};
use crate::mode_decision::TrialCoder;
use crate::preset::{Levels, PRESETS, Preset, PresetParams, SCREEN_PRESETS};
use crate::rate_control::FrameType;
use crate::rd::partition::search_partition;
use crate::test_support::{
    Rng, Tap, assert_same_samples, avm_decode, avm_decoder, decode, each_case, encode_layers,
    raw_bytes, recon_bytes, refs_for, required_avm_decoder,
};
use crate::tile_writer::{
    CompoundModes, InterMode, InterModes, InterPrediction, LeafChoice, MotionVector, PARTITIONS,
    PartitionTree,
};

/// Smooth curved surfaces (quadratic in x and y, a slow ripple) that the
/// learned DIP predictors model better than the angular modes.
fn smooth_frame(config: &Config, seed: u32) -> SourceFrame {
    let max = config.bit_depth.max_sample() as f64;
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width() as f64, size.height() as f64);
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (x as f64, y as f64)))
            .map(|(x, y)| {
                let (u, v) = (x / w - 0.5, y / h - 0.5);
                let phase = f64::from(seed % 7) * 0.4 + plane as f64;
                let value = 0.5
                    + 0.6 * u * v
                    + 0.25 * (u * u - v * v)
                    + 0.08 * (7.0 * (u + v) + phase).sin();
                (value.clamp(0.0, 1.0) * max) as u16
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

/// Gradients, a ripple, and seeded noise, so blocks of every size split.
fn synthetic_frame(config: &Config, seed: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for y in 0..size.height() {
            for x in 0..size.width() {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let ripple = ((x * x + y * 3) % 61) as u32 * max / 120;
                let ramp = ((x + 2 * y + plane * 17) as u32 * max / 300) % (max / 2);
                let noise = if (x / 16 + y / 16) % 3 == 0 {
                    state % (max / 8)
                } else {
                    0
                };
                samples.push(((ripple + ramp + noise) % (max + 1)) as u16);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

/// `source`, padded for the frame of `syntax` and installed there.
fn install_source(
    syntax: &mut IntraTileSyntax,
    source: &SourceFrame,
    chroma: PixelFormat,
) -> Source {
    let padded = Source::for_tile(source, chroma, syntax);
    syntax.samples.set_source(&padded).unwrap();
    padded
}

fn config(width: u32, height: u32, bit_depth: BitDepth, preset: u8, qp: u16) -> Config {
    let mut config = Config::new(width, height);
    config.bit_depth = bit_depth;
    config.preset = Preset::new(preset).unwrap();
    config.preset_overrides = crate::test_support::tool_overrides(preset);
    config.rate_control = RateControlMode::ConstantQp { qp };
    config
}

#[test]
fn effective_rows_match_the_frame_coder() -> Result<()> {
    use crate::{ContentClass, PresetOrigin, ThreadCount, Tune};

    for (depth, speed, tune) in [
        (BitDepth::Eight, 6, Tune::Psnr),
        (BitDepth::Ten, 9, Tune::Xpsnr),
    ] {
        let mut config = config(1_280, 720, depth, speed, 80);
        config.threads = ThreadCount::from(1_usize);
        config.resize_denominator = Some(16);
        config.tune = tune;
        config.fast_decode = true;
        config.preset_overrides = vec![
            ("tpl_delta_q".into(), "30".into()),
            ("none_breakout".into(), "1,2,3,4".into()),
        ];

        let resolved = config.resolve()?;
        let coder = IntraFrameCoder::new(&config.coded())?;
        assert_eq!(resolved.normal.params, coder.preset);
        assert_eq!((resolved.coded_width, resolved.coded_height), (640, 360));
        assert_eq!(resolved.resolution, ResolutionClass::Sd);

        let origin = |row: &crate::ResolvedPreset, key, context| {
            let field = PresetParams::FIELD_DESCRIPTORS
                .iter()
                .find(|field| field.name == key)
                .expect("public preset field");
            row.origin(field, context)
        };
        let context = PresetContext {
            frame: FrameKind::Leaf,
            ..PresetContext::default()
        };
        let screen = resolved.screen.unwrap();
        assert_eq!(
            origin(&resolved.normal, "tpl_delta_q", context),
            PresetOrigin::Explicit
        );
        assert_eq!(
            origin(&screen, "none_breakout", context),
            PresetOrigin::Explicit
        );
        assert_eq!(screen.params.none_breakout.at(context), 4);
        assert_eq!(
            origin(&screen, "palette", context),
            PresetOrigin::ScreenContent
        );
        assert_eq!(
            origin(&screen, "max_block_log2", context),
            PresetOrigin::FastDecode
        );
        assert_eq!(
            origin(&screen, "num_ref_frames", context),
            PresetOrigin::Preset
        );

        if tune == Tune::Psnr {
            assert_eq!(origin(&screen, "xpsnr_aq", context), PresetOrigin::Tune);
        }

        config.resize_denominator = None;
        config.rate_control = RateControlMode::ConstantQp { qp: 0 };
        config.preset_overrides.push(("tcq".into(), "0".into()));
        config.content_class = ContentClass::Natural;
        let lossless = config.resolve()?;
        assert_eq!(
            lossless.normal.params,
            IntraFrameCoder::new(&config)?.preset
        );
        assert!(lossless.screen.is_none());
        assert_eq!(
            origin(&lossless.normal, "tcq", context),
            PresetOrigin::Lossless
        );
    }
    Ok(())
}

#[test]
fn resolve_checks_the_coded_tile_layout() {
    let mut config = Config::new(128, 128);
    config.tiles = TileLayout::Explicit {
        widths: vec![3],
        heights: vec![1],
    };
    assert!(matches!(
        config.resolve(),
        Err(Error::InvalidTiles {
            reason: "tiles beyond the frame edge",
            ..
        })
    ));
    assert!(matches!(
        Encoder::new(config),
        Err(Error::InvalidTiles {
            reason: "tiles beyond the frame edge",
            ..
        })
    ));
}

/// Fast search base with 128x128 superblocks (`max_block_log2 = 7`) and
/// mini-GOPs (`preset 9` search speed with `preset 6` superblock size).
fn fast_p6() -> PresetParams {
    PresetParams {
        max_block_log2: 7,
        ..*crate::test_support::tool_row(9)
    }
}

fn code(config: &Config, seed: u32) -> CodedFrame {
    code_stream(config, &[seed]).pop().unwrap()
}

/// Codes one frame per seed in order, with key frames every `config.keyint`.
fn code_stream(config: &Config, seeds: &[u32]) -> Vec<CodedFrame> {
    let RateControlMode::ConstantQp { qp } = config.rate_control else {
        unreachable!("these tests code at a constant qp")
    };
    let mut coder = IntraFrameCoder::new(config).unwrap();
    seeds
        .iter()
        .enumerate()
        .map(|(index, &seed)| {
            let plan = crate::gop::plan(index as u64, config.keyint);
            coder
                .encode_frame(&synthetic_frame(config, seed), &plan, qp)
                .unwrap()
        })
        .collect()
}

/// `(width, height, bit depth, preset, qp)`: odd sizes, both superblock sizes
/// (presets 0 to 6 code 128x128, 10 codes 64x64), and the qp extremes. The
/// slow presets code small frames, so debug test runs stay short.
const CASES: [(u32, u32, BitDepth, u8, u16); 8] = [
    (1, 1, BitDepth::Eight, 6, 80),
    (17, 9, BitDepth::Ten, 0, 1),
    (64, 64, BitDepth::Eight, 10, 255),
    (65, 65, BitDepth::Ten, 6, 120),
    (130, 34, BitDepth::Eight, 6, 40),
    (200, 136, BitDepth::Ten, 10, 200),
    (352, 288, BitDepth::Eight, 10, 100),
    (33, 17, BitDepth::Ten, 3, 60),
];

/// Every chroma format the encoder codes.
const CHROMAS: [PixelFormat; 4] = [
    PixelFormat::Yuv420,
    PixelFormat::Yuv422,
    PixelFormat::Yuv444,
    PixelFormat::Monochrome,
];

/// Each case of `cases` in 4:2:0, and the cases at `extra` in 4:2:2, 4:4:4
/// and monochrome, with its index and name.
fn format_cases(
    cases: &'static [(u32, u32, BitDepth, u8, u16)],
    extra: &'static [usize],
) -> impl Iterator<Item = (usize, Config, String)> {
    CHROMAS.into_iter().flat_map(move |chroma| {
        let all = chroma == PixelFormat::Yuv420;
        let cases = cases.iter().copied().enumerate();
        cases
            .filter(move |(index, _)| all || extra.contains(index))
            .map(move |(index, (width, height, bit_depth, preset, qp))| {
                let mut config = config(width, height, bit_depth, preset, qp);
                config.chroma = chroma;
                let name =
                    format!("{width}x{height} {chroma:?} {bit_depth:?} preset {preset} qp {qp}");
                (index, config, name)
            })
    })
}

/// [`CASES`] by chroma format; 4:2:2 and 4:4:4 keep both bit depths and
/// superblock sizes but skip the slowest searches.
fn chroma_cases() -> impl Iterator<Item = (usize, Config, String)> {
    format_cases(&CASES, &[0, 2, 3, 4, 5])
}

#[test]
fn coded_frames_decode_to_the_encoder_recon() {
    each_case(chroma_cases(), |(index, config, name)| {
        let coded = code(&config, index as u32);
        assert_same_samples(
            &decode(&coded.temporal_unit),
            &recon_bytes(&coded, config.bit_depth),
            &name,
        );
    });
}

/// Key frames every second frame, with an inter frame of unrelated content between them.
#[test]
fn inter_frames_decode_to_the_encoder_recon_over_several_gops() {
    each_case(chroma_cases(), |(index, mut config, name)| {
        config.keyint = core::num::NonZeroU32::new(2).unwrap();
        let seeds: Vec<u32> = (0..3).map(|frame| index as u32 * 4 + frame).collect();
        let coded = code_stream(&config, &seeds);
        let types: Vec<_> = coded.iter().map(|frame| frame.frame_type).collect();
        assert_eq!(types, [FrameType::Key, FrameType::Inter, FrameType::Key]);
        let stream: Vec<u8> = coded
            .iter()
            .flat_map(|frame| frame.temporal_unit.clone())
            .collect();
        let expected: Vec<u8> = coded
            .iter()
            .flat_map(|frame| recon_bytes(frame, config.bit_depth))
            .collect();
        assert_same_samples(&decode(&stream), &expected, &name);
    });
}

/// A monochrome key frame and two inter frames that reference it code luma
/// alone, decode to the encoder recon with every loop filter of the preset
/// row, and write the same bytes on 1, 2 and 8 threads.
#[test]
fn monochrome_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    for (preset, bit_depth) in [(6u8, BitDepth::Ten), (9, BitDepth::Eight)] {
        let stream = |threads: usize| {
            let mut config = config(72, 40, bit_depth, preset, 120);
            config.chroma = PixelFormat::Monochrome;
            config.threads = splot_parallel::ThreadCount::from(threads);
            code_stream(&config, &[3, 4, 5])
        };
        let coded = stream(1);
        let types: Vec<_> = coded.iter().map(|frame| frame.frame_type).collect();
        assert_eq!(types, [FrameType::Key, FrameType::Inter, FrameType::Inter]);
        assert!(
            coded
                .iter()
                .all(|f| f.recon.info().pixel_format().is_monochrome())
        );
        let units: Vec<u8> = coded.iter().flat_map(|f| f.temporal_unit.clone()).collect();
        let expected: Vec<u8> = coded
            .iter()
            .flat_map(|frame| recon_bytes(frame, bit_depth))
            .collect();
        let name = format!("preset {preset}");
        assert_same_samples(&decode(&units), &expected, &name);
        {
            let threads = 2;
            let other: Vec<u8> = stream(threads)
                .iter()
                .flat_map(|f| f.temporal_unit.clone())
                .collect();
            assert!(other == units, "{name}: {threads} threads");
        }
    }
}

/// Parity hiding on, which no preset row turns on: key and inter frames at
/// a full-trial and a candidate-trial preset decode to the encoder recon,
/// with the same bytes on 1, 2 and 8 threads.
#[test]
fn parity_hiding_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case([(1u8, 40, 24), (6, 72, 40)], |(preset, width, height)| {
        let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
            parity_hiding: true,
            ..*crate::test_support::tool_row(preset)
        }));
        let mut config = config(width, height, BitDepth::Ten, preset, 60);
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let stream = |threads: usize| {
            let mut config = config.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let tq = coder.sequence.transform_quant_entropy;
            assert!(tq.enable_parity_hiding);
            (0..4)
                .map(|index| {
                    let plan = crate::gop::plan(index, config.keyint);
                    let source = synthetic_frame(&config, 40 + index as u32);
                    coder.encode_frame(&source, &plan, 60).unwrap()
                })
                .collect::<Vec<_>>()
        };
        let coded = stream(1);
        let units: Vec<u8> = coded.iter().flat_map(|f| f.temporal_unit.clone()).collect();
        let expected: Vec<u8> = coded
            .iter()
            .flat_map(|frame| recon_bytes(frame, BitDepth::Ten))
            .collect();
        assert_same_samples(&decode(&units), &expected, &format!("preset {preset}"));
        each_case([2], |threads| {
            let other: Vec<u8> = stream(threads)
                .iter()
                .flat_map(|f| f.temporal_unit.clone())
                .collect();
            assert!(other == units, "preset {preset}: {threads} threads");
        });
    });
}

/// Parity hiding with TCQ in key and base frames: mid and leaf frames of a
/// mini-GOP hide parity (`allow_parity_hiding`), TCQ frames do not, and the
/// transform-type model of p6 prices levels that hide it. No frame has the
/// step of TCQ, because some frames code without it; the streams decode
/// to the encoder recon with the same bytes on 1, 2 and 8 threads.
#[test]
fn parity_hiding_codes_the_frames_without_tcq() {
    for (width, height, bit_depth, qp) in
        [(136, 72, BitDepth::Eight, 110), (72, 40, BitDepth::Ten, 60)]
    {
        let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
            parity_hiding: true,
            tcq: Levels::by_frame([true, true, false, false]),
            ..*crate::test_support::tool_row(6)
        }));
        assert!(
            params
                .tx_type_model_keep
                .values()
                .iter()
                .all(|&keep| keep > 0)
        );
        let stream = |threads: usize| {
            let mut config = config(width, height, bit_depth, 6, 60);
            config.threads = splot_parallel::ThreadCount::from(threads);
            let coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            carry::planned_stream_of(&config, coder, panning_frame, qp)
        };
        let (units, expected, cores, _) = stream(1);
        let hidden = cores
            .iter()
            .filter_map(|core| core.lossless_info.as_ref())
            .map(|info| (info.allow_tcq, info.allow_parity_hiding))
            .collect::<Vec<_>>();
        assert!(
            hidden.contains(&(false, true)) && hidden.contains(&(true, false)),
            "{hidden:?}"
        );
        assert!(!hidden.contains(&(true, true)));
        let mut quantizers = cores.iter().filter_map(|core| core.quantization_params);
        assert!(quantizers.all(|q| q.base_q_idx == u32::from(qp)));
        assert_same_samples(&decode(&units), &expected, &format!("{bit_depth:?}"));
        {
            let threads = 2;
            assert!(stream(threads).0 == units, "{bit_depth:?} {threads}");
        }
    }
}

/// TCQ on every frame, with its own quantizer step: key and inter frames at a full-trial and a
/// candidate-trial preset, at both bit depths and in every chroma format,
/// decode to the encoder recon, with the same bytes on 1, 2 and 8 threads.
#[test]
fn tcq_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(
        [
            (1u8, 40, 24, BitDepth::Ten, PixelFormat::Yuv420),
            (6, 72, 40, BitDepth::Eight, PixelFormat::Yuv420),
            (6, 48, 32, BitDepth::Ten, PixelFormat::Yuv422),
            (6, 40, 24, BitDepth::Eight, PixelFormat::Yuv444),
        ],
        |(preset, width, height, bit_depth, chroma)| {
            let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
                tcq: Levels::all(true),
                ..*crate::test_support::tool_row(preset)
            }));
            let mut config = config(width, height, bit_depth, preset, 60);
            config.keyint = core::num::NonZeroU32::new(3).unwrap();
            config.chroma = chroma;
            let stream = |threads: usize| {
                let mut config = config.clone();
                config.threads = splot_parallel::ThreadCount::from(threads);
                let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
                assert!(coder.sequence.transform_quant_entropy.enable_tcq);
                (0..4)
                    .map(|index| {
                        let plan = crate::gop::plan(index, config.keyint);
                        let source = synthetic_frame(&config, 40 + index as u32);
                        coder.encode_frame(&source, &plan, 60).unwrap()
                    })
                    .collect::<Vec<_>>()
            };
            let coded = stream(1);
            let units: Vec<u8> = coded.iter().flat_map(|f| f.temporal_unit.clone()).collect();
            let expected: Vec<u8> = coded
                .iter()
                .flat_map(|frame| recon_bytes(frame, bit_depth))
                .collect();
            let name = format!("preset {preset} {bit_depth:?} {chroma:?}");
            let headers = crate::test_support::coded_frame_headers(&units);
            // Luma of a key frame and chroma keep the planned step.
            let coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let chroma_base = coder.sequence.base_uv_ac_delta_q();
            for (_, core) in &headers {
                let key = core.frame_type == Some(splot_core::headers::frame::FrameType::Key);
                let luma = 60 + i32::from(TCQ_QINDEX_OFFSET) * i32::from(!key);
                let q = core.quantization_params.unwrap();
                let coded = [0, q.delta_q_u_ac + chroma_base].map(|d| q.base_q_idx as i32 + d);
                assert_eq!(coded, [luma, 60], "{name}");
            }
            assert_eq!(headers.len(), coded.len(), "{name}");
            assert_same_samples(&decode(&units), &expected, &name);
            each_case([2], |threads| {
                let other: Vec<u8> = stream(threads)
                    .iter()
                    .flat_map(|f| f.temporal_unit.clone())
                    .collect();
                assert!(other == units, "{name}: {threads} threads");
            });
        },
    );
}

/// The p6 row with every offered luma type and `keep` exact type trials.
fn type_model_params(keep: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        tx_type_depth: Levels::all(8),
        tx_type_model_keep: Levels::all(keep),
        ..*crate::test_support::tool_row(6)
    }))
}

/// Four frames (a key frame and the inter frames that reference it) of
/// `config` coded with `params` on `threads` threads.
fn type_model_stream(
    config: &Config,
    params: &'static PresetParams,
    threads: usize,
) -> Vec<CodedFrame> {
    let mut config = config.clone();
    config.keyint = core::num::NonZeroU32::new(3).unwrap();
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
    (0..4)
        .map(|index| {
            let plan = crate::gop::plan(index, config.keyint);
            let source = synthetic_frame(&config, 70 + index as u32);
            coder.encode_frame(&source, &plan, 60).unwrap()
        })
        .collect()
}

/// The type model with one and with two kept types, with the in-loop filters of
/// the p6 row, decodes to the encoder recon at both bit depths and in 4:2:0 and
/// 4:4:4, with the same bytes on 1, 2 and 8 threads.
#[test]
fn type_model_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(
        [
            (2, 72, 40, BitDepth::Eight, PixelFormat::Yuv420),
            (2, 48, 32, BitDepth::Ten, PixelFormat::Yuv420),
            (2, 40, 24, BitDepth::Eight, PixelFormat::Yuv444),
            (1, 72, 40, BitDepth::Eight, PixelFormat::Yuv420),
            (1, 40, 24, BitDepth::Ten, PixelFormat::Yuv444),
        ],
        |(keep, width, height, bit_depth, chroma)| {
            let mut config = config(width, height, bit_depth, 6, 60);
            config.chroma = chroma;
            let params = type_model_params(keep);
            let coded = type_model_stream(&config, params, 1);
            let units: Vec<u8> = coded.iter().flat_map(|f| f.temporal_unit.clone()).collect();
            let expected: Vec<u8> = coded
                .iter()
                .flat_map(|f| recon_bytes(f, bit_depth))
                .collect();
            let name = format!("keep {keep} {bit_depth:?} {chroma:?}");
            assert_same_samples(&decode(&units), &expected, &name);
            each_case([2], |threads| {
                let other: Vec<u8> = type_model_stream(&config, params, threads)
                    .iter()
                    .flat_map(|f| f.temporal_unit.clone())
                    .collect();
                assert!(other == units, "{name}: {threads} threads");
            });
        },
    );
}

/// A `keep` of at least the offered type count codes the exact search of
/// every type: the stream of `keep` 0.
#[test]
fn type_model_keeping_every_type_is_the_exact_search() {
    let config = config(72, 40, BitDepth::Eight, 6, 60);
    let bytes = |keep| -> Vec<u8> {
        type_model_stream(&config, type_model_params(keep), 1)
            .iter()
            .flat_map(|f| f.temporal_unit.clone())
            .collect()
    };
    let exact = bytes(0);
    assert_eq!(bytes(17), exact);
    assert_ne!(bytes(1), exact);
}

/// On blocks of one DC level, horizontal and vertical edges and noise, the
/// exact search of every type picks the model's first type on nearly every
/// DC block, and the exact trials of the model's best two lose at most 0.2%
/// of `D + lambda * R` on the edges and 1.5% on noise (measured 0, 0.07,
/// 0.05 and 0.77%).
#[test]
fn type_model_ranks_the_exact_winner_first_on_constructed_blocks() {
    let mut config = config(64, 64, BitDepth::Eight, 6, 100);
    config.keyint = core::num::NonZeroU32::new(1).unwrap();
    config.threads = splot_parallel::ThreadCount::from(1);
    let max = u32::from(config.bit_depth.max_sample());
    let mut state = 0x9E37_79B9u32;
    for (name, sample) in [
        (
            "dc",
            &mut (|x: usize, y: usize| 60 + ((x / 8 * 7 + y / 8 * 13) % 9) as u32 * 16)
                as &mut dyn FnMut(usize, usize) -> u32,
        ),
        ("horizontal", &mut |_, y| if y % 8 < 3 { 40 } else { 200 }),
        ("vertical", &mut |x, _| if x % 8 < 3 { 40 } else { 200 }),
        ("noise", &mut |_, _| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state % max
        }),
    ] {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|plane| {
            let Some(&size) = sizes.get(plane) else {
                return Vec::new();
            };
            (0..size.height())
                .flat_map(|y| (0..size.width()).map(move |x| (x, y)))
                .map(|(x, y)| if plane == 0 { sample(x, y) as u16 } else { 128 })
                .collect()
        });
        let source = SourceFrame::new(&config, 0, planes).unwrap();
        MODEL_RANKS.with_borrow_mut(Vec::clear);
        let mut coder = IntraFrameCoder::with_preset(&config, type_model_params(0)).unwrap();
        coder
            .encode_frame(&source, &crate::gop::plan(0, config.keyint), 100)
            .unwrap();
        let ranks = MODEL_RANKS.with_borrow(Clone::clone);
        let share =
            |top: usize| ranks.iter().filter(|r| r.0 < top).count() * 100 / ranks.len().max(1);
        let (all, two) = ranks.iter().fold((0, 0), |(a, t), r| (a + r.1, t + r.2));
        let loss = (two - all) * 1000 / all.max(1);
        assert!(ranks.len() > 100, "{name}: {} searches", ranks.len());
        assert!(
            share(1) >= if name == "dc" { 90 } else { 30 },
            "{name}: first {}%",
            share(1)
        );
        assert!(
            loss <= if name == "noise" { 15 } else { 2 },
            "{name}: top-2 loss {loss}/1000"
        );
    }
}

/// RD over every CCTX rotation changes the stream, decodes to the encoder
/// recon at both bit depths (a key frame and the inter frames that
/// reference it, p6 in-loop filters), with the same bytes on 1, 2 and 8
/// threads.
#[test]
fn cctx_rd_over_every_rotation_decodes_to_the_encoder_recon_on_any_thread_count() {
    for (width, height, bit_depth) in [(72, 40, BitDepth::Eight), (48, 32, BitDepth::Ten)] {
        let mut config = config(width, height, bit_depth, 6, 60);
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let stream = |candidates: u8, threads: usize| -> (Vec<u8>, Vec<u8>) {
            let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
                cctx_candidates: candidates,
                ..*crate::test_support::tool_row(6)
            }));
            let mut config = config.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let coded: Vec<_> = (0..4)
                .map(|index| {
                    let plan = crate::gop::plan(index, config.keyint);
                    coder
                        .encode_frame(&synthetic_frame(&config, 110 + index as u32), &plan, 60)
                        .unwrap()
                })
                .collect();
            (
                coded.iter().flat_map(|f| f.temporal_unit.clone()).collect(),
                coded
                    .iter()
                    .flat_map(|f| recon_bytes(f, bit_depth))
                    .collect(),
            )
        };
        CCTX_LATER_ROTATIONS.set(0);
        let (units, expected) = stream(6, 1);
        let name = format!("{bit_depth:?}");
        let later = CCTX_LATER_ROTATIONS.get();
        assert!(later > 0, "{name}: only the least-energy rotation coded");
        assert_same_samples(&decode(&units), &expected, &name);
        assert!(
            stream(1, 1).0 != units,
            "{name}: the wider CCTX search coded the same stream"
        );
        {
            let threads = 2;
            assert!(stream(6, threads).0 == units, "{name}: {threads} threads");
        }
    }
}

/// Explicit CFL alphas with alpha 0 in one plane change the stream, decode
/// to the encoder recon at both bit depths (a key frame and the inter frames
/// that reference it, p6 in-loop filters), with the same bytes on 1, 2 and 8
/// threads.
#[test]
fn cfl_zero_alpha_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let (mut differs, mut total) = (false, 0);
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut config = config(48, 32, bit_depth, 6, 80);
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let stream = |zero: bool, threads: usize| -> (Vec<u8>, Vec<u8>) {
            let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
                cfl_zero_alpha: zero,
                ..*crate::test_support::tool_row(6)
            }));
            let mut config = config.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let coded: Vec<_> = (0..4)
                .map(|index| {
                    let plan = crate::gop::plan(index, config.keyint);
                    coder
                        .encode_frame(&synthetic_frame(&config, 90 + index as u32), &plan, 80)
                        .unwrap()
                })
                .collect();
            (
                coded.iter().flat_map(|f| f.temporal_unit.clone()).collect(),
                coded
                    .iter()
                    .flat_map(|f| recon_bytes(f, bit_depth))
                    .collect(),
            )
        };
        crate::tile_writer::CFL_ZERO_CODED.set(0);
        let (units, expected) = stream(true, 1);
        let coded = crate::tile_writer::CFL_ZERO_CODED.get();
        let name = format!("{bit_depth:?}");
        total += coded;
        assert_same_samples(&decode(&units), &expected, &name);
        differs |= stream(false, 1).0 != units;
        {
            let threads = 2;
            assert!(
                stream(true, threads).0 == units,
                "{name}: {threads} threads"
            );
        }
    }
    assert!(total > 0 && differs, "no leaf coded alpha 0");
}

/// A stream with trials of every ranked intra IST kernel differs from one
/// with the trial of the first kernel and decodes to the encoder recon at both bit depths
/// (a key frame and the inter frames that reference it, p6 in-loop
/// filters), with the same bytes on 1, 2 and 8 threads.
#[test]
fn intra_ist_trials_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let (mut differs, mut chosen) = (false, [0; 4]);
    for (width, height, bit_depth) in [(72, 40, BitDepth::Eight), (48, 32, BitDepth::Ten)] {
        let mut config = config(width, height, bit_depth, 6, 140);
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let stream = |trials: u8, threads: usize| -> (Vec<u8>, Vec<u8>) {
            let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
                intra_ist_trials: trials,
                intra_ist_mode_trials: trials,
                ..*crate::test_support::tool_row(6)
            }));
            let mut config = config.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let coded: Vec<_> = (0..4)
                .map(|index| {
                    let plan = crate::gop::plan(index, config.keyint);
                    coder
                        .encode_frame(&synthetic_frame(&config, 130 + index as u32), &plan, 140)
                        .unwrap()
                })
                .collect();
            (
                coded.iter().flat_map(|f| f.temporal_unit.clone()).collect(),
                coded
                    .iter()
                    .flat_map(|f| recon_bytes(f, bit_depth))
                    .collect(),
            )
        };
        IST_LATER_KERNELS.set([0; 4]);
        let (units, expected) = stream(12, 1);
        let name = format!("{bit_depth:?}");
        let later = IST_LATER_KERNELS.get();
        chosen = core::array::from_fn(|set| chosen[set] + later[set]);
        assert_same_samples(&decode(&units), &expected, &name);
        differs |= stream(1, 1).0 != units;
        {
            let threads = 2;
            assert!(stream(12, threads).0 == units, "{name}: {threads} threads");
        }
    }
    assert!(differs, "more trials coded the same streams");
    assert!(!chosen.contains(&0), "sets of later kernels: {chosen:?}");
}

/// RD trials of the four best DIP predictions, without the angular SATD
/// gate, change the stream against one gated trial, and decode to the
/// encoder recon at both bit depths (a key frame and the inter frames that
/// reference it, p6 in-loop filters), with the same bytes on 1, 2 and 8
/// threads. The 8-bit single-trial stream pins the single-trial path to the
/// bytes main coded with `dip` (FNV-1a golden).
#[test]
fn dip_trials_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let (mut differs, mut more) = (false, 0);
    for (width, height, bit_depth) in [(128, 64, BitDepth::Eight), (96, 64, BitDepth::Ten)] {
        let mut config = config(width, height, bit_depth, 6, 60);
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let stream = |trials: u8, threads: usize| -> (Vec<u8>, Vec<u8>) {
            let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
                dip: true,
                dip_trials: trials,
                short_refresh: false,
                ..*crate::test_support::tool_row(6)
            }));
            let mut config = config.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut coder = IntraFrameCoder::with_preset(&config, params).unwrap();
            let coded: Vec<_> = (0..4)
                .map(|index| {
                    let plan = crate::gop::plan(index, config.keyint);
                    coder
                        .encode_frame(&smooth_frame(&config, 150 + index as u32), &plan, 60)
                        .unwrap()
                })
                .collect();
            (
                coded.iter().flat_map(|f| f.temporal_unit.clone()).collect(),
                coded
                    .iter()
                    .flat_map(|f| recon_bytes(f, bit_depth))
                    .collect(),
            )
        };
        crate::tile_writer::DIP_CODED.set(0);
        let (units, expected) = stream(4, 1);
        let four = crate::tile_writer::DIP_CODED.get();
        let name = format!("{bit_depth:?}");
        assert_same_samples(&decode(&units), &expected, &name);
        let one = stream(1, 1).0;
        if bit_depth == BitDepth::Eight {
            assert_eq!(gm::fnv1a(&one), DIP_ONE_TRIAL_GOLDEN, "{name}: one trial");
        }
        differs |= one != units;
        more += four;
        {
            let threads = 2;
            assert!(stream(4, threads).0 == units, "{name}: {threads} threads");
        }
    }
    assert!(
        differs,
        "four DIP trials coded the streams of one gated trial"
    );
    assert!(
        more > 0,
        "four DIP trials never coded a DIP of the wider search"
    );
}

/// The FNV-1a hash of the 8-bit `dip` stream of one trial, recorded with the
/// quadrants that both binary partition paths share and again for the TCQ
/// multiplier and for `explicit_ref_frame_map`.
const DIP_ONE_TRIAL_GOLDEN: u64 = 12_495_291_130_525_317_373;

/// TCQ off codes no TCQ syntax. Natural content uses TCQ in all frames, screen
/// content in key and base frames. The three fastest screen rows never use it.
#[test]
fn tcq_frames_follow_the_preset() {
    let config = config(16, 16, BitDepth::Eight, 6, 60);
    let off: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tcq: Levels::all(false),
        ..*crate::test_support::tool_row(6)
    }));
    let tq = IntraFrameCoder::with_preset(&config, off)
        .unwrap()
        .sequence
        .transform_quant_entropy;
    assert!(!tq.enable_tcq && !tq.choose_tcq_per_frame);
    let base = Levels::by_frame([true, true, false, false]);
    let all = Levels::all(true);
    assert!(PRESETS.iter().all(|params| params.tcq == all));
    assert!(SCREEN_PRESETS[..8].iter().all(|params| params.tcq == base));
    assert!(
        SCREEN_PRESETS[8..]
            .iter()
            .all(|params| params.tcq == Levels::all(false))
    );
}

#[test]
fn coding_is_deterministic_and_lower_qp_costs_more_bits() {
    let fine = code(&config(96, 80, BitDepth::Eight, 6, 40), 7);
    let again = code(&config(96, 80, BitDepth::Eight, 6, 40), 7);
    let coarse = code(&config(96, 80, BitDepth::Eight, 6, 200), 7);
    assert_eq!(fine.temporal_unit, again.temporal_unit);
    assert!(fine.temporal_unit.len() > coarse.temporal_unit.len());
}

/// A superblock search from one state finds the same tree and cost twice:
/// trials roll back completely and no decision depends on hidden state.
#[test]
fn superblock_search_is_deterministic_and_rolls_back() {
    for (preset, chroma) in [3, 10].into_iter().flat_map(|p| CHROMAS.map(|c| (p, c))) {
        let mut config = config(40, 24, BitDepth::Ten, preset, 90);
        config.chroma = chroma;
        let source = synthetic_frame(&config, 5);
        let frame = IntraFrameCoder::new(&config).unwrap();
        let params = &frame.preset;
        let tx = tx_choice::key_frame_tx_params(params, crate::preset::PresetContext::default());
        let header = FrameFilterParams::default();
        let core =
            build_key_frame_header(&frame.sequence, 90, 0, &header, tx, &FrameTiles::default())
                .unwrap();
        let mut writer =
            KeyFrameTileWriter::new(&frame.sequence, &core, &refs_for(&frame.sequence), 0).unwrap();
        let padded = install_source(writer.syntax_mut(), &source, frame.chroma);
        let lambda = Lambda::from_qindex(90, config.bit_depth).unwrap();
        let mut coder =
            SourceResidualCoder::new(padded.subsampling(), 90, config.bit_depth, params, lambda);
        let mut search = |coder: &mut SourceResidualCoder<'_>| {
            writer
                .search_superblock(|syntax, root| {
                    let mut trial = TrialCoder::new(syntax, coder, params, lambda, None);
                    search_partition(&mut trial, root, params, lambda)
                })
                .unwrap()
        };
        let first = search(&mut coder);
        assert_eq!(first, search(&mut coder), "preset {preset} {chroma:?}");
        coder.levels_buf = vec![i32::MAX; 1024];
        assert_eq!(first, search(&mut coder), "preset {preset} {chroma:?}");
        assert!(
            matches!(
                first.0,
                PartitionTree::Split { .. } | PartitionTree::Sdp { .. }
            ),
            "preset {preset} {chroma:?}"
        );
    }
}

/// AVM decodes every coded frame to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_coded_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (index, mut config, name) in chroma_cases() {
        config.keyint = core::num::NonZeroU32::new(3).unwrap();
        let seeds: Vec<u32> = (0..4).map(|seed| index as u32 * 4 + seed).collect();
        let units: Vec<Vec<u8>> = code_stream(&config, &seeds)
            .into_iter()
            .map(|frame| frame.temporal_unit)
            .collect();
        let avm = avm_decode(
            &avmdec,
            &units,
            (config.width, config.height),
            config.bit_depth,
            &format!("frame{index}{:?}", config.chroma),
        );
        assert!(avm == decode(&units.concat()), "{name}: AVM output differs");
    }
}

impl IntraFrameCoder {
    /// Codes one frame and commits it.
    pub(crate) fn encode_frame(
        &mut self,
        source: &SourceFrame,
        plan: &GopFrame,
        qp: u16,
    ) -> Result<CodedFrame> {
        self.plan_grain(
            &crate::gop::GopStep::Code(*plan),
            grain::GrainInput::new(source, None),
        )?;
        let mut coded = self.code_frame(source, plan, qp, &[])?;
        self.commit(&mut coded)?;
        Ok(coded)
    }
}

/// Codes `frames` frames through the [`Encoder`]; returns the temporal units
/// and the encoder reconstructions in display order.
fn encode_stream(config: &Config, frames: u32) -> (Vec<Vec<u8>>, Vec<u8>) {
    encode_frames(
        config,
        (0..frames).map(|seed| synthetic_frame(config, seed)),
    )
}

/// [`encode_stream`] of `frames`.
fn encode_frames(
    config: &Config,
    frames: impl Iterator<Item = SourceFrame>,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let frames: Vec<SourceFrame> = frames.collect();
    let count = frames.len() as u32;
    let (packets, recons) = encode_layers(config, frames);
    let pts: Vec<u64> = packets.iter().map(|packet| packet.pts).collect();
    assert_eq!(pts, (0..u64::from(count)).collect::<Vec<_>>());
    let coded: usize = packets.iter().map(|packet| packet.stats.len()).sum();
    assert_eq!(coded, count as usize);
    let units = packets.into_iter().map(|packet| packet.data).collect();
    (units, recons.into_values().flatten().collect())
}

/// `(preset, keyint, frames, width, height, bit depth)`: presets 9, 7 and 8
/// code mini-GOPs of 2, 4 and 4 frames in 64x64 superblocks, 6 and 3 code 4
/// and 8 frames in 128x128 superblocks; no keyint is a multiple of them, and
/// the last mini-GOP of each stream is short.
const MINI_GOP_CASES: [(u8, u32, u32, u32, u32, BitDepth); 6] = [
    (9, 6, 9, 40, 24, BitDepth::Ten),
    (6, 7, 11, 33, 17, BitDepth::Eight),
    (6, 10, 8, 24, 16, BitDepth::Ten),
    (3, 11, 13, 24, 16, BitDepth::Eight),
    (7, 9, 9, 40, 24, BitDepth::Ten),
    (8, 5, 10, 33, 17, BitDepth::Eight),
];

/// [`MINI_GOP_CASES`] in 4:2:0; 4:2:2 and 4:4:4 skip presets 3 and 8.
fn mini_gop_cases(chroma: PixelFormat) -> impl Iterator<Item = (u8, u32, u32, u32, u32, BitDepth)> {
    let all = chroma == PixelFormat::Yuv420;
    MINI_GOP_CASES
        .into_iter()
        .filter(move |case| all || ![3, 8].contains(&case.0))
}

fn mini_gop_stream(
    case: (u8, u32, u32, u32, u32, BitDepth),
    chroma: PixelFormat,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let (preset, keyint, frames, width, height, bit_depth) = case;
    let mut config = config(width, height, bit_depth, preset, 120);
    config.keyint = core::num::NonZeroU32::new(keyint).unwrap();
    config.chroma = chroma;
    encode_stream(&config, frames)
}

#[test]
fn mini_gops_decode_to_the_encoder_recon_in_display_order() {
    each_case(CHROMAS, |chroma| {
        for case in mini_gop_cases(chroma) {
            let (units, expected) = mini_gop_stream(case, chroma);
            let name = format!("{case:?} {chroma:?}");
            assert_same_samples(&decode(&units.concat()), &expected, &name);
        }
    });
}

/// 520 frames in mini-GOPs of 8 and one key-frame period wrap the 8-bit
/// order hint twice; the decoder derives each planned `OrderHint` and
/// outputs the encoder recon.
#[test]
fn order_hints_wrap_and_decode_to_the_encoder_recon() {
    let mut config = config(8, 8, BitDepth::Eight, Preset::MAX, 120);
    config.keyint = core::num::NonZeroU32::new(600).unwrap();
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 8);
    let (mut units, mut recons) = (Vec::new(), BTreeMap::new());
    let mut queued = 520;
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            let unit = match step {
                crate::gop::GopStep::Code(plan) => {
                    let source = synthetic_frame(&config, plan.display_index as u32);
                    let coded = coder.encode_frame(&source, &plan, 120).unwrap();
                    recons.insert(plan.display_index, recon_bytes(&coded, config.bit_depth));
                    coded.temporal_unit
                }
                crate::gop::GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => coder
                    .show_existing_frame(
                        slot,
                        None,
                        crate::gop::ShowExistingFlags::REGULAR,
                        display_index,
                    )
                    .unwrap(),
            };
            units.push(unit);
        }
    }
    assert_eq!(recons.len(), 520);
    let expected: Vec<u8> = recons.into_values().flatten().collect();
    assert_same_samples(&decode(&units.concat()), &expected, "order hint wrap");
}

/// AVM decodes mini-GOP streams to the encoder reconstructions.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_mini_gops_like_splot() {
    let avmdec = required_avm_decoder();
    for chroma in CHROMAS {
        for (index, case) in mini_gop_cases(chroma).enumerate() {
            let (units, expected) = mini_gop_stream(case, chroma);
            let (_, _, _, width, height, bit_depth) = case;
            let name = format!("gop{index}{chroma:?}");
            let avm = avm_decode(&avmdec, &units, (width, height), bit_depth, &name);
            assert!(avm == expected, "{case:?} {chroma:?}: AVM output differs");
        }
    }
}

/// A stateless texture: a ripple, a ramp, and hashed noise at `(x, y)`.
fn texture(x: i64, y: i64, plane: usize, max: u32) -> u16 {
    let hash = (x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B)) as u32;
    let ripple = ((x * x / 7 + y * 5).rem_euclid(61)) as u32 * max / 160;
    let ramp = ((x + 2 * y + plane as i64 * 17).rem_euclid(300)) as u32 * max / 600;
    ((ripple + ramp + (hash >> 7) % (max / 10 + 1)) % (max + 1)) as u16
}

/// Frame `index` of a texture panning by `(4, 2)` luma samples per frame.
fn panning_frame(config: &Config, index: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (sx, sy) = match plane {
            0 => (0, 0),
            _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
        };
        let (dx, dy) = (i64::from(4 * index) >> sx, i64::from(2 * index) >> sy);
        (0..size.height() as i64)
            .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
            .map(|(x, y)| texture(x + dx, y + dy, plane, max))
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// A panning texture codes inter frames far below the key frame, and the
/// stream decodes to the encoder recon at both bit depths and superblock sizes.
#[test]
fn panning_content_codes_cheap_inter_frames() {
    for (width, height, bit_depth, preset) in
        [(96, 64, BitDepth::Eight, 8), (72, 40, BitDepth::Ten, 6)]
    {
        let config = config(width, height, bit_depth, preset, 100);
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        let coded: Vec<CodedFrame> = (0..3)
            .map(|index| {
                let plan = crate::gop::plan(u64::from(index), config.keyint);
                coder
                    .encode_frame(&panning_frame(&config, index), &plan, 100)
                    .unwrap()
            })
            .collect();
        let name = format!("{width}x{height} {bit_depth:?} preset {preset}");
        let key = coded[0].temporal_unit.len();
        for frame in &coded[1..] {
            assert!(
                frame.temporal_unit.len() * 3 < key,
                "{name}: inter frame of {} bytes, key frame {key}",
                frame.temporal_unit.len()
            );
        }
        let stream: Vec<u8> = coded.iter().flat_map(|f| f.temporal_unit.clone()).collect();
        let expected: Vec<u8> = coded
            .iter()
            .flat_map(|f| recon_bytes(f, bit_depth))
            .collect();
        assert_same_samples(&decode(&stream), &expected, &name);
    }
}

/// Whether `choice` predicts with the global motion of its references:
/// `GLOBALMV` or `GLOBAL_GLOBALMV`.
pub(super) fn is_global(choice: &LeafChoice) -> bool {
    match choice.inter {
        Some(InterPrediction::Single(modes)) => modes.mode == InterMode::Global,
        Some(InterPrediction::Compound(modes)) => {
            modes.mode == crate::encoder_syntax::CompoundMode::GlobalGlobal
        }
        _ => false,
    }
}

/// Leaf counts of a random tree: intra; each single-reference mode; single
/// leaves with a reference other than the first; each compound mode in
/// [`COMPOUND_MODES`] order; skip mode; same-reference compound; a nonzero
/// second-DRL index of list 1; a nonzero `jmvd_scale_mode`; a coded
/// `interp_filter` other than `EIGHTTAP`; a `NEWMV` below the frame
/// precision; an adaptive-MVD `NEWMV`; a TIP leaf; a compound leaf coding
/// `use_optflow = 1`; a compound leaf coding `use_refinemv = 1`; a warp leaf;
/// a `LOCALWARP` and an `EXTENDWARP` leaf; a coded six-parameter and a coded
/// high-precision `DELTAWARP` leaf; a `WARPMV` leaf with a difference; a
/// `COMPOUND_WEDGE`, a `COMPOUND_DIFFWTD` and a weighted `COMPOUND_AVERAGE`
/// compound leaf; a smooth and a wedge inter-intra leaf; an implicit and an
/// explicit BAWP leaf; an adaptive-MVD compound leaf; a `WARPMV` inter-intra
/// leaf; a compound `LOCALWARP` leaf.
type Coverage = [usize; COVERAGE_SLOTS];
/// The slots of [`Coverage`].
const COVERAGE_SLOTS: usize = 38;

/// A random partition tree of `node`: single-reference, compound and
/// skip-mode inter leaves of every mode, DRL index and random vectors of up
/// to 40 samples, and `DC_PRED` intra leaves.
fn random_tree(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    rng: &mut Rng,
    coverage: &mut Coverage,
) -> core::result::Result<PartitionTree, TileWriterError> {
    let options = syntax.partition_options(node)?;
    let mut partitions = Vec::new();
    for partition in PARTITIONS {
        if options.allows(partition) && codable_children(syntax, node, partition)?.is_some() {
            partitions.push(partition);
        }
    }
    if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
        partitions = vec![implied];
    }
    let partition = if partitions.contains(&Partition::None) && rng.below(4) == 0 {
        Partition::None
    } else {
        partitions[rng.below(partitions.len() as u64) as usize]
    };
    if partition == Partition::None {
        return random_leaf(syntax, node, rng, coverage).map(PartitionTree::Leaf);
    }
    let mut children = Vec::new();
    for child in syntax.children(node, partition)? {
        children.push(if syntax.in_frame(child) {
            random_tree(syntax, child, rng, coverage)?
        } else {
            PartitionTree::Leaf(LeafChoice::DC)
        });
    }
    Ok(PartitionTree::Split {
        kind: partition,
        children,
    })
}

fn random_leaf(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    rng: &mut Rng,
    coverage: &mut Coverage,
) -> core::result::Result<LeafChoice, TileWriterError> {
    let leaf = syntax.leaf(node)?;
    let filter = INTERP_FILTERS[rng.below(3) as usize];
    let mut choice = random_modes(syntax, &leaf, rng, coverage, filter);
    let partitions = syntax.luma_tx_partitions(&leaf)?;
    if let Some(prediction) = choice.inter {
        if partitions.len() > 1 {
            choice.tx_partition = partitions[rng.below(partitions.len() as u64) as usize];
            coverage[18] += usize::from(choice.tx_partition != TxPartition::None);
        }
        let saved = syntax.snapshot(node)?;
        let prediction = crate::tile_writer::snap_prediction(syntax, &leaf, prediction)?;
        let mut priced = RateSink::adapting();
        syntax.price_inter_modes(&leaf, prediction, &mut priced)?;
        syntax.plan_inter_leaf(&leaf, prediction)?;
        let mut written = RateSink::adapting();
        let mvds = syntax.write_inter_modes(&leaf, &mut written)?;
        syntax.write_mvds(&mvds, &mut written)?;
        assert_eq!(priced.bits, written.bits, "{prediction:?}");

        let coded = syntax.price_interp_filter(&leaf, prediction, &mut priced)?;
        syntax.write_interp_filter(&leaf, &mut written)?;
        assert_eq!(priced.bits, written.bits, "{prediction:?}");
        coverage[15] += usize::from(coded && filter != INTERP_FILTERS[0]);
        syntax.restore(&saved)?;
    }
    Ok(choice)
}

fn random_modes(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    rng: &mut Rng,
    coverage: &mut Coverage,
    filter: splot_recon::InterpolationFilter,
) -> LeafChoice {
    if !syntax.inter_allowed(leaf) || (syntax.intra_allowed(leaf) && rng.below(5) == 0) {
        coverage[0] += 1;
        return LeafChoice::DC;
    }
    let step = syntax.mv_step();
    let drls = syntax.drl_count() as u64;
    let mut component = || (rng.below(81) as i32 - 40) * 8 + (rng.below(4) as i32) * step;
    let mvs = [(); 2].map(|()| MotionVector {
        row: component(),
        col: component(),
    });
    if syntax.skip_mode_allowed(leaf) && rng.below(6) == 0 {
        coverage[11] += 1;
        let drl = rng.below(drls) as usize;
        return LeafChoice::inter(InterPrediction::SkipMode { drl });
    }
    if syntax.compound_allowed(leaf) && rng.below(3) != 0 {
        let pairs = syntax.compound_pairs();
        let rarest = (0..COMPOUND_MODES.len())
            .min_by_key(|&mode| coverage[5 + mode])
            .unwrap();
        for attempt in 0..8 {
            let refs = pairs[rng.below(pairs.len() as u64) as usize];
            let mode = (rarest + attempt) % COMPOUND_MODES.len();
            let amvd = syntax.adaptive_mvd() && Rng(rng.0.rotate_left(29)).below(3) == 0;
            let modes = CompoundModes {
                refs,
                mode: COMPOUND_MODES[mode],
                drl: [rng.below(drls) as usize, rng.below(drls) as usize],
                mvs,
                jmvd_scale_mode: rng.below(u64::from(JMVD_SCALE_MODES)) as u8
                    % if amvd {
                        JMVD_AMVD_SCALE_MODES
                    } else {
                        JMVD_SCALE_MODES
                    },
                amvd,
                filter,
                optflow: false,
                refinemv: false,
                local_warp: false,
                blend: CompoundType::default(),
            };
            if syntax.compound_bases(leaf, &modes).is_err() {
                continue;
            }
            let near = syntax.near_near_mvs(leaf, refs).unwrap();
            for index in 0..drls * drls {
                let drl = [(index / drls) as usize, (index % drls) as usize];
                let prediction = InterPrediction::Compound(CompoundModes {
                    mode: crate::encoder_syntax::CompoundMode::NearNear,
                    drl,
                    ..modes
                });
                let derived = syntax.inter_mvs(leaf, prediction).ok();
                let listed = near.iter().find(|(at, _)| *at == drl).map(|&(_, mvs)| mvs);
                assert_eq!(listed, derived, "{refs:?} {drl:?}");
            }
            assert!(pairs.contains(&(0, 1)), "{pairs:?}");
            let singles = [refs.0, refs.1].map(|list| syntax.single_mvs(leaf, list).unwrap());
            for (drl, mvs) in near {
                assert_eq!([0, 1].map(|list| singles[list].near[drl[list]]), mvs);
            }
            let global = InterPrediction::Compound(CompoundModes {
                mode: crate::encoder_syntax::CompoundMode::GlobalGlobal,
                ..modes
            });
            let derived = syntax.inter_mvs(leaf, global).unwrap();
            assert_eq!([0, 1].map(|list| singles[list].global), derived);
            if modes.amvd && modes.mode == crate::encoder_syntax::CompoundMode::JointNew {
                let refused = CompoundModes {
                    jmvd_scale_mode: JMVD_AMVD_SCALE_MODES,
                    ..modes
                };
                assert!(
                    syntax.compound_bases(leaf, &refused).is_err(),
                    "{refused:?}"
                );
            }
            let new_new = crate::encoder_syntax::CompoundMode::NewNew;
            let refused = CompoundModes {
                local_warp: true,
                ..modes
            };
            if modes.mode != new_new {
                let prediction = InterPrediction::Compound(refused);
                assert!(syntax.inter_mvs(leaf, prediction).is_err(), "{refused:?}");
            }
            let local = CompoundModes {
                mode: new_new,
                drl: [0; 2],
                jmvd_scale_mode: 0,
                filter: splot_recon::InterpolationFilter::EightTap,
                ..refused
            };
            if syntax
                .inter_mvs(leaf, InterPrediction::Compound(local))
                .is_ok()
            {
                coverage[37] += 1;
                return LeafChoice::inter(InterPrediction::Compound(local));
            }
            let mut side = Rng(rng.0.rotate_left(17));
            let (reads_optflow, ..) = syntax.compound_refinements(leaf, modes).unwrap();
            let modes = CompoundModes {
                optflow: reads_optflow && side.below(4) != 0,
                ..modes
            };
            let (_, reads_refinemv, _) = syntax.compound_refinements(leaf, modes).unwrap();
            let modes = CompoundModes {
                refinemv: reads_refinemv && side.below(4) != 0,
                ..modes
            };
            let types = syntax.compound_types(leaf, modes).unwrap();
            let blend = match side.below(4) {
                0 | 1 if types.cwp.is_some() => CompoundType::Average {
                    cwp: 1 + side.below(u64::from(MAX_CWP_NUM) - 1) as u8,
                },
                2 if types.wedge => CompoundType::Wedge {
                    index: side.below(68) as u8,
                    sign: side.below(2) == 1,
                },
                3 if types.masked => CompoundType::DiffWeighted {
                    inverse: side.below(2) == 1,
                },
                _ => CompoundType::default(),
            };
            for (refused, unreadable) in [
                (CompoundType::Average { cwp: 1 }, types.cwp.is_none()),
                (CompoundType::Average { cwp: MAX_CWP_NUM }, true),
                (
                    CompoundType::Wedge {
                        index: 0,
                        sign: true,
                    },
                    !types.wedge,
                ),
                (
                    CompoundType::Wedge {
                        index: 68,
                        sign: false,
                    },
                    true,
                ),
                (CompoundType::DiffWeighted { inverse: true }, !types.masked),
            ] {
                let refused = CompoundModes {
                    blend: refused,
                    ..modes
                };
                if unreadable {
                    let prediction = InterPrediction::Compound(refused);
                    assert!(syntax.inter_mvs(leaf, prediction).is_err(), "{refused:?}");
                }
            }
            let modes = CompoundModes { blend, ..modes };
            coverage[20] += usize::from(modes.optflow);
            coverage[21] += usize::from(modes.refinemv);
            coverage[28] += usize::from(matches!(blend, CompoundType::Wedge { .. }));
            coverage[29] += usize::from(matches!(blend, CompoundType::DiffWeighted { .. }));
            coverage[30] += usize::from(matches!(blend, CompoundType::Average { cwp } if cwp > 0));
            coverage[5 + mode] += 1;
            coverage[12] += usize::from(refs.0 == refs.1);
            coverage[13] += usize::from(modes.drl[1] > 0 && mode < 2);
            coverage[14] += usize::from(modes.jmvd_scale_mode > 0 && mode == 4);
            coverage[35] += usize::from(modes.amvd && mode != 3 && mode != 0);
            return LeafChoice::inter(InterPrediction::Compound(modes));
        }
    }
    if syntax.tip_allowed(leaf).unwrap() && rng.below(4) == 0 {
        coverage[19] += 1;
        let mode = [InterMode::Near, InterMode::New][rng.below(2) as usize];
        let precisions = syntax.newmv_precisions(leaf).unwrap();
        let pick = rng.below(precisions.len() as u64 + 2) as usize;
        let new = mode == InterMode::New;
        return LeafChoice::inter(InterPrediction::Single(InterModes {
            ref_frame: syntax.reference_count(),
            mode,
            drl: rng.below(drls) as usize,
            mv: mvs[0],
            filter,
            precision: precisions.get(pick).copied().filter(|_| new),
            amvd: new && pick == precisions.len() && syntax.adaptive_mvd(),
            interintra: None,
            bawp: None,
        }));
    }
    let mode = [InterMode::Near, InterMode::Global, InterMode::New][rng.below(3) as usize];
    coverage[1 + mode as usize] += 1;
    let drl = rng.below(drls) as usize;
    let ref_frame = rng.below(syntax.reference_count() as u64) as usize;
    coverage[4] += usize::from(ref_frame > 0);
    let modes = InterModes {
        ref_frame,
        mode,
        drl,
        mv: mvs[0],
        filter,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    };
    if mode == InterMode::New {
        let precisions = syntax.newmv_precisions(leaf).unwrap();
        let pick = rng.below(precisions.len() as u64 + 2) as usize;
        let coarse = InterModes {
            precision: precisions.get(pick).copied(),
            amvd: pick == precisions.len() && syntax.adaptive_mvd(),
            ..modes
        };
        coverage[16] += usize::from(coarse.precision.is_some());
        coverage[17] += usize::from(coarse.amvd);
        let coarse = random_interintra(syntax, leaf, rng, coverage, coarse);
        return random_warp_or(syntax, leaf, rng, coverage, InterPrediction::Single(coarse));
    }
    let modes = random_interintra(syntax, leaf, rng, coverage, modes);
    random_warp_or(syntax, leaf, rng, coverage, InterPrediction::Single(modes))
}

/// `modes` with a random BAWP whose § 7.13.3.25 template lies inside the
/// reference in three of four draws of a side generator
/// where the leaf reads it, else a random inter-intra prediction in half the
/// draws where the leaf reads it, a wedge in half of those where it
/// reads one; `rng` stays as it was.
fn random_interintra(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    rng: &Rng,
    coverage: &mut Coverage,
    modes: InterModes,
) -> InterModes {
    let mut side = Rng(rng.0.rotate_left(41));
    if side.below(4) != 0 && syntax.bawp_reads(leaf, modes).unwrap_or(false) {
        let explicit_scale = [None, None, Some(true), Some(false)][side.below(4) as usize];
        let chroma = side.below(2) == 0 && leaf.has_chroma();
        let bawp = InterModes {
            bawp: Some(Bawp {
                explicit_scale,
                chroma,
            }),
            ..modes
        };
        if syntax
            .inter_mvs(leaf, InterPrediction::Single(bawp))
            .is_ok()
        {
            coverage[33] += usize::from(explicit_scale.is_none());
            coverage[34] += usize::from(explicit_scale.is_some());
            return bawp;
        }
    }
    let (reads, reads_wedge) = syntax.interintra_reads(leaf).unwrap();
    if !reads || side.below(2) == 0 {
        return modes;
    }
    let wedge = (reads_wedge && side.below(2) == 0).then(|| side.below(68) as u8);
    coverage[31] += usize::from(wedge.is_none());
    coverage[32] += usize::from(wedge.is_some());
    InterModes {
        interintra: Some(InterIntra {
            mode: side.below(u64::from(INTERINTRA_MODES)) as u8,
            wedge,
        }),
        ..modes
    }
}

/// A random warp leaf in two of three draws of a side generator, which
/// leaves `rng` as it was, else `single`.
fn random_warp_or(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    rng: &Rng,
    coverage: &mut Coverage,
    single: InterPrediction,
) -> LeafChoice {
    let mut side = Rng(rng.0.rotate_left(29));
    let mv = MotionVector {
        row: (side.below(161) as i32 - 80) * 2,
        col: (side.below(161) as i32 - 80) * 2,
    };
    let warp = if side.below(3) == 0 {
        None
    } else {
        warp::random_warp(syntax, leaf, &mut side, mv, coverage)
    };
    LeafChoice::inter(warp.unwrap_or(single))
}

/// The first frames of a four-frame mini-GOP with frame 1, which references
/// frames 0, 2 and 4, coded from random partitions, modes, references and
/// vectors: the temporal units and the samples a decoder outputs.
fn random_inter_stream(config: &Config, seed: u64) -> (Vec<Vec<u8>>, Vec<u8>, Coverage) {
    inter_stream_with(config, seed, random_tree)
}

/// [`random_inter_stream`] with the trees of frame 1 from `tree`.
fn inter_stream_with(
    config: &Config,
    seed: u64,
    tree: impl FnMut(
        &mut IntraTileSyntax,
        PartitionNode,
        &mut Rng,
        &mut Coverage,
    ) -> core::result::Result<PartitionTree, TileWriterError>,
) -> (Vec<Vec<u8>>, Vec<u8>, Coverage) {
    inter_stream_of(config, seed, panning_frame, tree)
}

/// [`inter_stream_with`] of the frames `frame(config, display_index)`.
fn inter_stream_of(
    config: &Config,
    seed: u64,
    frame: fn(&Config, u32) -> SourceFrame,
    mut tree: impl FnMut(
        &mut IntraTileSyntax,
        PartitionNode,
        &mut Rng,
        &mut Coverage,
    ) -> core::result::Result<PartitionTree, TileWriterError>,
) -> (Vec<Vec<u8>>, Vec<u8>, Coverage) {
    let RateControlMode::ConstantQp { qp } = config.rate_control else {
        unreachable!("these tests code at a constant qp")
    };
    let qindex = u32::from(qp);
    let mut row = *crate::test_support::tool_row(config.preset.get());
    for (field, value) in &config.preset_overrides {
        row.set(field, value).unwrap();
    }
    if qp == 0 {
        row.set_lossless();
    }
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        mvd_tools: [true; 3],
        opfl: true,
        refinemv: true,
        warp: 1,
        global_motion: 1,
        compound_types: 2,
        implicit_mask: true,
        interintra: true,
        bawp: true,
        ..row
    }));
    let mut coder = IntraFrameCoder::with_preset(config, preset).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut units = Vec::new();
    let mut expected = Vec::new();
    let mut plan = None;
    for step in steps {
        let crate::gop::GopStep::Code(planned) = step else {
            continue;
        };
        if planned.display_index == 1 {
            plan = Some(planned);
            break;
        }
        let coded = coder
            .encode_frame(&frame(config, planned.display_index as u32), &planned, qp)
            .unwrap();
        if planned.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let plan = plan.unwrap();
    let mut tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        qindex,
    );
    if qp == 0 {
        tools.0.tx_mode = splot_core::headers::frame::TxMode::Only4x4;
    }
    (tools.1, tools.2.2) = (true, true);
    tools.2.7 = gm::random_models(seed);
    let filters = FrameFilterParams::default();
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            qindex,
            &filters,
            tools,
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let source = frame(config, 1);
    let padded = install_source(writer.syntax_mut(), &source, coder.chroma);
    let lambda = Lambda::from_qindex(qindex, config.bit_depth).unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        qindex,
        config.bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(&plan, qindex);
    let mut rng = Rng(seed);
    let mut coverage = [0; COVERAGE_SLOTS];
    while writer.next_superblock_root().is_some() {
        let tree = writer
            .search_superblock(|syntax, root| tree(syntax, root, &mut rng, &mut coverage))
            .unwrap();
        writer
            .write_superblock(
                &SuperblockDecision {
                    tree,
                    segment: None,
                    bru_mode: None,
                },
                &mut residual,
            )
            .unwrap();
    }
    let (tile, recon) = writer.finish().unwrap();
    let unit = plan
        .temporal_unit(
            &coder.sequence,
            &coder.state.references,
            (qindex, &filters, tools),
            &core,
            (&[&tile], 1),
            (&[], &[], ExtendedLayerId::BASE),
        )
        .unwrap();
    expected.extend(raw_bytes(
        recon.samples().iter().map(Vec::as_slice),
        config.bit_depth,
    ));
    units.push(unit);
    (units, expected, coverage)
}

/// `(width, height, bit depth, preset, qp)` of the random inter streams: both
/// superblock sizes, both bit depths, frame edges, and a qp that skips.
const RANDOM_INTER_CASES: [(u32, u32, BitDepth, u8, u16); 5] = [
    (200, 104, BitDepth::Eight, 10, 90),
    (96, 72, BitDepth::Ten, 6, 160),
    (33, 17, BitDepth::Eight, 9, 250),
    (144, 80, BitDepth::Ten, 9, 60),
    (192, 128, BitDepth::Ten, 10, 40),
];

/// [`RANDOM_INTER_CASES`] in every chroma format.
fn random_inter_cases() -> impl Iterator<Item = (usize, Config, String)> {
    format_cases(&RANDOM_INTER_CASES, &[0, 1, 2, 3])
}

/// Random inter leaves over three references, with NEWMV vectors coded by the
/// MV writer, decode to the writer's reconstruction.
#[test]
fn random_inter_leaves_decode_to_the_writer_recon() {
    let mut total = [0; COVERAGE_SLOTS];
    let coverages = each_case(random_inter_cases(), |(index, config, name)| {
        let (units, expected, coverage) = random_inter_stream(&config, 0x5EED + index as u64);
        assert_same_samples(&decode(&units.concat()), &expected, &name);
        coverage
    });
    for coverage in coverages {
        for (sum, count) in total.iter_mut().zip(coverage) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|&count| count >= 3), "coverage {total:?}");
}

/// AVM decodes random and searched inter frames like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_inter_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (index, config, name) in random_inter_cases() {
        let (width, height, bit_depth) = (config.width, config.height, config.bit_depth);
        let RateControlMode::ConstantQp { qp } = config.rate_control else {
            unreachable!("these tests code at a constant qp")
        };
        let (units, expected, _) = random_inter_stream(&config, 0x5EED + index as u64);
        let tag = format!("{index}{:?}", config.chroma);
        let avm = avm_decode(
            &avmdec,
            &units,
            (width, height),
            bit_depth,
            &format!("random{tag}"),
        );
        assert!(avm == expected, "random {name}: AVM output differs");
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        let units: Vec<Vec<u8>> = (0..4)
            .map(|frame| {
                let plan = crate::gop::plan(u64::from(frame), config.keyint);
                coder
                    .encode_frame(&panning_frame(&config, frame), &plan, qp)
                    .unwrap()
                    .temporal_unit
            })
            .collect();
        let avm = avm_decode(
            &avmdec,
            &units,
            (width, height),
            bit_depth,
            &format!("pan{tag}"),
        );
        assert!(
            avm == decode(&units.concat()),
            "panning {name}: AVM output differs"
        );
    }
}

/// Searches and writes every superblock of frame `plan` of `coder` from
/// `source` at qp 90; each search runs twice from one state and must find the
/// same tree, so inter trials roll back too. Returns the trees.
fn search_frame(
    coder: &IntraFrameCoder,
    plan: &GopFrame,
    source: &SourceFrame,
    bit_depth: BitDepth,
) -> Vec<PartitionTree> {
    search_frame_counting(coder, plan, source, bit_depth).0
}

/// Counts the coded luma blocks with a secondary transform and the coded
/// chroma pairs with a cross-chroma transform.
struct ToolCount<'a, 'b>(&'a mut SourceResidualCoder<'b>, [usize; 2]);

impl ResidualCoder for ToolCount<'_, '_> {
    fn palette_map(
        &mut self,
        samples: &crate::encoder_syntax::Samples,
        leaf: &crate::encoder_syntax::LeafBlock,
        palette: &crate::encoder_syntax::Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.0.palette_map(samples, leaf, palette)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        self.0.code(syntax, tx)
    }

    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let decision = self.0.code_luma(syntax, tx, tx_types)?;
        self.1[0] += usize::from(decision.ist != crate::encoder_syntax::Ist::OFF);
        Ok(decision)
    }

    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        blocks: [&TransformBlock; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        let decisions = self.0.code_chroma_pair(syntax, blocks)?;
        self.1[1] += usize::from(decisions[0].cctx != 0);
        Ok(decisions)
    }
}

/// [`search_frame`] and the number of coded luma blocks with IST and of
/// chroma pairs with CCTX.
fn search_frame_counting(
    coder: &IntraFrameCoder,
    plan: &GopFrame,
    source: &SourceFrame,
    bit_depth: BitDepth,
) -> (Vec<PartitionTree>, [usize; 2]) {
    search_frame_at(coder, plan, source, (bit_depth, 90))
}

/// [`search_frame_counting`] at `qindex`.
fn search_frame_at(
    coder: &IntraFrameCoder,
    plan: &GopFrame,
    source: &SourceFrame,
    (bit_depth, qindex): (BitDepth, u16),
) -> (Vec<PartitionTree>, [usize; 2]) {
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            u32::from(qindex),
            &FrameFilterParams::default(),
            crate::gop::frame_tools(
                (&coder.preset, crate::preset::PresetContext::default()),
                &coder.tiles,
                u32::from(qindex),
            ),
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let padded = install_source(writer.syntax_mut(), source, coder.chroma);
    let lambda = Lambda::from_qindex(qindex.into(), bit_depth).unwrap();
    let motion = MotionSearch::new(
        writer.syntax(),
        &padded,
        (&coder.preset, crate::preset::PresetContext::default()),
        lambda,
        Vec::new(),
    )
    .unwrap();
    let bv_search =
        crate::intrabc::BvSearch::of_source(&padded, writer.syntax().superblock_size4() * 4);
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        u32::from(qindex),
        bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(plan, u32::from(qindex));
    residual.intrabc = (core.allow_intrabc == Some(true)).then_some(&bv_search);
    let (mut trees, mut counts) = (Vec::new(), [0; 2]);
    while writer.next_superblock_root().is_some() {
        let mut search = || {
            writer
                .search_superblock(|syntax, root| {
                    let mut trial = TrialCoder::new(
                        syntax,
                        &mut residual,
                        &coder.preset,
                        lambda,
                        motion.as_ref(),
                    );
                    search_partition(&mut trial, root, &coder.preset, lambda)
                })
                .unwrap()
                .0
        };
        let tree = search();
        assert_eq!(tree, search());
        let mut counting = ToolCount(&mut residual, counts);
        writer
            .write_superblock(
                &SuperblockDecision {
                    tree: tree.clone(),
                    segment: None,
                    bru_mode: None,
                },
                &mut counting,
            )
            .unwrap();
        counts = counting.1;
        trees.push(tree);
    }
    (trees, counts)
}

/// An inter-frame search is repeatable and picks inter leaves for panning
/// content.
#[test]
fn inter_superblock_search_is_deterministic_and_rolls_back() {
    for chroma in CHROMAS {
        inter_search_rolls_back(chroma);
    }
}

fn inter_search_rolls_back(chroma: PixelFormat) {
    let mut config = config(64, 40, BitDepth::Ten, 9, 90);
    config.chroma = chroma;
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    coder
        .encode_frame(
            &panning_frame(&config, 0),
            &crate::gop::plan(0, config.keyint),
            90,
        )
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let trees = search_frame(&coder, &plan, &panning_frame(&config, 1), config.bit_depth);
    let inter = |choice: &LeafChoice| choice.inter.is_some();
    assert!(trees.iter().map(|tree| leaves(tree, inter)).sum::<usize>() > 0);
}

/// The middle frame of a mini-GOP over content with fresh noise per frame
/// averages its past and future references: the search picks compound and
/// skip-mode leaves, and both roll back.
#[test]
fn b_frame_search_picks_compound_and_skip_mode_leaves() {
    let config = config(64, 48, BitDepth::Eight, 6, 90);
    let max = u32::from(config.bit_depth.max_sample());
    let frame = |index: u32| {
        let mut planes = panning_frame(&config, index).samples();
        for (plane, samples) in planes.iter_mut().enumerate() {
            for (at, sample) in samples.iter_mut().enumerate() {
                let noise = u32::from(texture(at as i64, i64::from(index) * 7919, plane, max / 3));
                *sample = (u32::from(*sample) + noise).min(max) as u16;
            }
        }
        SourceFrame::new(&config, u64::from(index), planes).unwrap()
    };
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    for step in steps {
        let crate::gop::GopStep::Code(plan) = step else {
            continue;
        };
        if plan.display_index == 2 {
            let trees = search_frame(&coder, &plan, &frame(2), config.bit_depth);
            let compound = |choice: &LeafChoice| {
                matches!(
                    choice.inter,
                    Some(InterPrediction::Compound(_) | InterPrediction::SkipMode { .. })
                )
            };
            let count: usize = trees.iter().map(|tree| leaves(tree, compound)).sum();
            assert!(count > 0, "{trees:?}");
            return;
        }
        coder
            .encode_frame(&frame(plan.display_index as u32), &plan, 90)
            .unwrap();
    }
    unreachable!("the mini-GOP codes display frame 2");
}

/// The leaves of `tree` that `keep` accepts.
fn leaves(tree: &PartitionTree, keep: impl Fn(&LeafChoice) -> bool + Copy) -> usize {
    tree.count_leaves(&keep)
}

/// `(width, height, bit depth, preset, qp, (cols_log2, rows_log2))`: 2x1, 1x2,
/// 2x2 and 4x2 tiles at odd sizes, both bit depths and both superblock sizes.
type TileCase = (u32, u32, BitDepth, u8, u16, (u8, u8));

const TILE_CASES: [TileCase; 4] = [
    (200, 72, BitDepth::Eight, 10, 120, (1, 0)),
    (40, 140, BitDepth::Ten, 6, 90, (0, 1)),
    (136, 72, BitDepth::Eight, 9, 100, (1, 1)),
    (197, 67, BitDepth::Ten, 10, 150, (2, 1)),
];

/// Codes a key frame and two inter frames of panning content in the tiles of
/// `case` on `threads` threads, with the search limits `params` in place of
/// the case's preset row when given; returns the units and the encoder recon.
fn tiled_stream(
    case: TileCase,
    threads: usize,
    params: Option<&'static PresetParams>,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let (width, height, bit_depth, preset, qp, (cols_log2, rows_log2)) = case;
    let mut config = config(width, height, bit_depth, preset, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2,
        rows_log2,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let preset = params.unwrap_or(crate::test_support::tool_row(config.preset.get()));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let coded: Vec<CodedFrame> = (0..3)
        .map(|index| {
            let plan = crate::gop::plan(u64::from(index), config.keyint);
            coder
                .encode_frame(&panning_frame(&config, index), &plan, qp)
                .unwrap()
        })
        .collect();
    let expected = coded
        .iter()
        .flat_map(|frame| recon_bytes(frame, bit_depth))
        .collect();
    (
        coded.into_iter().map(|f| f.temporal_unit).collect(),
        expected,
    )
}

#[test]
fn multi_tile_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    for case in TILE_CASES {
        let (units, expected) = tiled_stream(case, 2, None);
        assert_same_samples(&decode(&units.concat()), &expected, &format!("{case:?}"));
        let (single, _) = tiled_stream((case.0, case.1, case.2, case.3, case.4, (0, 0)), 1, None);
        assert_ne!(units, single, "{case:?}: the tile layout changes no byte");
        if case == TILE_CASES[3] {
            for threads in [1, 8] {
                assert!(
                    tiled_stream(case, threads, None).0 == units,
                    "{threads} threads"
                );
            }
        }
    }
}

/// Multi-tile wavefront mini-GOP with delta-q, segmentation, compound modes,
/// TIP, warp, loop filters and film grain enabled together writes identical
/// bytes on 1, 2 and 8 threads and decodes to the encoder recon.
#[test]
fn all_tools_decode_alike_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 136, BitDepth::Ten, 9, 150);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        config.film_grain = true;
        config.threads = splot_parallel::ThreadCount::from(threads);
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            wavefront: true,
            segmentation: 1,
            compound_types: 2,
            implicit_mask: true,
            tip: 2,
            warp: 1,
            ..*crate::test_support::tool_row(9)
        }));
        let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        carry::planned_stream_of(&config, coder, panning_frame, 150)
    };
    let (one, expected, ..) = stream(1);
    let ctx = splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::new(
        splot_parallel::ThreadCount::from(1),
    ))
    .unwrap();
    let mut decoded = Vec::new();
    ctx.decode_raw_bytes(
        &one,
        splot_decode::DecodeOptions::default().with_skip_film_grain(true),
        &mut decoded,
    )
    .unwrap();
    assert_same_samples(&decoded, &expected, "all tools");
    for threads in [2, 8] {
        assert!(stream(threads).0 == one, "{threads} threads");
    }
}

/// Preset 9 refining to eighth samples in frames up to `base_q_idx` 100.
static EIGHTH_PEL: std::sync::LazyLock<PresetParams> = std::sync::LazyLock::new(|| PresetParams {
    subpel_depth: 3,
    eighth_pel_max_qindex: 100,
    ..*crate::test_support::tool_row(9)
});

/// [`EIGHTH_PEL`] refining to quarter samples.
static QUARTER_PEL: std::sync::LazyLock<PresetParams> = std::sync::LazyLock::new(|| PresetParams {
    subpel_depth: 2,
    ..*EIGHTH_PEL
});

/// Equal quantizer steps relative to the sample range give equal preset
/// contexts: 10 bits reach a step at a qindex 48 higher.
#[test]
fn preset_context_does_not_depend_on_the_bit_depth() {
    let [eight, ten] = [BitDepth::Eight, BitDepth::Ten]
        .map(|depth| IntraFrameCoder::new(&config(72, 8, depth, 6, 90)).unwrap());
    for plan in [0, 1].map(|index| crate::gop::plan(index, Config::new(72, 8).keyint)) {
        for qindex in [56, 104, 105, 192, 193] {
            assert_eq!(
                eight.preset_context(&plan, qindex),
                ten.preset_context(&plan, qindex + 48),
                "{qindex}"
            );
        }
    }
}

/// Eighth-pel refinement up to the preset's quantizer threshold: the search
/// picks odd vector components, the stream decodes to the encoder recon, and
/// 1, 2 and 8 threads write the same bytes. Above the threshold the frames
/// are the quarter-pel frames of `subpel_depth` 2.
#[test]
fn eighth_pel_vectors_decode_to_the_encoder_recon_on_any_thread_count() {
    let case = (72, 8, BitDepth::Eight, 9, 100, (1, 0));
    let (one, expected) = tiled_stream(case, 1, Some(&*EIGHTH_PEL));
    assert_same_samples(&decode(&one.concat()), &expected, "eighth-pel");
    {
        let threads = 2;
        let (units, _) = tiled_stream(case, threads, Some(&*EIGHTH_PEL));
        assert!(units == one, "{threads} threads");
    }
    let above = (72, 8, BitDepth::Eight, 9, 101, (1, 0));
    assert_eq!(
        tiled_stream(above, 1, Some(&*EIGHTH_PEL)).0,
        tiled_stream(above, 1, Some(&*QUARTER_PEL)).0
    );
    for (qp, is_quarter) in [(148, false), (149, true)] {
        let ten = (72, 8, BitDepth::Ten, 9, qp, (1, 0));
        assert_eq!(
            tiled_stream(ten, 1, Some(&*EIGHTH_PEL)).0
                == tiled_stream(ten, 1, Some(&*QUARTER_PEL)).0,
            is_quarter,
            "10 bits at {qp}"
        );
    }
    let never: &'static PresetParams = Box::leak(Box::new(PresetParams {
        eighth_pel_max_qindex: 0,
        ..*EIGHTH_PEL
    }));
    let fine = (72, 8, BitDepth::Ten, 9, 40, (1, 0));
    assert!(
        tiled_stream(fine, 1, Some(never)).0 == tiled_stream(fine, 1, Some(&*QUARTER_PEL)).0,
        "a limit of zero never codes eighth-pel vectors"
    );
    let config = config(72, 8, BitDepth::Eight, 9, 90);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    coder.preset = *EIGHTH_PEL;
    let key = crate::gop::plan(0, config.keyint);
    coder
        .encode_frame(&panning_frame(&config, 0), &key, 90)
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let trees = search_frame(&coder, &plan, &panning_frame(&config, 1), config.bit_depth);
    let odd = |choice: &LeafChoice| match choice.inter {
        Some(InterPrediction::Single(modes)) if modes.mode == InterMode::New => {
            modes.mv.row % 2 != 0 || modes.mv.col % 2 != 0
        }
        _ => false,
    };
    assert!(trees.iter().map(|tree| leaves(tree, odd)).sum::<usize>() > 0);
}

/// AVM decodes multi-tile key and inter frames to the encoder reconstructions.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_multi_tile_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (index, case) in TILE_CASES.into_iter().enumerate() {
        let (units, expected) = tiled_stream(case, 4, None);
        let (width, height, bit_depth, ..) = case;
        let avm = avm_decode(
            &avmdec,
            &units,
            (width, height),
            bit_depth,
            &format!("tiles{index}"),
        );
        assert!(avm == expected, "{case:?}: AVM output differs");
    }
}

#[path = "intra_frame_carry_tests.rs"]
mod carry;
#[path = "intra_frame_ccso_tests.rs"]
mod ccso;
#[path = "intra_frame_cdef_skip_tests.rs"]
mod cdef_skip;
#[path = "intra_frame_compound_tests.rs"]
mod compound;
#[path = "intra_frame_content_tests.rs"]
mod content;
#[path = "intra_frame_crop_tests.rs"]
mod crop;
#[path = "intra_frame_decoder_model_tests.rs"]
mod decoder_model;
#[path = "intra_frame_delta_q_tests.rs"]
mod delta_q;
#[path = "intra_frame_embedded_layers_tests.rs"]
mod embedded_layers;
#[path = "intra_frame_ext_sdp_tests.rs"]
mod ext_sdp;
#[path = "intra_frame_extended_layer_atlas_tests.rs"]
mod extended_layer_atlas;
#[path = "intra_frame_filter_tiles_tests.rs"]
mod filter_tiles;
#[path = "intra_frame_gdf_tests.rs"]
mod gdf;
#[path = "intra_frame_gm_tests.rs"]
mod gm;
#[path = "intra_frame_grain_denoise_tests.rs"]
mod grain_denoise_streams;
#[path = "intra_frame_grain_tests.rs"]
mod grain_streams;
#[path = "intra_frame_grain_update_tests.rs"]
mod grain_update_streams;
#[path = "intra_frame_inter_ist_tests.rs"]
mod inter_ist;
#[path = "intra_frame_inter_tx_tests.rs"]
mod inter_tx;
#[path = "intra_tools_tests.rs"]
mod intra_tools;
#[path = "intrabc_inter_tests.rs"]
mod intrabc_inter;
#[path = "intra_frame_large_inter_tests.rs"]
mod large_inter;
#[path = "intra_frame_layer_records_tests.rs"]
mod layer_records;
#[path = "intra_frame_level_tests.rs"]
mod level;
#[path = "intra_frame_lossless_tests.rs"]
mod lossless;
#[path = "intra_frame_mds_tests.rs"]
mod mds;
#[path = "intra_frame_mfh_tests.rs"]
mod mfh;
#[path = "intra_frame_mvpred_tests.rs"]
mod mvpred;
#[path = "intra_frame_profile_tests.rs"]
mod profile;
#[path = "intra_frame_qm_tests.rs"]
mod qm;
#[path = "intra_frame_refine_tests.rs"]
mod refine;
#[path = "intra_frame_repeat_tests.rs"]
mod repeat;
#[path = "intra_frame_restriction_tests.rs"]
mod restriction;
#[path = "intra_frame_segmentation_tests.rs"]
mod segmentation;
#[path = "intra_frame_speed_tests.rs"]
mod speed;
#[path = "intra_frame_still_tests.rs"]
mod still;
#[path = "intra_frame_switch_tests.rs"]
mod switch;
#[path = "intra_frame_tf_tests.rs"]
mod tf;
#[path = "intra_frame_tile_group_tests.rs"]
mod tile_group;
#[path = "intra_frame_tile_layout_tests.rs"]
mod tile_layout;
#[path = "intra_frame_tip_tests.rs"]
mod tip;
#[path = "intra_frame_tlayer_tests.rs"]
mod tlayer;
#[path = "intra_frame_warp_tests.rs"]
mod warp;
#[path = "intra_frame_wavefront_tests.rs"]
mod wavefront_search;
#[path = "intra_frame_wienerns_tests.rs"]
mod wienerns;

#[path = "ext_partition_tests.rs"]
mod ext_partitions;
#[path = "sb256_tests.rs"]
mod sb256;
#[path = "sdp_tests.rs"]
mod sdp;

/// The list references of a frame map to display indices from its order
/// hints, which count from the last key frame; an unused reference maps to
/// none.
#[test]
fn order_hints_map_references_to_display_pairs() {
    let mut planner = crate::gop::GopPlanner::new(core::num::NonZeroU32::new(5).unwrap(), 4);
    let plans: Vec<GopFrame> = [1, 4, 4]
        .into_iter()
        .flat_map(|len| planner.plan(len).unwrap())
        .filter_map(|step| match step {
            GopStep::Code(plan) => Some(plan),
            GopStep::ShowExisting { .. } => None,
        })
        .collect();
    let plan = |display| {
        plans
            .iter()
            .find(|plan| plan.display_index == display)
            .unwrap()
    };
    let pairs = |display, hints: &[u32]| reference_pairs(plan(display), hints).collect::<Vec<_>>();
    assert_eq!(
        pairs(3, &[2, 4, 0, u32::MAX]),
        [Some((3, 2)), Some((3, 4)), Some((3, 0)), None]
    );
    assert_eq!(plan(7).order_hint, 2, "frame 5 is a key frame");
    assert_eq!(pairs(7, &[1, 3]), [Some((7, 6)), Some((7, 8))]);
}

/// A 72x40 panning stream at preset 6 with custom config tweaks.
fn panning_p6_stream(
    (chroma, bit_depth): (PixelFormat, BitDepth),
    frames: u32,
    threads: usize,
    configure: impl FnOnce(&mut Config),
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut cfg = config(72, 40, bit_depth, 6, 150);
    cfg.chroma = chroma;
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    configure(&mut cfg);
    encode_frames(&cfg, (0..frames).map(|index| panning_frame(&cfg, index)))
}

#[test]
fn resolve_rejects_unencodable_sample_aspect_ratio() {
    let mut config = Config::new(64, 64);
    config.content.sample_aspect_ratio = Some((u32::MAX, 1));
    assert!(config.resolve().is_err());
    assert!(crate::Encoder::new(config).is_err());
}
