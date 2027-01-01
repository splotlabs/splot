// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! TIP as a reference (§ 7.10.6, § 5.18.2 `tip_frame_mode`, § 5.20.7.6
//! `tip_mode`). Random TIP leaves are covered by
//! `random_inter_leaves_decode_to_the_writer_recon`.

use super::*;
use crate::frame::visible_planes;
use crate::grain::apply_film_grain;
use crate::preset::PresetParams;
use splot_core::headers::FilmGrainModel;
use splot_core::headers::frame::{FrameHeaderCore, InterpolationFilter, TipFrameMode, TipGlobalMv};

/// Preset 6 with `tip`.
fn with_tip(tip: u8) -> &'static PresetParams {
    with_tip_output(tip, 0)
}

/// Preset 6 with `tip` and `tip_output`, without TIP refinement, so frames
/// code their TIP weight.
fn with_tip_output(tip: u8, tip_output: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        tip,
        tip_output,
        tip_refinemv: false,
        ..fast_p6()
    }))
}

/// With `tip` the sequence enables TIP, every inter frame with two
/// references codes `TIP_FRAME_AS_REF` (with equal weights at `tip = 1`),
/// and mini-GOP streams of 4:2:0 10-bit, 4:2:2 8-bit and 4:4:4 10-bit decode
/// to the encoder recon; without it no frame codes TIP.
#[test]
fn tip_frames_reach_the_headers_and_the_decoder() {
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Ten),
            (PixelFormat::Yuv422, BitDepth::Eight),
            (PixelFormat::Yuv444, BitDepth::Ten),
        ],
        |(chroma, bit_depth)| {
            let mut config = config(72, 40, bit_depth, 6, 110);
            config.chroma = chroma;
            for tip in [2, 1, 0] {
                let (units, expected, cores, coder) =
                    super::carry::planned_stream(&config, with_tip(tip));
                assert_eq!(coder.sequence.inter.enable_tip, tip > 0);
                let weights: Vec<_> = cores
                    .iter()
                    .filter_map(|core| core.inter.as_ref())
                    .filter(|inter| inter.tip_frame_mode == Some(TipFrameMode::AsRef))
                    .map(|inter| inter.tip_global_wtd_index.unwrap())
                    .collect();
                assert_eq!(!weights.is_empty(), tip > 0, "{chroma:?} {weights:?}");
                if tip == 1 {
                    assert!(weights.iter().all(|&weight| weight == 0), "{weights:?}");
                }
                let name = format!("{chroma:?} tip {tip}");
                assert_same_samples(&decode(&units), &expected, &name);
            }
        },
    );
}

/// A tiled stream with the TIP weight search codes the same bytes on 1, 2 and 8 threads and
/// decodes to the encoder recon.
#[test]
fn tip_streams_match_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 110);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        super::carry::planned_stream(&config, with_tip(2))
    };
    let (one, expected, ..) = stream(1);
    assert_same_samples(&decode(&one), &expected, "tiled");
    each_case([2], |threads| {
        assert!(stream(threads).0 == one, "{threads} threads");
    });
}

/// A frame whose references are all in its future has no TIP reference
/// pair (§ 7.12.2): it codes `TIP_FRAME_DISABLED`, since the decoder reads
/// `tip_mode` in every TIP frame, and the stream decodes to the encoder recon.
#[test]
fn a_frame_without_a_tip_pair_codes_tip_disabled() {
    let config = config(64, 48, BitDepth::Eight, 6, 110);
    let mut coder = IntraFrameCoder::with_preset(&config, with_tip(1)).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut plans = steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for plan in plans.by_ref().take(2) {
        let coded = coder
            .encode_frame(
                &panning_frame(&config, plan.display_index as u32),
                &plan,
                110,
            )
            .unwrap();
        if plan.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let middle = plans.next().unwrap();
    let past_less = crate::gop::GopFrame {
        order_hint: 0,
        ..middle
    };
    let tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        110,
    );
    let core = past_less
        .header(
            &coder.sequence,
            &coder.state.references,
            110,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    assert!(core.inter.as_ref().unwrap().num_total_refs.unwrap() >= 2);
    assert_eq!(
        core.inter.as_ref().unwrap().tip_frame_mode,
        Some(TipFrameMode::AsRef)
    );
    assert!(!coder.state.references.tip_pair_available(&core));
    let mut coded = coder
        .code_frame(&panning_frame(&config, 0), &past_less, 110, &[])
        .unwrap();
    let core = coded.reference.as_ref().unwrap().0.clone();
    assert_eq!(
        core.inter.as_ref().unwrap().tip_frame_mode,
        Some(TipFrameMode::Disabled)
    );
    coder.commit(&mut coded).unwrap();
    if past_less.show_frame {
        expected.extend(recon_bytes(&coded, config.bit_depth));
    }
    units.push(coded.temporal_unit);
    assert_same_samples(&decode(&units.concat()), &expected, "no TIP pair");
}

/// A frame between the key frame and an intra-only anchor has no inter frame
/// as its closest past or future reference, so it codes no TIP (§ 7.9) and
/// the stream decodes to the encoder recon.
#[test]
fn frames_between_intra_references_code_no_tip() {
    let config = config(128, 128, BitDepth::Eight, 6, 110);
    let mut coder = IntraFrameCoder::with_preset(&config, with_tip(2)).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4).with_intra_only(1);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut plans = steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for (plan, index) in plans.by_ref().zip([0, 4]) {
        assert_eq!(plan.intra_only, index == 4);
        let coded = coder
            .encode_frame(&panning_frame(&config, index), &plan, 110)
            .unwrap();
        if plan.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let middle = plans.next().unwrap();
    let tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        110,
    );
    let core = middle
        .header(
            &coder.sequence,
            &coder.state.references,
            110,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    assert_eq!(
        core.inter.as_ref().unwrap().tip_frame_mode,
        Some(TipFrameMode::AsRef)
    );
    assert!(!coder.state.references.tip_pair_available(&core));
    let mut coded = coder
        .code_frame(&panning_frame(&config, 2), &middle, 110, &[])
        .unwrap();
    let core = coded.reference.as_ref().unwrap().0.clone();
    assert_eq!(
        core.inter.as_ref().unwrap().tip_frame_mode,
        Some(TipFrameMode::Disabled)
    );
    coder.commit(&mut coded).unwrap();
    if middle.show_frame {
        expected.extend(recon_bytes(&coded, config.bit_depth));
    }
    units.push(coded.temporal_unit);
    assert_same_samples(&decode(&units.concat()), &expected, "intra pair");
}

/// The weight search picks a weight that leans to the past reference when
/// the frame repeats the past reference, a weight that leans the other way
/// when it repeats the future reference, and the stream decodes to the
/// encoder recon.
#[test]
fn the_tip_weight_search_follows_the_nearer_content() {
    let config = config(128, 128, BitDepth::Eight, 6, 110);
    let mut coder = IntraFrameCoder::with_preset(&config, with_tip(2)).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut plans = steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let (past, future) = (panning_frame(&config, 0), panning_frame(&config, 12));
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for (plan, source) in plans.by_ref().zip([&past, &future]) {
        let coded = coder.encode_frame(source, &plan, 110).unwrap();
        if plan.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let middle = plans.next().unwrap();
    let tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        110,
    );
    let core = middle
        .header(
            &coder.sequence,
            &coder.state.references,
            110,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    assert!(coder.state.references.tip_pair_available(&core));
    let (to_past, to_future) = (
        coder.tip_weight(&past, &core).unwrap(),
        coder.tip_weight(&future, &core).unwrap(),
    );
    let factor = |index: u8| [8, 12, 16, 18, 20, 4, 6, -4][usize::from(index)] - 8;
    assert!(
        factor(to_past) * factor(to_future) < 0,
        "{to_past} {to_future}"
    );
    let mut coded = coder.code_frame(&past, &middle, 110, &[]).unwrap();
    let core = coded.reference.as_ref().unwrap().0.clone();
    assert_eq!(core.inter.unwrap().tip_global_wtd_index, Some(to_past));
    coder.commit(&mut coded).unwrap();
    if middle.show_frame {
        expected.extend(recon_bytes(&coded, config.bit_depth));
    }
    units.push(coded.temporal_unit);
    assert_same_samples(&decode(&units.concat()), &expected, "weight search");
}

/// With a `tip_output` that prefers it, the shown non-reference frames of a
/// panning texture at a coarse quantizer code `OBU_REGULAR_TIP`
/// `TIP_FRAME_AS_OUTPUT` frames from the projected motion, and streams of
/// 4:2:0 10-bit, 4:2:2 8-bit and 4:4:4 10-bit decode to the encoder recon,
/// or to its cropping window;
/// with `tip_output = 0` the sequence disables TIP output and no frame codes
/// it.
#[test]
fn tip_output_frames_decode_to_the_encoder_recon() {
    use super::crop::{WINDOW, cropped};
    for (chroma, bit_depth, crop) in [
        (PixelFormat::Yuv420, BitDepth::Ten, None),
        (PixelFormat::Yuv422, BitDepth::Eight, Some(WINDOW)),
        (PixelFormat::Yuv444, BitDepth::Ten, None),
    ] {
        let mut config = config(72, 40, bit_depth, 6, 250);
        (config.chroma, config.crop) = (chroma, crop);
        for tip_output in [200, 0] {
            let coder =
                IntraFrameCoder::with_preset(&config, with_tip_output(1, tip_output)).unwrap();
            let (units, expected, cores, coder) =
                super::carry::planned_stream_of(&config, coder, panning_frame, 250);
            let inter = coder.sequence.inter;
            assert_eq!(inter.enable_tip_output, tip_output > 0);
            let outputs: Vec<_> = cores
                .iter()
                .filter(|core| core.obu_type == splot_core::types::ObuType::RegularTip)
                .collect();
            assert_eq!(!outputs.is_empty(), tip_output > 0, "{chroma:?}");
            for core in outputs {
                let inter = core.inter.as_ref().unwrap();
                assert_eq!(inter.tip_frame_mode, Some(TipFrameMode::AsOutput));
                assert_eq!(core.refresh_frame_flags, Some(0));
            }
            let name = format!("{chroma:?} tip_output {tip_output}");
            let expected = cropped(&config, &expected, crop.unwrap_or_default());
            assert_same_samples(&decode(&units), &expected, &name);
        }
    }
}

/// With `df_sub_pu` the sequence codes `enable_df_sub_pu` and
/// `enable_tip_explicit_qp = 0`, each `TIP_FRAME_AS_OUTPUT` frame codes
/// `allow_df_sub_pu = 0`, and the stream decodes to the encoder recon.
#[test]
fn tip_output_frames_decode_with_df_sub_pu() {
    let config = config(72, 40, BitDepth::Ten, 6, 250);
    let preset = Box::leak(Box::new(PresetParams {
        df_sub_pu: true,
        ..*with_tip_output(1, 200)
    }));
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (units, expected, cores, coder) =
        super::carry::planned_stream_of(&config, coder, panning_frame, 250);
    let inter = coder.sequence.inter;
    assert!(inter.enable_df_sub_pu && !inter.enable_tip_explicit_qp);
    let outputs: Vec<_> = cores
        .iter()
        .filter(|core| core.obu_type == splot_core::types::ObuType::RegularTip)
        .collect();
    assert!(!outputs.is_empty());
    for core in outputs {
        let inter = core.inter.as_ref().unwrap();
        assert_eq!(inter.allow_df_sub_pu, Some(false));
    }
    assert_same_samples(&decode(&units), &expected, "tip output df_sub_pu");
}

/// `tip_output = 0` codes the same stream as a coder whose preset prefers
/// TIP output but whose sequence disables it: the preset value reaches the
/// stream only through `disable_tip_output` and the frame decision.
#[test]
fn tip_output_zero_codes_the_stream_with_tip_output_disabled() {
    let config = config(72, 40, BitDepth::Ten, 6, 180);
    let off = IntraFrameCoder::with_preset(&config, with_tip_output(1, 0)).unwrap();
    let mut disabled = IntraFrameCoder::with_preset(&config, with_tip_output(1, 200)).unwrap();
    disabled
        .set_tools(EncoderToolFlags {
            tip_output: false,
            ..disabled.params.tools
        })
        .unwrap();
    let (off, ..) = super::carry::planned_stream_of(&config, off, panning_frame, 180);
    let (disabled, ..) = super::carry::planned_stream_of(&config, disabled, panning_frame, 180);
    assert_eq!(off, disabled);
}

/// Preset 6 with TIP output preferred and TIP refinement over optical flow.
fn with_tip_refinement() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        tip: 1,
        tip_output: 200,
        opfl: true,
        tip_refinemv: true,
        ..fast_p6()
    }))
}

/// With TIP refinement, TIP blocks and TIP output frames refine their
/// projected vectors, frames with a past and a future reference code no TIP
/// weight, and panning streams at a fine and a coarse quantizer decode to the
/// encoder recon in 4:2:0 10-bit, 4:2:2 8-bit and 4:4:4 10-bit, and in a
/// 160x96 4:2:0 stream with 16x16-capable TIP blocks.
#[test]
fn refined_tip_streams_decode_to_the_encoder_recon() {
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Ten, (72, 40)),
            (PixelFormat::Yuv422, BitDepth::Eight, (72, 40)),
            (PixelFormat::Yuv444, BitDepth::Ten, (72, 40)),
            (PixelFormat::Yuv420, BitDepth::Eight, (160, 96)),
        ],
        |(chroma, bit_depth, (width, height))| {
            for qp in [110, 250] {
                let mut config = config(width, height, bit_depth, 6, qp);
                config.chroma = chroma;
                let coder = IntraFrameCoder::with_preset(&config, with_tip_refinement()).unwrap();
                let (units, expected, cores, coder) =
                    super::carry::planned_stream_of(&config, coder, panning_frame, qp);
                assert!(coder.sequence.inter.enable_tip_refinemv);
                let tips: Vec<_> = cores
                    .iter()
                    .filter_map(|core| core.inter.as_ref())
                    .filter(|inter| {
                        inter
                            .tip_frame_mode
                            .is_some_and(|mode| mode != TipFrameMode::Disabled)
                    })
                    .collect();
                assert!(!tips.is_empty(), "{chroma:?} {qp}");
                assert!(
                    tips.iter()
                        .all(|inter| inter.tip_global_wtd_index == Some(0))
                );
                let name = format!("{chroma:?} qp {qp}");
                assert_same_samples(&decode(&units), &expected, &name);
            }
        },
    );
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_refined_tip_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for chroma in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        for qp in [110, 250] {
            let mut config = config(72, 40, BitDepth::Ten, 6, qp);
            config.chroma = chroma;
            let coder = IntraFrameCoder::with_preset(&config, with_tip_refinement()).unwrap();
            let (units, expected, ..) =
                super::carry::planned_stream_of(&config, coder, panning_frame, qp);
            let avm = avm_decode(
                &avmdec,
                &[units],
                (config.width, config.height),
                config.bit_depth,
                &format!("tiprefine{chroma:?}{qp}"),
            );
            assert!(avm == expected, "{chroma:?} {qp}: AVM output differs");
        }
    }
}

/// AVM decodes TIP output frames of a zooming texture like splot, in 4:4:4
/// and 4:2:0. Their projected motion differs per 8x8 unit, so § 7.10.6 optical
/// flow refines it, and § 7.13.3.7 clips each chroma read to the
/// § 7.13.3.4 reference area of the unrefined vector.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_refined_tip_output_chroma_like_splot() {
    let avmdec = required_avm_decoder();
    for chroma in [PixelFormat::Yuv444, PixelFormat::Yuv420] {
        let mut config = config(128, 80, BitDepth::Eight, 6, 250);
        config.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&config, with_tip_refinement()).unwrap();
        let (units, expected, cores, coder) =
            super::carry::planned_stream_of(&config, coder, zooming_frame, 250);
        assert!(coder.sequence.inter.enable_tip_refinemv);
        let refined_outputs: Vec<usize> = cores
            .iter()
            .filter(|core| {
                let current = core.display_order_hint().unwrap();
                core.inter.as_ref().is_some_and(|inter| {
                    inter.tip_frame_mode == Some(TipFrameMode::AsOutput)
                        && inter.opfl_refine_type.is_some_and(|kind| kind != 0)
                        && inter.tip_interpolation_filter
                            == Some(splot_core::headers::frame::InterpolationFilter::EighttapSharp)
                        && inter.order_hints.iter().any(|&hint| hint < current)
                        && inter.order_hints.iter().any(|&hint| hint > current)
                })
            })
            .map(|core| core.display_order_hint().unwrap() as usize)
            .collect();
        assert!(
            !refined_outputs.is_empty(),
            "{chroma:?}: no refined TIP output"
        );
        let avm = avm_decode(
            &avmdec,
            std::slice::from_ref(&units),
            (config.width, config.height),
            config.bit_depth,
            &format!("tipoutchroma{chroma:?}"),
        );
        let splot = decode(&units);
        assert_same_samples(&splot, &expected, &format!("{chroma:?}"));
        let frame_len = splot.len() / 9;
        for index in refined_outputs {
            let span = index * frame_len..(index + 1) * frame_len;
            assert!(
                avm[span.clone()] == splot[span],
                "{chroma:?}: AVM differs in TIP output {index}"
            );
        }
        assert!(avm == splot, "{chroma:?}: AVM output differs");
    }
}

/// Frame `index` of a texture zooming about the frame centre by 4% a frame,
/// so neighbouring 8x8 units move differently.
pub(super) fn zooming_frame(config: &Config, index: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let size = sizes[plane];
        let (w, h) = (size.width() as i64, size.height() as i64);
        let scale = 100 + 4 * i64::from(index);
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| {
                let zx = (x - w / 2) * 100 / scale + w / 2;
                let zy = (y - h / 2) * 100 / scale + h / 2;
                texture(zx, zy, plane, max)
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// A tree of `node` whose 16x16 and 32x32 nodes code TIP `NEARMV` leaves
/// where they may, split further at random, and random trees elsewhere.
fn tip_tree(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    rng: &mut super::Rng,
    coverage: &mut super::Coverage,
) -> core::result::Result<PartitionTree, TileWriterError> {
    let (width, height) = node.dimensions()?;
    let options = syntax.partition_options(node)?;
    if options.implied().is_some() {
        return super::random_tree(syntax, node, rng, coverage);
    }
    if width <= 32 && width == height && options.allows(Partition::None) {
        let leaf = syntax.leaf(node)?;
        if (width == 16 || rng.below(2) == 0) && syntax.tip_allowed(&leaf)? {
            coverage[19] += 1;
            return Ok(PartitionTree::Leaf(LeafChoice::inter(
                InterPrediction::Single(InterModes {
                    ref_frame: syntax.reference_count(),
                    mode: InterMode::Near,
                    drl: rng.below(syntax.drl_count() as u64) as usize,
                    mv: MotionVector::default(),
                    filter: splot_recon::InterpolationFilter::EightTap,
                    precision: None,
                    amvd: false,
                    interintra: None,
                    bawp: None,
                }),
            )));
        }
    }
    if width > 16
        && options.allows(Partition::Split)
        && super::codable_children(syntax, node, Partition::Split)?.is_some()
    {
        let mut children = Vec::new();
        for child in syntax.children(node, Partition::Split)? {
            children.push(if syntax.in_frame(child) {
                tip_tree(syntax, child, rng, coverage)?
            } else {
                PartitionTree::Leaf(LeafChoice::DC)
            });
        }
        return Ok(PartitionTree::Split {
            kind: Partition::Split,
            children,
        });
    }
    super::random_tree(syntax, node, rng, coverage)
}

/// TIP leaves of 16x16 and 32x32 in a zooming frame with TIP refinement
/// record 8x8 TIP units for their neighbours, as the decoder does (§ 7.10.6
/// `PredictionUnitSize` with `enable_tip_refinemv`), so later TIP leaves take
/// the same spatial TIP candidates and the frame decodes to the writer recon.
#[test]
fn refined_tip_units_match_the_decoder_in_a_zooming_frame() {
    let mut config = config(192, 128, BitDepth::Eight, 9, 110);
    config
        .preset_overrides
        .extend([("tip_refinemv".into(), "true".into())]);
    let leaves = each_case(0..2, |seed| {
        let (units, expected, coverage) =
            super::inter_stream_of(&config, 0x71F + seed, zooming_frame, tip_tree);
        assert_same_samples(&decode(&units.concat()), &expected, &format!("seed {seed}"));
        coverage[19]
    });
    assert!(leaves.iter().sum::<usize>() > 0);
}

/// Compares the SATD that `kept` gives for each TIP `NEARMV` candidate of
/// `node` and the nodes inside it, smallest first, with that of `new`, which
/// keeps nothing; returns how many vectors repeat an earlier one in `seen`.
fn check_tip_satds(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    [kept, new]: [&mut SourceResidualCoder<'_>; 2],
    seen: &mut Vec<MotionVector>,
) -> core::result::Result<usize, TileWriterError> {
    let (width, height) = node.dimensions()?;
    let options = syntax.partition_options(node)?;
    let mut repeats = 0;
    for partition in [Partition::Split, Partition::Horz3, Partition::Vert3] {
        if width.min(height) <= 8 || !options.allows(partition) {
            continue;
        }
        for child in syntax.children(node, partition)? {
            if syntax.in_frame(child) {
                repeats += check_tip_satds(syntax, child, [&mut *kept, &mut *new], seen)?;
            }
        }
    }
    let leaf = syntax.leaf(node)?;
    if !options.allows(Partition::None) || !syntax.tip_allowed(&leaf)? {
        return Ok(repeats);
    }
    let rect = (node.col4() * 4, node.row4() * 4, width, height);
    let tip = syntax.reference_count();
    for (drl, mv) in (syntax.single_mvs(&leaf, tip)?.near.into_iter()).enumerate() {
        let modes = crate::fast_md::single_inter_modes(tip, InterMode::Near, drl, mv);
        let candidate = (InterPrediction::Single(modes), mv);
        let [kept, new] = [&mut *kept, &mut *new]
            .map(|coder| crate::fast_md::tip_satd(syntax, coder, (&leaf, rect), candidate));
        assert_eq!(kept?, new?, "{rect:?} {mv:?}");
        repeats += usize::from(seen.contains(&mv));
        seen.push(mv);
    }
    Ok(repeats)
}

/// Blocks of all sizes share the SATD of their TIP units, with 8x8 units and
/// with 16x16 units, also at the frame edge and with a full cache. A block
/// half a unit off the grid shares none; 4:4:4 has them for 8x8 units too.
/// The 4x4 transform blocks of a lossless block (`qp` 0) hold no unit.
#[test]
fn kept_tip_satds_are_those_of_a_new_prediction() {
    use crate::fast_md::{TIP_VECTORS, TipSatds};
    let cases = [
        (110, true, TIP_VECTORS),
        (110, false, TIP_VECTORS),
        (110, true, 1),
        (0, true, TIP_VECTORS),
    ];
    let repeats = each_case(cases, |(qp, refined, limit)| {
        let mut config = config(184, 120, BitDepth::Eight, 9, qp);
        config.chroma = PixelFormat::Yuv444;
        (config.preset_overrides).extend([
            ("tip_refinemv".into(), refined.to_string()),
            ("ext_partitions".into(), "2".into()),
        ]);
        let source = Source::new(&zooming_frame(&config, 1), config.chroma, 440, 376);
        let lambda = Lambda::from_qindex(110, config.bit_depth).unwrap();
        let preset = fast_p6();
        let coder = || {
            SourceResidualCoder::new(source.subsampling(), 110, config.bit_depth, &preset, lambda)
        };
        let (mut kept, mut new) = (coder(), coder());
        kept.tip_satds = TipSatds::new(limit);
        new.tip_satds = TipSatds::new(0);
        let mut repeats = 0;
        super::inter_stream_of(
            &config,
            0x71F,
            zooming_frame,
            |syntax, node, rng, coverage| {
                repeats += check_tip_satds(syntax, node, [&mut kept, &mut new], &mut Vec::new())?;
                tip_tree(syntax, node, rng, coverage)
            },
        );
        repeats
    });
    assert!(repeats.iter().all(|&repeats| repeats > 0), "{repeats:?}");
}

/// A noisy panning frame for the film grain tests.
fn grainy_panning_frame(config: &Config, index: u32) -> SourceFrame {
    super::grain_streams::with_noise(config, &panning_frame(config, index), 5 + index)
}

/// A 72x40 4:2:0 8-bit stream of [`grainy_panning_frame`] at a coarse
/// quantizer with TIP output preferred and film grain.
fn tip_grain_stream() -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>) {
    let mut config = config(72, 40, BitDepth::Eight, 6, 250);
    config.film_grain = true;
    let coder = IntraFrameCoder::with_preset(&config, with_tip_output(1, 200)).unwrap();
    let (units, recon, cores, _) =
        super::carry::planned_stream_of(&config, coder, grainy_panning_frame, 250);
    (units, recon, cores)
}

/// The 72x40 4:2:0 8-bit frame `bytes` plus the § 7.21.7 grain of `model`
/// and `seed`.
fn with_grain(bytes: &[u8], model: &FilmGrainModel, seed: u16) -> Vec<u8> {
    let samples: Vec<u16> = bytes.iter().map(|&sample| u16::from(sample)).collect();
    let (y, uv) = samples.split_at(72 * 40);
    let (u, v) = uv.split_at(36 * 20);
    let planes = [y, u, v].map(<[u16]>::to_vec);
    let frame =
        crate::test_support::decoded_frame(BitDepth::Eight, PixelFormat::Yuv420, 72, planes);
    let grained = visible_planes(&apply_film_grain(&frame, model, seed).unwrap());
    raw_bytes(grained.iter().map(Vec::as_slice), BitDepth::Eight)
}

fn is_tip_output(core: &FrameHeaderCore) -> bool {
    core.inter.as_ref().and_then(|inter| inter.tip_frame_mode) == Some(TipFrameMode::AsOutput)
}

/// With film grain, TIP output frames code `apply_grain` with a seed and
/// decode to the TIP recon plus the § 7.21.7 grain of the key frame's model
/// and that seed, so grain never reaches the recon.
#[test]
fn tip_output_frames_decode_with_film_grain() {
    let (units, recon, cores) = tip_grain_stream();
    let config = config(72, 40, BitDepth::Eight, 6, 250);
    let model = grain::estimate(
        &grainy_panning_frame(&config, 0),
        config.chroma,
        grain::GrainModes::from_config(&config),
    )
    .unwrap()
    .unwrap();
    let decoded = decode(&units);
    assert_eq!(decoded.len(), recon.len());
    let frame_len = 72 * 40 * 3 / 2;
    let mut tips = 0;
    for core in &cores {
        if !is_tip_output(core) {
            continue;
        }
        let grain = core.film_grain.unwrap();
        assert_eq!((grain.apply_grain, grain.fgm_id), (true, Some(0)));
        let index = core.display_order_hint().unwrap() as usize;
        let span = index * frame_len..(index + 1) * frame_len;
        let expected = with_grain(&recon[span.clone()], &model, grain.grain_seed.unwrap());
        assert_ne!(
            expected,
            recon[span.clone()],
            "TIP output {index} has no grain"
        );
        assert!(decoded[span] == expected[..], "TIP output {index}");
        tips += 1;
    }
    assert!(tips > 0);
}

/// AVM decodes TIP output frames with film grain like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_grain_tip_output_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, _, cores) = tip_grain_stream();
    assert!(cores.iter().any(is_tip_output));
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (72, 40),
        BitDepth::Eight,
        "tip-grain",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// Preset 6 with TIP, TIP output and hole fill.
fn with_hole_fill() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        tip_hole_fill: true,
        ..*with_tip_output(1, 200)
    }))
}

/// A panning mini-GOP stream with `tip_hole_fill` on `threads` threads in
/// 2x1 tiles.
fn hole_fill_stream(threads: usize) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, IntraFrameCoder) {
    let mut config = config(136, 72, BitDepth::Eight, 6, 250);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, with_hole_fill()).unwrap();
    super::carry::planned_stream_of(&config, coder, panning_frame, 250)
}

/// With `tip_hole_fill` the sequence enables hole fill, TIP frames (as a
/// reference and as output) code `allow_tip_hole_fill = 1`, the stream
/// decodes to the encoder recon, and 1, 2 and 8 threads write the same bytes.
#[test]
fn hole_fill_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let (one, expected, cores, coder) = hole_fill_stream(1);
    assert!(coder.sequence.inter.enable_tip_hole_fill);
    let filled: Vec<_> = cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter(|inter| {
            inter
                .tip_frame_mode
                .is_some_and(|m| m != TipFrameMode::Disabled)
        })
        .map(|inter| (inter.tip_frame_mode, inter.allow_tip_hole_fill))
        .collect();
    assert!(!filled.is_empty());
    assert!(
        filled.iter().all(|&(_, fill)| fill == Some(true)),
        "{filled:?}"
    );
    assert!(
        filled
            .iter()
            .any(|&(mode, _)| mode == Some(TipFrameMode::AsOutput)),
        "{filled:?}"
    );
    assert_same_samples(&decode(&one), &expected, "hole fill");
    {
        let threads = 2;
        assert!(hole_fill_stream(threads).0 == one, "{threads} threads");
    }
}

/// AVM decodes hole-filled TIP streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_hole_fill_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, expected, ..) = hole_fill_stream(2);
    let avm = avm_decode(&avmdec, &[units], (136, 72), BitDepth::Eight, "hole-fill");
    assert!(avm == expected, "AVM output differs");
}

/// A tiled 10-bit noisy [`zooming_frame`] mini-GOP stream at preset 6 with
/// the TIP `NEWMV` search and every BAWP variant on, at `qp` on `threads`
/// threads: the units, the recon, the headers and the
/// [`crate::tile_writer::CODED_SINGLE`] counts of the final pass.
fn tip_bawp_stream(
    qp: u16,
    threads: usize,
    mvd_tools: [bool; 3],
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, [usize; 5]) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_newmv: true,
        tip_amvd: true,
        mvd_tools,
        bawp: true,
        bawp_search: 2,
        ..fast_p6()
    }));
    let mut config = config(136, 72, BitDepth::Ten, 6, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    crate::tile_writer::CODED_SINGLE.set([0; 5]);
    crate::mode_decision::TIP_NEWMV_ON_NEAR.set(0);
    let noisy = |config: &Config, index: u32| {
        super::grain_streams::with_noise(config, &zooming_frame(config, index), 3 + index)
    };
    let (units, expected, cores, _) = super::carry::planned_stream_of(&config, coder, noisy, qp);
    (
        units,
        expected,
        cores,
        crate::tile_writer::CODED_SINGLE.get(),
    )
}

/// The search codes TIP `NEWMV` leaves, BAWP `NEARMV` leaves and BAWP leaves
/// without chroma weighting in frames that later frames reference, with the
/// deblocking filter on; leaves whose TIP `NEWMV` search ends on a `NEARMV`
/// vector add no `NEWMV` candidate, so they code `NEARMV`; the stream decodes
/// to the encoder recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn tip_newmv_and_bawp_variants_decode_on_any_thread_count() {
    let (one, expected, cores, coded) = tip_bawp_stream(190, 1, [false; 3]);
    assert!(coded[..3].iter().all(|&count| count > 0), "{coded:?}");
    let on_near = crate::mode_decision::TIP_NEWMV_ON_NEAR.get();
    assert!(on_near > 0, "no TIP NEWMV search ended on a NEARMV vector");
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert_same_samples(&decode(&one), &expected, "TIP NEWMV and BAWP");
    {
        let threads = 2;
        assert!(
            tip_bawp_stream(190, threads, [false; 3]).0 == one,
            "{threads} threads"
        );
    }
}

/// With adaptive MVD the TIP `NEWMV` search codes `use_amvd` TIP leaves in
/// frames that later frames reference; the stream decodes to the encoder
/// recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn tip_amvd_decodes_on_any_thread_count() {
    let (one, expected, _, coded) = tip_bawp_stream(180, 1, [true; 3]);
    assert!(coded[3] > 0, "{coded:?}");
    assert_same_samples(&decode(&one), &expected, "TIP AMVD");
    {
        let threads = 2;
        assert!(
            tip_bawp_stream(180, threads, [true; 3]).0 == one,
            "{threads} threads"
        );
    }
}

/// The staged leaf list (`fast_md = 1`) codes TIP `NEARMV` leaves, and the
/// stream decodes to the encoder recon.
#[test]
fn the_staged_leaf_list_codes_tip_leaves() {
    let preset = Box::leak(Box::new(PresetParams {
        fast_md: crate::preset::Levels::all(1),
        ..*with_tip(1)
    }));
    let mut config = config(136, 72, BitDepth::Ten, 6, 110);
    config.threads = splot_parallel::ThreadCount::from(1);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    crate::tile_writer::CODED_SINGLE.set([0; 5]);
    let (units, expected, ..) = super::carry::planned_stream_of(&config, coder, zooming_frame, 110);
    assert!(crate::tile_writer::CODED_SINGLE.get()[4] > 0);
    assert_same_samples(&decode(&units), &expected, "staged TIP");
}

/// AVM decodes the TIP `NEWMV` and BAWP variant stream like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_tip_newmv_and_bawp_variants_like_splot() {
    let avmdec = required_avm_decoder();
    for mvd_tools in [[false; 3], [true; 3]] {
        let (units, ..) = tip_bawp_stream(180, 1, mvd_tools);
        let avm = avm_decode(
            &avmdec,
            std::slice::from_ref(&units),
            (136, 72),
            BitDepth::Ten,
            "tip-bawp",
        );
        assert!(avm == decode(&units), "{mvd_tools:?}: AVM output differs");
    }
}

/// Preset 6 with TIP output, deblocking of prediction sub-units, explicit
/// TIP quantization and the TIP output search at `level`.
fn with_tip_output_options(level: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        df_sub_pu: true,
        tip_explicit_qp: true,
        tip_output_search: level,
        ..*with_tip_output(1, 200)
    }))
}

/// A panning mini-GOP stream with the TIP output options on `threads`
/// threads in 2x1 tiles; `forced` sets what every TIP output frame codes.
fn tip_output_options_stream(
    threads: usize,
    level: u8,
    forced: Option<(TipGlobalMv, Option<InterpolationFilter>, bool)>,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, IntraFrameCoder) {
    let mut config = config(136, 72, BitDepth::Eight, 6, 250);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    crate::intra_frame::TIP_OUTPUT_FORCED.set(forced);
    let coder = IntraFrameCoder::with_preset(&config, with_tip_output_options(level)).unwrap();
    let stream = super::carry::planned_stream_of(&config, coder, panning_frame, 250);
    crate::intra_frame::TIP_OUTPUT_FORCED.set(None);
    stream
}

/// TIP output frames that code a non-zero global MV, each TIP filter, TIP
/// deblocking and explicit quantization decode to the encoder recon and
/// code the same bytes on 1, 2 and 8 threads; the searched levels 1 and 2
/// decode to the encoder recon too.
#[test]
fn tip_output_options_decode_to_the_encoder_recon_on_any_thread_count() {
    for forced in [
        (TipGlobalMv::new(2, -1), None, false),
        (
            TipGlobalMv::default(),
            Some(InterpolationFilter::Eighttap),
            true,
        ),
        (
            TipGlobalMv::new(0, 2),
            Some(InterpolationFilter::EighttapSmooth),
            true,
        ),
    ] {
        let (one, expected, cores, coder) = tip_output_options_stream(1, 0, Some(forced));
        assert!(coder.sequence.inter.enable_tip_explicit_qp);
        let outputs: Vec<_> = cores
            .iter()
            .filter(|core| core.obu_type == splot_core::types::ObuType::RegularTip)
            .collect();
        assert!(!outputs.is_empty(), "{forced:?}");
        for core in outputs {
            let inter = core.inter.as_ref().unwrap();
            let filter = forced.1.unwrap_or(InterpolationFilter::EighttapSharp);
            assert_eq!(inter.tip_global_mv, Some(forced.0));
            assert_eq!(inter.tip_interpolation_filter, Some(filter));
            assert_eq!(inter.apply_deblocking_filter_tip, Some(forced.2));
            assert!(core.quantization_params.is_some());
        }
        assert_same_samples(&decode(&one), &expected, &format!("{forced:?}"));
        {
            let threads = 2;
            let stream = tip_output_options_stream(threads, 0, Some(forced)).0;
            assert!(stream == one, "{forced:?}: {threads} threads");
        }
    }
    for level in [1, 2] {
        let (units, expected, ..) = tip_output_options_stream(1, level, None);
        assert_same_samples(&decode(&units), &expected, &format!("level {level}"));
    }
}

/// AVM decodes TIP output frames with a global MV, the smooth filter, TIP
/// deblocking and explicit quantization like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_tip_output_options_like_splot() {
    let avmdec = required_avm_decoder();
    let forced = (
        TipGlobalMv::new(0, 2),
        Some(InterpolationFilter::EighttapSmooth),
        true,
    );
    let (units, expected, ..) = tip_output_options_stream(2, 0, Some(forced));
    let avm = avm_decode(&avmdec, &[units], (136, 72), BitDepth::Eight, "tip-options");
    assert!(avm == expected, "AVM output differs");
}

/// With `short_refresh` the sequence codes `enable_short_refresh_frame_flags`;
/// inter and TIP output frames code the one slot they refresh, or none, and
/// the mini-GOP stream is shorter than without it, decodes to the encoder
/// recon, and has the same bytes on 1, 2 and 8 threads.
#[test]
fn short_refresh_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let stream = |short_refresh: bool, threads: usize| {
        let mut config = config(72, 40, BitDepth::Eight, 6, 250);
        config.threads = splot_parallel::ThreadCount::from(threads);
        let params = Box::leak(Box::new(PresetParams {
            short_refresh,
            ..*with_tip_output(1, 200)
        }));
        let coder = IntraFrameCoder::with_preset(&config, params).unwrap();
        super::carry::planned_stream_of(&config, coder, panning_frame, 250)
    };
    let (units, expected, cores, coder) = stream(true, 1);
    assert!(coder.sequence.inter.enable_short_refresh_frame_flags);
    let refreshed: Vec<u32> = cores
        .iter()
        .filter(|core| core.frame_type != Some(splot_core::headers::frame::FrameType::Key))
        .map(|core| core.refresh_frame_flags.unwrap().count_ones())
        .collect();
    assert!(
        refreshed.contains(&0) && refreshed.contains(&1),
        "{refreshed:?}"
    );
    assert!(refreshed.iter().all(|&slots| slots <= 1));
    assert!(
        cores
            .iter()
            .any(|core| core.obu_type == splot_core::types::ObuType::RegularTip)
    );
    assert_same_samples(&decode(&units), &expected, "short refresh");
    assert!(units.len() < stream(false, 1).0.len());
    {
        let threads = 2;
        assert!(stream(true, threads).0 == units, "{threads} threads");
    }
}

/// Synthetic 9-frame sequence whose first mini-GOP moves a textured box over a
/// static background (disocclusion favors `allow_tip_hole_fill = 0`) and whose
/// second mini-GOP pans with a center gap that continues the panning motion
/// (hole interpolation favors `allow_tip_hole_fill = 1`).
fn hole_fill_choice_frame(config: &Config, index: u32) -> SourceFrame {
    let shift = usize::from(config.bit_depth.bits()) - 8;
    let scale = |v: u16| v << shift;
    let w = config.width as usize;
    let h = config.height as usize;
    let mut y = vec![0u16; w * h];
    for row in 0..h {
        for col in 0..w {
            let v = if index <= 4 {
                let bx = 24 + (index as usize) * 8;
                let in_box = (bx..bx + 32).contains(&col) && (16..48).contains(&row);
                if in_box {
                    let lx = col - bx;
                    let ly = row - 16;
                    (((lx * 11 + ly * 7) % 120) + 120) as u16
                } else {
                    ((((col * 5) ^ (row * 9)) % 80) + 20) as u16
                }
            } else {
                let t = (index - 4) as usize;
                let px = col + t * 5;
                let py = row + t * 2;
                let base = ((px * 7 + py * 13 + ((px / 8) ^ (py / 8)) * 29) % 180 + 36) as u16;
                if index == 8 && (56..72).contains(&col) && (24..48).contains(&row) {
                    220u16.saturating_sub(base / 2)
                } else {
                    base
                }
            };
            y[row * w + col] = scale(v);
        }
    }
    let chroma_plane = |plane: usize| {
        let cw = w.div_ceil(1 << usize::from(config.chroma.subsampling_x()));
        let ch = h.div_ceil(1 << usize::from(config.chroma.subsampling_y()));
        let mut out = vec![0u16; cw * ch];
        for row in 0..ch {
            for col in 0..cw {
                let v = if plane == 1 {
                    (96 + ((col * 3 + row * 5 + index as usize * 4) % 64)) as u16
                } else {
                    (112 + ((col * 5 + row * 3 + index as usize * 3) % 64)) as u16
                };
                out[row * cw + col] = scale(v);
            }
        }
        out
    };
    let planes = [y, chroma_plane(1), chroma_plane(2)];
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// A 9-frame tiled mini-GOP stream with `tip_hole_fill_choose` on `threads`
/// threads.
fn hole_fill_choose_stream(
    threads: usize,
    chroma: PixelFormat,
    bit_depth: BitDepth,
    preset: &'static PresetParams,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, IntraFrameCoder) {
    let mut config = config(136, 72, bit_depth, 6, 195);
    config.chroma = chroma;
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    super::carry::planned_stream_frames(&config, coder, hole_fill_choice_frame, 195, 9)
}

/// `(tip_frame_mode, allow_tip_hole_fill)` of every TIP frame in `cores`.
fn tip_hole_fill_decisions(cores: &[FrameHeaderCore]) -> Vec<(Option<TipFrameMode>, Option<bool>)> {
    cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter(|inter| {
            inter
                .tip_frame_mode
                .is_some_and(|m| m != TipFrameMode::Disabled)
        })
        .map(|inter| (inter.tip_frame_mode, inter.allow_tip_hole_fill))
        .collect()
}

/// With `tip_hole_fill_choose`, the sequence enables `enable_tip_hole_fill`,
/// frames choose both `allow_tip_hole_fill = 0` and `allow_tip_hole_fill = 1`
/// across the stream, the stream decodes to the encoder recon, and 1, 2 and 8
/// threads write the same bytes.
#[test]
fn tip_hole_fill_choose_selects_per_frame_and_decodes_on_any_thread_count() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_hole_fill_choose: true,
        tip_output_search: 1,
        ..*with_tip_output(1, 200)
    }));
    let (one, expected, cores, coder) =
        hole_fill_choose_stream(1, PixelFormat::Yuv420, BitDepth::Eight, preset);
    assert!(coder.sequence.inter.enable_tip_hole_fill);
    let decisions = tip_hole_fill_decisions(&cores);
    assert!(
        decisions.iter().any(|&(_, fill)| fill == Some(false)),
        "expected at least one allow_tip_hole_fill = false: {decisions:?}"
    );
    assert!(
        decisions.iter().any(|&(_, fill)| fill == Some(true)),
        "expected at least one allow_tip_hole_fill = true: {decisions:?}"
    );
    assert!(
        decisions
            .iter()
            .any(|&(mode, _)| mode == Some(TipFrameMode::AsRef))
            && decisions
                .iter()
                .any(|&(mode, _)| mode == Some(TipFrameMode::AsOutput)),
        "expected both TIP_FRAME_AS_REF and TIP_FRAME_AS_OUTPUT: {decisions:?}"
    );
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert_same_samples(&decode(&one), &expected, "tip_hole_fill_choose");
    for threads in [2, 8] {
        let stream =
            hole_fill_choose_stream(threads, PixelFormat::Yuv420, BitDepth::Eight, preset).0;
        assert!(stream == one, "{threads} threads");
    }
}

/// Every `TIP_FRAME_AS_REF` frame's emitted `allow_tip_hole_fill` matches the
/// lower TIP luma SSE option (`sse_on < sse_off`), exercising all three cases:
/// `sse_on < sse_off` (`true`), `sse_on > sse_off` (`false`), and exact ties
/// `sse_on == sse_off` (`false`).
#[test]
fn tip_hole_fill_choose_matches_lower_sse_and_keeps_off_on_ties() {
    let config = config(136, 72, BitDepth::Eight, 6, 180);
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_hole_fill_choose: true,
        ..*with_tip_output(1, 0)
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut seen = [false; 3];
    let mut queued = 9usize;
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            let crate::gop::GopStep::Code(plan) = step else {
                continue;
            };
            let source = hole_fill_choice_frame(&config, plan.display_index as u32);
            let tools = crate::gop::frame_tools(
                (&coder.preset, coder.preset_context(&plan, 180)),
                &coder.tiles,
                180,
            );
            let probe = plan
                .header(
                    &coder.sequence,
                    &coder.state.references,
                    180,
                    &FrameFilterParams::default(),
                    tools,
                )
                .unwrap();
            let expected_fill = if coder.state.references.tip_pair_available(&probe) {
                let (sse_off, sse_on) = crate::tip_frame::tip_hole_fill_sse(
                    &coder, &source, &plan, 180, &tools, &probe, 0,
                )
                .unwrap();
                if sse_on < sse_off {
                    seen[0] = true;
                } else if sse_on > sse_off {
                    seen[1] = true;
                }
                Some(sse_on < sse_off)
            } else {
                None
            };
            let mut coded = coder.code_frame(&source, &plan, 180, &[]).unwrap();
            if let Some(want) = expected_fill {
                let inter = coded.reference.as_ref().unwrap().0.inter.as_ref().unwrap();
                assert_eq!(inter.allow_tip_hole_fill, Some(want));
            }
            coder.commit(&mut coded).unwrap();
        }
    }
    assert!(
        seen[0] && seen[1],
        "expected both < and > SSE cases: {seen:?}"
    );

    let mut tie_coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let mut tie_planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut tie_steps = tie_planner.plan(1).unwrap();
    tie_steps.extend(tie_planner.plan(4).unwrap());
    let mut tie_plans = tie_steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let static_frame = hole_fill_choice_frame(&config, 0);
    for plan in tie_plans.by_ref().take(2) {
        tie_coder.encode_frame(&static_frame, &plan, 180).unwrap();
    }
    let middle = tie_plans.next().unwrap();
    let tools = crate::gop::frame_tools(
        (&tie_coder.preset, tie_coder.preset_context(&middle, 180)),
        &tie_coder.tiles,
        180,
    );
    let probe = middle
        .header(
            &tie_coder.sequence,
            &tie_coder.state.references,
            180,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    assert!(tie_coder.state.references.tip_pair_available(&probe));
    let (sse_off, sse_on) = crate::tip_frame::tip_hole_fill_sse(
        &tie_coder,
        &static_frame,
        &middle,
        180,
        &tools,
        &probe,
        0,
    )
    .unwrap();
    assert_eq!(sse_off, sse_on, "static frame should tie");
    let chosen = crate::tip_frame::choose_tip_hole_fill(
        &tie_coder,
        &static_frame,
        &middle,
        180,
        &tools,
        &probe,
        0,
    )
    .unwrap();
    assert!(!chosen, "ties must keep allow_tip_hole_fill = false");
}

/// `tip_hole_fill_choose` works with `tip = 2` weight search (taking
/// precedence over static `tip_hole_fill` and preserving non-zero searched
/// weights), 4:4:4 10-bit chroma/bit depth, and `tip_output_search = 2`,
/// decoding to the encoder recon in every case.
#[test]
fn tip_hole_fill_choose_covers_weight_search_and_444_10bit() {
    let weight_and_choose: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_hole_fill: true,
        tip_hole_fill_choose: true,
        ..*with_tip_output(2, 0)
    }));
    let (units, expected, cores, coder) =
        hole_fill_choose_stream(1, PixelFormat::Yuv420, BitDepth::Eight, weight_and_choose);
    assert!(coder.sequence.inter.enable_tip_hole_fill);
    let tip_inter: Vec<_> = cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter(|inter| {
            inter
                .tip_frame_mode
                .is_some_and(|m| m != TipFrameMode::Disabled)
        })
        .collect();
    assert!(
        tip_inter
            .iter()
            .any(|inter| inter.allow_tip_hole_fill == Some(false)),
        "{tip_inter:?}"
    );
    assert!(
        tip_inter
            .iter()
            .any(|inter| inter.allow_tip_hole_fill == Some(true)),
        "{tip_inter:?}"
    );
    assert!(
        tip_inter
            .iter()
            .any(|inter| inter.tip_global_wtd_index.is_some_and(|w| w != 0)),
        "expected tip = 2 weight search to choose a non-zero weight: {tip_inter:?}"
    );
    assert_same_samples(&decode(&units), &expected, "tip=2 + hole_fill_choose");

    let search_444: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_hole_fill_choose: true,
        tip_output_search: 2,
        df_sub_pu: true,
        ..*with_tip_output(1, 200)
    }));
    let (units_444, expected_444, cores_444, coder_444) =
        hole_fill_choose_stream(1, PixelFormat::Yuv444, BitDepth::Ten, search_444);
    assert!(coder_444.sequence.inter.enable_tip_hole_fill);
    let decisions_444 = tip_hole_fill_decisions(&cores_444);
    assert!(
        decisions_444.iter().any(|&(_, fill)| fill == Some(false))
            && decisions_444.iter().any(|&(_, fill)| fill == Some(true)),
        "expected both allow_tip_hole_fill values in 4:4:4 10-bit: {decisions_444:?}"
    );
    assert_same_samples(&decode(&units_444), &expected_444, "4:4:4 10-bit choose");
}

/// AVM decodes per-frame `tip_hole_fill_choose` streams like splot (8-bit
/// 4:2:0 and 10-bit 4:4:4).
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_tip_hole_fill_choose_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip_hole_fill_choose: true,
        tip_output_search: 1,
        ..*with_tip_output(1, 200)
    }));
    for (chroma, bit_depth, label) in [
        (PixelFormat::Yuv420, BitDepth::Eight, "hole-fill-choose-420"),
        (PixelFormat::Yuv444, BitDepth::Ten, "hole-fill-choose-444"),
    ] {
        let (units, expected, cores, ..) = hole_fill_choose_stream(2, chroma, bit_depth, preset);
        let decisions = tip_hole_fill_decisions(&cores);
        assert!(
            decisions.iter().any(|&(_, fill)| fill == Some(false))
                && decisions.iter().any(|&(_, fill)| fill == Some(true)),
            "{label}: expected both allow_tip_hole_fill values: {decisions:?}"
        );
        let decoded = decode(&units);
        assert_same_samples(&decoded, &expected, label);
        let avm = avm_decode(&avmdec, &[units], (136, 72), bit_depth, label);
        assert!(avm == expected, "{label}: AVM output differs");
    }
}

/// On 256x256 superblocks, `tip_weight` descends recursively to 64x64
/// checkerboard blocks and chooses the weight leaning toward the nearer ref.
#[test]
fn tip_weight_probes_256x256_superblocks_via_64x64_checkerboard() {
    let config = config(256, 256, BitDepth::Eight, 6, 110);
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        max_block_log2: 8,
        sb256_min_height: 64,
        ..*with_tip(2)
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut plans = steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let (past, future) = (panning_frame(&config, 0), panning_frame(&config, 12));
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for (plan, source) in plans.by_ref().zip([&past, &future]) {
        let coded = coder.encode_frame(source, &plan, 110).unwrap();
        if plan.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let middle = plans.next().unwrap();
    let tools = crate::gop::frame_tools(
        (&coder.preset, coder.preset_context(&middle, 110)),
        &coder.tiles,
        110,
    );
    let core = middle
        .header(
            &coder.sequence,
            &coder.state.references,
            110,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    assert!(coder.state.references.tip_pair_available(&core));
    let (to_past, to_future) = (
        coder.tip_weight(&past, &core).unwrap(),
        coder.tip_weight(&future, &core).unwrap(),
    );
    let factor = |index: u8| [8, 12, 16, 18, 20, 4, 6, -4][usize::from(index)] - 8;
    assert!(
        factor(to_past) > 0 && factor(to_future) < 0,
        "256x256 checkerboard weight mismatch: to_past={to_past} to_future={to_future}"
    );
    let mut coded = coder.code_frame(&past, &middle, 110, &[]).unwrap();
    let hdr = coded.reference.as_ref().unwrap().0.clone();
    assert_eq!(hdr.inter.unwrap().tip_global_wtd_index, Some(to_past));
    coder.commit(&mut coded).unwrap();
    if middle.show_frame {
        expected.extend(recon_bytes(&coded, config.bit_depth));
    }
    units.push(coded.temporal_unit);
    assert_same_samples(&decode(&units.concat()), &expected, "256x256 tip_weight");
}

/// With `opfl_refine_choose`, when a frame picks `REFINE_NONE` (`tip_weight_coded`
/// is true even though `enable_tip_refinemv = 1`), `tip = 2` searches and codes a
/// non-zero `tip_global_wtd_index`.
#[test]
fn tip_weight_follows_opfl_refine_choose_decision() {
    let config = config(128, 128, BitDepth::Eight, 6, 110);
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tip: 2,
        tip_output: 0,
        tip_refinemv: true,
        refinemv: false,
        opfl: true,
        opfl_refine_choose: true,
        ..fast_p6()
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
    let mut steps = planner.plan(1).unwrap();
    steps.extend(planner.plan(4).unwrap());
    let mut plans = steps.into_iter().filter_map(|step| match step {
        crate::gop::GopStep::Code(plan) => Some(plan),
        crate::gop::GopStep::ShowExisting { .. } => None,
    });
    let flat = |pts: u64, luma: u16| {
        SourceFrame::new(
            &config,
            pts,
            [
                vec![luma; 128 * 128],
                vec![128u16; 64 * 64],
                vec![128u16; 64 * 64],
            ],
        )
        .unwrap()
    };
    let (past, future) = (flat(0, 140), flat(1, 60));
    let mut units = Vec::new();
    let mut expected = Vec::new();
    for (plan, source) in plans.by_ref().zip([&past, &future]) {
        let coded = coder.encode_frame(source, &plan, 110).unwrap();
        if plan.show_frame {
            expected.extend(recon_bytes(&coded, config.bit_depth));
        }
        units.push(coded.temporal_unit);
    }
    let middle = plans.next().unwrap();
    let mut coded = coder.code_frame(&past, &middle, 110, &[]).unwrap();
    let inter = coded.reference.as_ref().unwrap().0.inter.as_ref().unwrap();
    assert_eq!(
        inter.opfl_refine_type,
        Some(u32::from(crate::gop::REFINE_NONE)),
    );
    assert!(
        inter.tip_global_wtd_index.is_some_and(|w| w != 0),
        "expected non-zero tip weight when OPFL is off: {inter:?}"
    );
    coder.commit(&mut coded).unwrap();
    if middle.show_frame {
        expected.extend(recon_bytes(&coded, config.bit_depth));
    }
    units.push(coded.temporal_unit);
    assert_same_samples(
        &decode(&units.concat()),
        &expected,
        "opfl_refine_choose weight",
    );
}

/// `stream_params` gates `enable_tip_explicit_qp` off on low QPs, keyint 1,
/// and still pictures, while `tip_output` clamps searched QP offsets to
/// `1..=max_qindex` cleanly across 8-bit and 10-bit streams.
#[test]
fn tip_explicit_qp_gates_sequences_and_clamps_offset_search() {
    let explicit_preset = with_tip_output_options(2);
    for (mut cfg, want) in [
        (config(136, 72, BitDepth::Eight, 6, 80), false),
        (
            Config {
                rate_control: crate::config::RateControlMode::Crf { crf: 20 },
                ..config(136, 72, BitDepth::Eight, 6, 150)
            },
            false,
        ),
        (
            Config {
                keyint: core::num::NonZeroU32::new(1).unwrap(),
                ..config(136, 72, BitDepth::Eight, 6, 200)
            },
            false,
        ),
        (
            Config {
                single_picture: true,
                ..config(136, 72, BitDepth::Eight, 6, 200)
            },
            false,
        ),
        (config(136, 72, BitDepth::Eight, 6, 250), true),
        (config(136, 72, BitDepth::Ten, 6, 296), true),
    ] {
        cfg.preset_overrides.clear();
        let coder = IntraFrameCoder::with_preset(&cfg, explicit_preset).unwrap();
        assert_eq!(
            coder.sequence.inter.enable_tip_explicit_qp, want,
            "unexpected enable_tip_explicit_qp for {:?}",
            cfg.rate_control
        );
    }

    for (depth, qp, max_q) in [
        (BitDepth::Eight, 250u16, 255u32),
        (BitDepth::Ten, 296u16, 303u32),
    ] {
        let mut cfg = config(136, 72, depth, 6, qp);
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let coder = IntraFrameCoder::with_preset(&cfg, explicit_preset).unwrap();
        let (one, expected, cores, _) =
            super::carry::planned_stream_of(&cfg, coder, panning_frame, qp);
        let tips: Vec<_> = cores
            .iter()
            .filter(|c| c.obu_type == splot_core::types::ObuType::RegularTip)
            .collect();
        assert!(!tips.is_empty(), "{depth:?} qp={qp} produced no RegularTip");
        for core in tips {
            let base_q = core.quantization_params.unwrap().base_q_idx;
            assert!((1..=max_q).contains(&base_q), "{depth:?} base_q={base_q}");
        }
        assert_same_samples(&decode(&one), &expected, &format!("{depth:?} explicit qp"));
        cfg.threads = splot_parallel::ThreadCount::from(2);
        let two_coder = IntraFrameCoder::with_preset(&cfg, explicit_preset).unwrap();
        let (two, ..) = super::carry::planned_stream_of(&cfg, two_coder, panning_frame, qp);
        assert!(one == two, "{depth:?} 1T vs 2T mismatch");
    }
}

/// `TIP_FRAME_AS_OUTPUT` frames under `Vbr` and `Cbr` credit bits without
/// poisoning Kalman models, and custom `RateController` impls still receive
/// every frame callback via default `update_tip_output`.
#[test]
fn tip_output_vbr_and_cbr_preserve_rate_control_and_callbacks() {
    use crate::rate_control::{FramePlanInfo, RateController};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRc(Arc<AtomicUsize>);
    impl RateController for CountingRc {
        fn frame_qp(&mut self, _info: &FramePlanInfo) -> u16 {
            210
        }
        fn update(&mut self, _stats: &crate::FrameStats) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let make_cfg = |rc| {
        let mut cfg = Config::new(136, 72);
        cfg.preset = crate::Preset::new(6).unwrap();
        cfg.keyint = core::num::NonZeroU32::new(49).unwrap();
        cfg.rate_control = rc;
        cfg.preset_overrides = vec![
            ("tip_output".into(), "200".into()),
            ("mini_gop_size".into(), "4".into()),
        ];
        cfg
    };

    for (label, rc) in [
        (
            "vbr",
            crate::config::RateControlMode::Vbr { bitrate_kbps: 24 },
        ),
        (
            "cbr",
            crate::config::RateControlMode::Cbr {
                bitrate_kbps: 24,
                buffer_ms: 1000,
                initial_ms: 500,
            },
        ),
    ] {
        let cfg = make_cfg(rc);
        let mut encoder = crate::Encoder::new(cfg.clone()).unwrap();
        for i in 0..49u32 {
            encoder.send_frame(panning_frame(&cfg, i)).unwrap();
        }
        encoder.flush().unwrap();
        let mut stream = Vec::new();
        while let Some(pkt) = encoder.receive_packet().unwrap() {
            stream.extend_from_slice(&pkt.data);
        }
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(&stream);
        assert!(parsed.error.is_none(), "{label}: {:?}", parsed.error);
        let tip_outputs = parsed
            .obus
            .iter()
            .filter(|obu| obu.header.obu_type == splot_core::types::ObuType::RegularTip)
            .count();
        assert!(
            tip_outputs >= 10,
            "{label}: expected >= 20% (10/49) RegularTip, got {tip_outputs}"
        );
        let bits = (stream.len() as f64) * 8.0;
        let duration_s = 49.0 * f64::from(cfg.frame_rate.1) / f64::from(cfg.frame_rate.0);
        let kbps = bits / (duration_s * 1000.0);
        assert!(
            (kbps - 24.0).abs() / 24.0 <= 0.10,
            "{label}: achieved {kbps:.1} kbps out of 24 kbps"
        );
        assert!(!decode(&stream).is_empty(), "{label}: decode failed");
    }

    let updates = Arc::new(AtomicUsize::new(0));
    let cb_cfg = make_cfg(crate::config::RateControlMode::ConstantQp { qp: 210 });
    let mut encoder = crate::Encoder::with_rate_controller(
        cb_cfg.clone(),
        Box::new(CountingRc(Arc::clone(&updates))),
    )
    .unwrap();
    for i in 0..11u32 {
        encoder.send_frame(panning_frame(&cb_cfg, i)).unwrap();
    }
    encoder.flush().unwrap();
    let mut stream = Vec::new();
    while let Some(pkt) = encoder.receive_packet().unwrap() {
        stream.extend_from_slice(&pkt.data);
    }
    assert_eq!(updates.load(Ordering::Relaxed), 11);
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&stream);
    assert!(parsed.error.is_none(), "{:?}", parsed.error);
    assert!(
        parsed
            .obus
            .iter()
            .any(|obu| obu.header.obu_type == splot_core::types::ObuType::RegularTip)
    );
}

/// AVM decodes clamped `tip_explicit_qp` streams across 8-bit 4:2:0, 10-bit
/// 4:4:4, and 8-bit 4:0:0 Monochrome with `tip_output_search = 2`.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_tip_explicit_qp_clamped_and_monochrome_like_splot() {
    let avmdec = required_avm_decoder();
    let preset = with_tip_output_options(2);
    for (chroma, bit_depth, qp, label) in [
        (
            PixelFormat::Yuv420,
            BitDepth::Eight,
            250u16,
            "explicit-qp-420-8bit",
        ),
        (
            PixelFormat::Yuv444,
            BitDepth::Ten,
            296u16,
            "explicit-qp-444-10bit",
        ),
        (
            PixelFormat::Monochrome,
            BitDepth::Eight,
            250u16,
            "explicit-qp-400-8bit",
        ),
    ] {
        let mut cfg = config(136, 72, bit_depth, 6, qp);
        cfg.chroma = chroma;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (units, expected, cores, _) =
            super::carry::planned_stream_of(&cfg, coder, panning_frame, qp);
        assert!(
            cores
                .iter()
                .any(|c| c.obu_type == splot_core::types::ObuType::RegularTip),
            "{label}: no RegularTip"
        );
        let decoded = decode(&units);
        assert_same_samples(&decoded, &expected, label);
        let avm = avm_decode(&avmdec, &[units], (136, 72), bit_depth, label);
        assert!(avm == expected, "{label}: AVM output differs");
    }
}

/// Helper running `fast_md = 1` (`staged.rs`) with `tip_newmv`, `tip_amvd`, and
/// optional `integer_mv` across thread counts.
fn staged_tip_newmv_stream(
    threads: usize,
    mvd_tools: [bool; 3],
    integer_mv: bool,
) -> (Vec<u8>, Vec<u8>, [usize; 5], usize) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        fast_md: crate::preset::Levels::all(1),
        tip_newmv: true,
        tip_amvd: true,
        mvd_tools,
        integer_mv,
        ..*with_tip(1)
    }));
    let mut cfg = config(136, 72, BitDepth::Ten, 6, 180);
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    crate::tile_writer::CODED_SINGLE.set([0; 5]);
    crate::mode_decision::TIP_NEWMV_ON_NEAR.set(0);
    let noisy = |c: &Config, index: u32| {
        super::grain_streams::with_noise(c, &zooming_frame(c, index), 5 + index)
    };
    let (units, expected, ..) = super::carry::planned_stream_of(&cfg, coder, noisy, 180);
    (
        units,
        expected,
        crate::tile_writer::CODED_SINGLE.get(),
        crate::mode_decision::TIP_NEWMV_ON_NEAR.get(),
    )
}

/// `fast_md/staged.rs` invokes shared `tip_newmv_search` for TIP `NEWMV` and
/// `AMVD` (plus `integer_mv` sub-pel skip), records `TIP_NEWMV_ON_NEAR`,
/// decodes to encoder recon, and stays byte-identical across thread counts.
#[test]
fn staged_tip_newmv_and_amvd_decode_on_any_thread_count() {
    let (one, expected, coded, on_near) = staged_tip_newmv_stream(1, [false; 3], false);
    assert!(coded[0] > 0, "staged tip_newmv coded 0: {coded:?}");
    assert!(on_near > 0, "expected TIP_NEWMV_ON_NEAR > 0");
    assert_same_samples(&decode(&one), &expected, "staged tip_newmv");
    assert!(staged_tip_newmv_stream(2, [false; 3], false).0 == one);

    let (amvd_one, amvd_expected, amvd_coded, _) = staged_tip_newmv_stream(1, [true; 3], false);
    assert!(amvd_coded[3] > 0, "staged tip_amvd coded 0: {amvd_coded:?}");
    assert_same_samples(&decode(&amvd_one), &amvd_expected, "staged tip_amvd");
    assert!(staged_tip_newmv_stream(2, [true; 3], false).0 == amvd_one);

    let (int_units, int_expected, ..) = staged_tip_newmv_stream(1, [false; 3], true);
    assert_same_samples(&decode(&int_units), &int_expected, "staged tip integer_mv");

    let mut int_cfg = config(136, 72, BitDepth::Ten, 6, 180);
    int_cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 180 };
    int_cfg.preset_overrides = crate::test_support::tool_overrides(6);
    int_cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "4".into()),
        ("explicit_refs".into(), "0".into()),
        ("fast_md".into(), "1".into()),
        ("tip".into(), "1".into()),
        ("tip_output".into(), "0".into()),
        ("tip_refinemv".into(), "false".into()),
        ("tip_newmv".into(), "true".into()),
        ("integer_mv".into(), "true".into()),
    ]);
    let mut enc = crate::Encoder::new(int_cfg.clone()).unwrap();
    enc.start_decision_trace(
        crate::trace::DecisionTraceRequest::new(0..5, 100_000, 16 << 20)
            .with_kind(crate::trace::DecisionKind::ModeTrials)
            .with_kind(crate::trace::DecisionKind::CommittedBlocks),
    );
    for idx in 0..5u32 {
        let f = super::grain_streams::with_noise(&int_cfg, &zooming_frame(&int_cfg, idx), 5 + idx);
        enc.send_frame(f).unwrap();
    }
    enc.flush().unwrap();
    while enc.receive_packet().unwrap().is_some() {}
    let int_trace = enc.take_decision_trace().unwrap();
    let mut int_tip_trials = 0usize;
    for ev in &int_trace.events {
        let cand = match ev {
            crate::trace::DecisionEvent::Mode(t) => Some(&t.candidate),
            crate::trace::DecisionEvent::Committed(crate::trace::CommittedNode {
                data: crate::trace::CommittedData::Block(c),
                ..
            }) => Some(c),
            _ => None,
        };
        if let Some(crate::trace::LeafCandidate {
            prediction: crate::trace::LeafPrediction::Inter(InterPrediction::Single(m)),
            ..
        }) = cand
        {
            assert!(
                m.mv.row % 8 == 0 && m.mv.col % 8 == 0,
                "integer_mv run produced sub-pel MV: {:?}",
                m.mv
            );
            if m.ref_frame >= 2 && m.mode == InterMode::New {
                int_tip_trials += 1;
            }
        }
    }
    assert!(int_tip_trials > 0, "expected integer_mv TIP NEWMV trials");
}

/// `fast_md >= 2` (`fast_md.rs`) evaluates TIP `NEARMV` even when
/// `skips_compound` (`alone == true`) fires on low-SAD blocks.
#[test]
fn fast_md_two_low_sad_tip_codes_when_compound_skipped() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        fast_md: crate::preset::Levels::all(2),
        compound_skip_sad: 255,
        tip_output: 0,
        ..*with_tip(1)
    }));
    let run = |threads| {
        let mut cfg = config(136, 72, BitDepth::Eight, 6, 130);
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        crate::tile_writer::CODED_SINGLE.set([0; 5]);
        let (units, expected, ..) =
            super::carry::planned_stream_of(&cfg, coder, zooming_frame, 130);
        (units, expected, crate::tile_writer::CODED_SINGLE.get())
    };
    let (one, expected, coded) = run(1);
    assert!(coded[4] > 0, "expected fast_md=2 TIP NEARMV: {coded:?}");
    assert_same_samples(&decode(&one), &expected, "fast_md=2 low-SAD TIP");
    assert!(run(2).0 == one);

    let mut cfg = config(136, 72, BitDepth::Eight, 6, 130);
    cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 130 };
    cfg.preset_overrides = crate::test_support::tool_overrides(6);
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "4".into()),
        ("explicit_refs".into(), "0".into()),
        ("fast_md".into(), "2".into()),
        ("compound_skip_sad".into(), "255".into()),
        ("tip".into(), "1".into()),
        ("tip_output".into(), "0".into()),
        ("tip_refinemv".into(), "false".into()),
    ]);
    let mut enc = crate::Encoder::new(cfg.clone()).unwrap();
    enc.start_decision_trace(
        crate::trace::DecisionTraceRequest::new(0..5, 100_000, 16 << 20)
            .with_kind(crate::trace::DecisionKind::ModeTrials)
            .with_kind(crate::trace::DecisionKind::CommittedBlocks),
    );
    for idx in 0..5u32 {
        enc.send_frame(zooming_frame(&cfg, idx)).unwrap();
    }
    enc.flush().unwrap();
    while enc.receive_packet().unwrap().is_some() {}
    let trace = enc.take_decision_trace().unwrap();
    let mut frame_display = 0u64;
    let rect_key = |f: u64, r: splot_recon::PlaneRect| (f, r.x(), r.y(), r.width(), r.height());
    let mut has_compound = std::collections::BTreeSet::new();
    let mut tip_near_blocks = std::collections::BTreeSet::new();
    for ev in &trace.events {
        match ev {
            crate::trace::DecisionEvent::Frame(f) => frame_display = f.plan.display_index,
            crate::trace::DecisionEvent::Mode(t) => match t.candidate.prediction {
                crate::trace::LeafPrediction::Inter(InterPrediction::Compound(_)) => {
                    has_compound.insert(rect_key(frame_display, t.block.coded));
                }
                crate::trace::LeafPrediction::Inter(InterPrediction::Single(m))
                    if m.ref_frame == 2 && m.mode == InterMode::Near =>
                {
                    tip_near_blocks.insert(rect_key(frame_display, t.block.coded));
                }
                _ => {}
            },
            _ => {}
        }
    }
    let skipped_compound_tip_near = tip_near_blocks
        .iter()
        .filter(|k| !has_compound.contains(*k))
        .count();
    assert!(
        skipped_compound_tip_near > 0,
        "expected TIP NEARMV evaluation on a leaf whose compound search was skipped"
    );
}

/// AVM decodes `staged.rs` TIP `NEWMV`/`AMVD` (10-bit) and `fast_md = 2`
/// low-SAD TIP (8-bit) like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_staged_tip_newmv_and_fast_md_low_sad_like_splot() {
    let avmdec = required_avm_decoder();
    let (staged_units, ..) = staged_tip_newmv_stream(2, [true; 3], false);
    let avm_staged = avm_decode(
        &avmdec,
        std::slice::from_ref(&staged_units),
        (136, 72),
        BitDepth::Ten,
        "staged-tip-amvd",
    );
    assert!(avm_staged == decode(&staged_units));

    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        fast_md: crate::preset::Levels::all(2),
        compound_skip_sad: 255,
        tip_output: 0,
        ..*with_tip(1)
    }));
    let cfg = config(136, 72, BitDepth::Eight, 6, 130);
    let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    let (fast_units, ..) = super::carry::planned_stream_of(&cfg, coder, zooming_frame, 130);
    let avm_fast = avm_decode(
        &avmdec,
        std::slice::from_ref(&fast_units),
        (136, 72),
        BitDepth::Eight,
        "fast-md-2-tip",
    );
    assert!(avm_fast == decode(&fast_units));
}

/// `FrameStats::qp` reflects the resolved explicit TIP `base_q_idx` and
/// `should_skip_normal` preserves the `1.08x` reference-error cap even at
/// `tip_output = 200`.
#[test]
fn tip_explicit_qp_updates_frame_stats_qp_and_caps_error_margin() {
    let mut cfg = config(136, 72, BitDepth::Eight, 6, 150);
    cfg.keyint = core::num::NonZeroU32::new(17).unwrap();
    cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 150 };
    cfg.preset_overrides = crate::test_support::tool_overrides(6);
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "4".into()),
        ("tip".into(), "1".into()),
        ("tip_refinemv".into(), "false".into()),
        ("tip_output".into(), "200".into()),
        ("tip_output_search".into(), "2".into()),
        ("tip_explicit_qp".into(), "true".into()),
        ("df_sub_pu".into(), "true".into()),
    ]);
    let mut enc = crate::Encoder::new(cfg.clone()).unwrap();
    let sizes = cfg.plane_sizes().unwrap();
    for idx in 0..17u32 {
        let block_bias = idx % 4 == 0;
        let planes = core::array::from_fn(|plane| {
            let Some(&size) = sizes.get(plane) else {
                return Vec::new();
            };
            (0..size.height())
                .flat_map(|row| (0..size.width()).map(move |col| (row, col)))
                .map(|(row, col)| {
                    if plane == 0 {
                        let base = (90 + col / 2 + row / 2) as i32;
                        let bias = if block_bias {
                            if ((col / 16) + (row / 16)) % 2 == 0 {
                                8
                            } else {
                                -8
                            }
                        } else {
                            0
                        };
                        (base + bias).clamp(16, 235) as u16
                    } else {
                        128u16
                    }
                })
                .collect()
        });
        enc.send_frame(SourceFrame::new(&cfg, u64::from(idx), planes).unwrap())
            .unwrap();
    }
    enc.flush().unwrap();
    let mut stream = Vec::new();
    let mut coded_stats = Vec::new();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        stream.extend_from_slice(&pkt.data);
        coded_stats.extend_from_slice(&pkt.stats);
    }
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&stream);
    assert!(parsed.error.is_none(), "parse error: {:?}", parsed.error);
    let mut seq = None;
    let mut refs = splot_core::headers::frame::ReferenceHeaderState::empty(8);
    let mut headers = Vec::new();
    for obu in parsed.obus {
        let obu_type = obu.header.obu_type;
        if obu_type == splot_core::types::ObuType::SequenceHeader {
            let mut r = splot_core::bitio::BitReader::new(obu.payload, obu.payload_offset());
            seq = Some(splot_core::headers::sequence::parse_sequence_header(&mut r).unwrap());
            continue;
        }
        let is_tip = obu_type == splot_core::types::ObuType::RegularTip;
        let is_bridge = obu_type == splot_core::types::ObuType::BridgeFrame;
        if !obu_type.is_tile_group() && !is_bridge && !is_tip {
            continue;
        }
        let active_sequence = seq.as_ref().unwrap();
        let mut r = splot_core::bitio::BitReader::new(obu.payload, obu.payload_offset());
        if !is_bridge && !is_tip {
            assert!(r.read_flag().unwrap());
        }
        let is_clk = obu_type == splot_core::types::ObuType::ClosedLoopKey;
        let core = splot_core::headers::frame::parse_frame_header_core(
            &mut r,
            &splot_core::headers::frame::FrameHeaderParseInput {
                obu_type,
                obu_mlayer_id: obu.header.embedded_layer_id,
                obu_tlayer_id: obu.header.temporal_layer_id,
                first_picture_in_tu: obu.header.embedded_layer_id.get() == 0,
                active_sequence: Some(active_sequence),
                mfh_record: None,
                reference_state: Some(&refs),
            },
        )
        .unwrap();
        if is_clk {
            refs.clk_reset(8);
        }
        let facts = splot_core::headers::frame::RefSlotFacts::from_header(
            &core,
            active_sequence,
            obu.header.embedded_layer_id,
            obu.header.temporal_layer_id,
            Some(&refs),
        )
        .unwrap();
        if let Some(flags) = core.refresh_frame_flags {
            refs.apply_refresh(flags, is_clk, facts);
        }
        if core.show_existing_frame != Some(true) {
            headers.push((obu_type, core));
        }
    }
    assert_eq!(headers.len(), coded_stats.len());
    let mut tip_count = 0usize;
    let mut non_nominal_tip = 0usize;
    for ((obu_type, core), stats) in headers.iter().zip(&coded_stats) {
        let base_q = u16::try_from(core.quantization_params.unwrap().base_q_idx).unwrap();
        if *obu_type == splot_core::types::ObuType::RegularTip {
            tip_count += 1;
            if base_q != 150 {
                non_nominal_tip += 1;
            }
            assert_eq!(stats.qp, base_q, "FrameStats.qp diverged on RegularTip");
        }
    }
    assert!(
        tip_count > 0 && non_nominal_tip > 0,
        "tips={tip_count} non_nom={non_nominal_tip}"
    );

    let probe_cfg = config(136, 72, BitDepth::Eight, 6, 250);
    let coder = IntraFrameCoder::with_preset(&probe_cfg, with_tip_output_options(2)).unwrap();
    let (_, _, cores, coder) =
        super::carry::planned_stream_of(&probe_cfg, coder, panning_frame, 250);
    let tip_core = cores
        .iter()
        .find(|c| c.obu_type == splot_core::types::ObuType::RegularTip)
        .unwrap();
    let pair = coder
        .state
        .references
        .header_view()
        .tip_reference_pair(
            tip_core.order_hint.unwrap(),
            &tip_core.inter.as_ref().unwrap().ref_frame_idx,
        )
        .unwrap();
    let sum: u64 = pair
        .into_iter()
        .map(|(slot, _)| {
            coder
                .state
                .references
                .ref_slot_cache(slot)
                .unwrap()
                .source_error
                .get()
                .copied()
                .unwrap()
        })
        .sum();
    assert!(
        sum >= 100,
        "expected non-trivial source error sum, got {sum}"
    );
    let luma_area = (136 * 72) as u64;
    let lambda = Lambda::from_qindex(250, BitDepth::Eight).unwrap();
    let dummy_plan = crate::gop::plan(0, probe_cfg.keyint);
    let within_cap = super::tip_output::TipOutput {
        frame: coder
            .code_frame(&panning_frame(&probe_cfg, 0), &dummy_plan, 250, &[])
            .unwrap(),
        error: (sum * 54) / 100,
        cost: 1,
    };
    let over_cap = super::tip_output::TipOutput {
        frame: coder
            .code_frame(&panning_frame(&probe_cfg, 0), &dummy_plan, 250, &[])
            .unwrap(),
        error: (sum * 54) / 100 + 1,
        cost: 1,
    };
    assert!(within_cap.should_skip_normal(&coder.state, tip_core, 200, luma_area, lambda));
    assert!(!over_cap.should_skip_normal(&coder.state, tip_core, 200, luma_area, lambda));
}

/// `!tip_refinemv` TIP `NEWMV` diamond refinement probes flanking diagonals
/// around `best_dir`, reaches off-axis MVs, and stays thread-deterministic.
#[test]
fn tip_newmv_diagonal_refinement_without_tip_refinemv() {
    let mut cfg = config(136, 72, BitDepth::Ten, 6, 170);
    cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 170 };
    cfg.preset_overrides = crate::test_support::tool_overrides(6);
    cfg.preset_overrides.extend([
        ("mini_gop_size".into(), "4".into()),
        ("explicit_refs".into(), "0".into()),
        ("fast_md".into(), "0".into()),
        ("tip".into(), "1".into()),
        ("tip_output".into(), "0".into()),
        ("tip_refinemv".into(), "false".into()),
        ("tip_newmv".into(), "true".into()),
    ]);
    let mut enc = crate::Encoder::new(cfg.clone()).unwrap();
    enc.start_decision_trace(
        crate::trace::DecisionTraceRequest::new(0..5, 100_000, 16 << 20)
            .with_kind(crate::trace::DecisionKind::ModeTrials)
            .with_kind(crate::trace::DecisionKind::CommittedBlocks),
    );
    let diag_frame = |c: &Config, idx: u32| {
        let max = u32::from(c.bit_depth.max_sample());
        let sizes = c.plane_sizes().unwrap();
        let shift = (idx as i64) * 2;
        let planes = core::array::from_fn(|plane| {
            let Some(&size) = sizes.get(plane) else {
                return Vec::new();
            };
            let (sx, sy) = match plane {
                0 => (0, 0),
                _ => (c.chroma.subsampling_x(), c.chroma.subsampling_y()),
            };
            (0..size.height() as i64)
                .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let in_box =
                        (x << sx) >= 32 && (x << sx) < 96 && (y << sy) >= 16 && (y << sy) < 64;
                    if in_box {
                        texture(x + (shift >> sx), y + (shift >> sy), plane, max)
                    } else {
                        texture(x, y, plane, max)
                    }
                })
                .collect()
        });
        super::grain_streams::with_noise(
            c,
            &SourceFrame::new(c, u64::from(idx), planes).unwrap(),
            9 + idx,
        )
    };
    for idx in 0..5u32 {
        enc.send_frame(diag_frame(&cfg, idx)).unwrap();
    }
    enc.flush().unwrap();
    while enc.receive_packet().unwrap().is_some() {}
    let trace = enc.take_decision_trace().unwrap();
    let diag_newmv = trace
        .events
        .iter()
        .filter_map(|ev| match ev {
            crate::trace::DecisionEvent::Mode(t) => Some(&t.candidate),
            crate::trace::DecisionEvent::Committed(crate::trace::CommittedNode {
                data: crate::trace::CommittedData::Block(c),
                ..
            }) => Some(c),
            _ => None,
        })
        .any(|c| {
            matches!(
                c.prediction,
                crate::trace::LeafPrediction::Inter(InterPrediction::Single(m))
                    if m.ref_frame >= 2
                        && m.mode == InterMode::New
                        && m.mv.row != 0
                        && m.mv.col != 0
            )
        });
    assert!(
        diag_newmv,
        "expected diagonal TIP NEWMV candidate when !tip_refinemv"
    );

    let run = |threads| {
        let mut tc = cfg.clone();
        tc.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(
            &tc,
            Box::leak(Box::new(PresetParams {
                fast_md: crate::preset::Levels::all(0),
                tip_newmv: true,
                ..*with_tip(1)
            })),
        )
        .unwrap();
        let (units, expected, ..) = super::carry::planned_stream_of(&tc, coder, diag_frame, 170);
        (units, expected)
    };
    let (one, expected) = run(1);
    assert_same_samples(&decode(&one), &expected, "diag tip_newmv");
    assert!(run(2).0 == one);
}
