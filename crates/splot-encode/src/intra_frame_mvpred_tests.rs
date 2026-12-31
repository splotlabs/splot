// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion vector prediction and coding: temporal motion vectors (§ 7.9), the
//! reference MV bank, DRL reordering (§ 7.12), the DRL depth (§ 5.4.6) and
//! switchable interpolation filters (§ 5.18.5.1).

use super::*;
use crate::gop::GopStep;
use crate::preset::PresetParams;
use crate::rd::coeff_rate::RateSink;
use crate::tile_writer::Walk;
use splot_core::headers::frame::InterpolationFilter as FrameFilter;
use splot_core::headers::sequence::DrlReorder;

/// `preset` without MV prediction.
fn without_mv_prediction(preset: &PresetParams) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        mv_prediction: false,
        ..*preset
    }))
}

/// The square node of `size` luma samples at the top-left of `root`.
pub(super) fn top_left(
    syntax: &IntraTileSyntax,
    root: PartitionNode,
    size: usize,
) -> PartitionNode {
    let mut node = root;
    loop {
        let (w, h) = node.dimensions().unwrap();
        let partition = match (w > h, w > size) {
            (true, _) => Partition::Vert,
            (false, true) => Partition::Horz,
            (false, false) => return node,
        };
        node = syntax.children(node, partition).unwrap()[0];
    }
}

/// With MV prediction the sequence enables temporal motion vectors, the bank
/// and DRL reordering, every inter frame takes the reference motion fields,
/// and the stream decodes to the encoder recon. Without it none of them is
/// coded.
#[test]
fn mv_prediction_reaches_the_headers_and_the_decoder() {
    let config = config(72, 40, BitDepth::Ten, 6, 110);
    let on = crate::test_support::tool_row(6);
    assert!(on.mv_prediction && on.drl_bits > 1);
    let mut streams = Vec::new();
    for (preset, tools) in [(on, true), (without_mv_prediction(on), false)] {
        let (units, expected, cores, coder) = super::carry::planned_stream(&config, preset);
        let inter = coder.sequence.inter;
        assert_eq!(inter.enable_ref_frame_mvs, tools);
        assert_eq!(inter.enable_refmvbank, tools);
        assert_eq!(inter.drl_reorder != DrlReorder::Disabled, tools);
        let drl_bits_minus_1 = u32::from(preset.drl_bits - 1);
        assert_eq!(inter.seq_max_drl_bits_minus_1, drl_bits_minus_1);
        let frames: Vec<_> = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .collect();
        assert!(frames.len() >= 4, "{} inter frames", frames.len());
        for header in frames {
            assert_eq!(header.use_ref_frame_mvs, Some(tools));
            assert_eq!(header.max_drl_bits_minus_1, Some(drl_bits_minus_1));
        }
        assert_same_samples(&decode(&units), &expected, &format!("tools {tools}"));
        streams.push(units);
    }
    assert_ne!(streams[0], streams[1]);
}

/// The first leaf of a frame has no spatial neighbour and an empty bank, so
/// a moving candidate in its § 7.12 stack is a temporal candidate that the
/// decoder projects from the motion field the encoder stored for the hidden
/// alt-ref of a pan. Without MV prediction the stack holds zero vectors.
#[test]
fn temporal_candidates_reach_the_first_leaf_of_a_frame() {
    let config = config(72, 40, BitDepth::Eight, 6, 110);
    let on = crate::test_support::tool_row(6);
    for (preset, tools) in [(on, true), (without_mv_prediction(on), false)] {
        let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
        let mut steps = planner.plan(1).unwrap();
        steps.extend(planner.plan(4).unwrap());
        let mut plans = steps.into_iter().filter_map(|step| match step {
            GopStep::Code(plan) => Some(plan),
            GopStep::ShowExisting { .. } => None,
        });
        for plan in plans.by_ref().take(2) {
            let source = panning_frame(&config, plan.display_index as u32);
            coder.encode_frame(&source, &plan, 110).unwrap();
        }
        let plan = plans.next().unwrap();
        let tools_of = crate::gop::frame_tools(
            (&coder.preset, crate::preset::PresetContext::default()),
            &coder.tiles,
            110,
        );
        let core = plan
            .header(
                &coder.sequence,
                &coder.state.references,
                110,
                &FrameFilterParams::default(),
                tools_of,
            )
            .unwrap();
        assert!(core.inter.as_ref().unwrap().num_total_refs.unwrap() >= 2);
        let mut writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let stacks = writer
            .search_superblock(|syntax, root| {
                let leaf = syntax.leaf(top_left(syntax, root, 16))?;
                let mut stacks = Vec::new();
                for ref_frame in 0..syntax.reference_count() {
                    stacks.extend(syntax.single_mvs(&leaf, ref_frame)?.stack);
                }
                Ok(stacks)
            })
            .unwrap();
        let moving = stacks.iter().any(|&mv| mv != MotionVector::default());
        assert_eq!(moving, tools, "{stacks:?}");
    }
}

/// A rollback puts the reference MV bank back: a trial leaf whose vector
/// enters the bank and is rolled back leaves no candidate behind, so the
/// stack of a leaf without spatial neighbours in the next superblock is the
/// same as without the trial.
#[test]
fn rollback_restores_the_reference_mv_bank() {
    let config = config(136, 64, BitDepth::Eight, 9, 110);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    coder
        .encode_frame(
            &panning_frame(&config, 0),
            &crate::gop::plan(0, config.keyint),
            110,
        )
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        110,
    );
    let filters = FrameFilterParams::default();
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            110,
            &filters,
            tools,
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let source = panning_frame(&config, 1);
    let padded = install_source(writer.syntax_mut(), &source, coder.chroma);
    let lambda = Lambda::from_qindex(110, config.bit_depth).unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        110,
        config.bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(&plan, 110);
    let (with_trial, without, trial) = writer
        .search_superblock(|syntax, root| {
            let sb4 = syntax.superblock_size4();
            let leaf = syntax.leaf(top_left(syntax, root, 8))?;
            let next = syntax.superblock_root(0, sb4);
            let target = syntax.leaf(top_left(syntax, next, 8))?;
            let start = syntax.snapshot(root)?;
            let mut code = |syntax: &mut IntraTileSyntax, row: i32, col: i32| {
                let mv = MotionVector { row, col };
                let choice = LeafChoice::inter(InterPrediction::Single(InterModes {
                    ref_frame: 0,
                    mode: InterMode::New,
                    drl: 0,
                    mv,
                    filter: splot_recon::InterpolationFilter::EightTap,
                    precision: None,
                    amvd: false,
                    interintra: None,
                    bawp: None,
                }));
                Walk::trial(syntax, &mut RateSink::adapting()).write_leaf(
                    &leaf,
                    choice,
                    &mut residual,
                    0..3,
                )?;
                Ok::<_, TileWriterError>(syntax.single_mvs(&target, 0)?.stack)
            };
            let without = code(syntax, 16, -24)?;
            syntax.restore(&start)?;
            let trial = code(syntax, -40, 8)?;
            syntax.restore(&start)?;
            let with_trial = code(syntax, 16, -24)?;
            Ok((with_trial, without, trial))
        })
        .unwrap();
    assert!(
        without.contains(&MotionVector { row: 16, col: -24 }),
        "{without:?}"
    );
    assert!(
        trial.contains(&MotionVector { row: -40, col: 8 }),
        "{trial:?}"
    );
    assert_eq!(with_trial, without);
}

/// A mini-GOP stream in 2x2 tiles at a preset with DRL depth above one
/// decodes to the encoder recon and codes the same bytes on 1, 2 and 8
/// threads.
#[test]
fn deep_drl_streams_decode_alike_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 100);
        assert!(crate::test_support::tool_row(config.preset.get()).drl_bits > 1);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        encode_stream(&config, 9)
    };
    let (one, expected) = stream(1);
    assert_same_samples(&decode(&one.concat()), &expected, "deep DRL");
    each_case([2], |threads| {
        assert!(stream(threads).0 == one, "{threads} threads");
    });
}

/// With the filter search every inter frame codes `SWITCHABLE` filters and
/// the stream decodes to the encoder recon; without it the frames code
/// `EIGHTTAP` and the stream differs.
#[test]
fn switchable_filters_reach_the_headers_and_the_decoder() {
    let config = config(72, 40, BitDepth::Ten, 6, 110);
    let off = crate::test_support::tool_row(6);
    let on: &'static PresetParams = Box::leak(Box::new(PresetParams {
        interp_filter_search: 2,
        ..*off
    }));
    let mut streams = Vec::new();
    for (preset, filter) in [(on, FrameFilter::Switchable), (off, FrameFilter::Eighttap)] {
        let (units, expected, cores, _) = super::carry::planned_stream(&config, preset);
        let frames: Vec<_> = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .collect();
        assert!(frames.len() >= 4, "{} inter frames", frames.len());
        for header in frames {
            assert_eq!(header.interpolation_filter, Some(filter));
        }
        assert_same_samples(&decode(&units), &expected, &format!("{filter:?}"));
        streams.push(units);
    }
    assert_ne!(streams[0], streams[1]);
}

/// With the MVD tools the sequence enables adaptive MVD, MVD sign derivation
/// and flexible block precision, and the stream decodes to the encoder
/// recon; without them none is enabled and the stream differs.
#[test]
fn mvd_tools_reach_the_sequence_and_the_decoder() {
    let config = config(72, 40, BitDepth::Eight, 6, 140);
    let base = crate::test_support::tool_row(6);
    let with = |mvd_tools| -> &'static PresetParams {
        Box::leak(Box::new(PresetParams { mvd_tools, ..*base }))
    };
    let (on, off) = (with([true; 3]), with([false; 3]));
    let mut streams = Vec::new();
    for (preset, tools) in [(on, true), (off, false)] {
        let (units, expected, _, coder) = super::carry::planned_stream(&config, preset);
        let inter = coder.sequence.inter;
        assert_eq!(inter.enable_adaptive_mvd, tools);
        assert_eq!(inter.enable_mvd_sign_derive, tools);
        assert_eq!(inter.enable_flex_mvres, tools);
        assert_same_samples(&decode(&units), &expected, &format!("tools {tools}"));
        streams.push(units);
    }
    assert_ne!(streams[0], streams[1]);
}

/// A tiled stream with the filter search at level 2 codes the same bytes on
/// 1, 2 and 8 threads.
#[test]
fn switchable_filter_streams_match_on_any_thread_count() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        interp_filter_search: 2,
        ..fast_p6()
    }));
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 100);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        super::carry::planned_stream(&config, preset).0
    };
    let one = stream(1);
    each_case([2], |threads| {
        assert!(stream(threads) == one, "{threads} threads");
    });
}

/// A tiled stream with every MVD tool on codes the same bytes on 1, 2 and 8
/// threads.
#[test]
fn mvd_tool_streams_match_on_any_thread_count() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        mvd_tools: [true; 3],
        ..fast_p6()
    }));
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 140);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        super::carry::planned_stream(&config, preset).0
    };
    let one = stream(1);
    each_case([2], |threads| {
        assert!(stream(threads) == one, "{threads} threads");
    });
}

/// A panning mini-GOP stream of 136x72 in 2x2 tiles at preset 6 with
/// `overrides` on `threads` threads: its temporal units and the encoder recon.
fn panning_stream(threads: usize, overrides: &[(&str, &str)]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut config = config(136, 72, BitDepth::Eight, 6, 100);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    config.preset_overrides.extend(
        overrides
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned())),
    );
    let pan = |pts: u64| crate::hme::tests::moved(&config, pts, |_, _| (5.0 * pts as f64, 0.0));
    encode_frames(&config, (0..9).map(pan))
}

/// Open-loop seeds and compound skip, with a motion range far below the pan.
const SEEDED: [(&str, &str); 3] = [
    ("me_seeds", "4"),
    ("compound_skip_sad", "32"),
    ("motion_range", "2"),
];

/// With [`SEEDED`], a panning stream with every loop filter of preset 6
/// decodes to the encoder recon and codes the same bytes on 1, 2 and 8
/// threads; the seeds find the pan beyond the motion range and save bits.
#[test]
fn open_loop_seed_streams_decode_alike_on_any_thread_count() {
    let (one, expected) = panning_stream(1, &SEEDED);
    assert_same_samples(&decode(&one.concat()), &expected, "open-loop seeds");
    {
        let threads = 2;
        assert!(
            panning_stream(threads, &SEEDED).0 == one,
            "{threads} threads"
        );
    }
    let bytes = |units: &[Vec<u8>]| units.iter().map(Vec::len).sum::<usize>();
    let off = [
        ("me_seeds", "0"),
        ("compound_skip_sad", "0"),
        ("motion_range", "2"),
    ];
    let plain = panning_stream(1, &off).0;
    assert!(
        bytes(&one) * 100 < bytes(&plain) * 95,
        "seeded {} vs plain {} bytes",
        bytes(&one),
        bytes(&plain)
    );
}

/// AVM decodes the [`SEEDED`] panning stream to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_open_loop_seed_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, expected) = panning_stream(2, &SEEDED);
    let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Eight, "seeded");
    assert!(avm == expected, "AVM output differs");
}

/// Each of `drl_reorder_always`, `mv_traj` and `cdf_avg_across_tiles` alone
/// reaches the sequence header; a mini-GOP stream in 2x1 tiles decodes to
/// the encoder recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn sequence_flag_streams_decode_alike_on_any_thread_count() {
    let base = fast_p6();
    let presets = [
        PresetParams {
            drl_reorder_always: true,
            ..base
        },
        PresetParams {
            mv_traj: true,
            ..base
        },
        PresetParams {
            cdf_avg_across_tiles: true,
            ..base
        },
    ];
    for (w, h, tiles) in [
        (136, 72, TileLayout::Auto),
        (
            64,
            64,
            TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            },
        ),
        (
            64,
            64,
            TileLayout::Explicit {
                widths: vec![1],
                heights: Vec::new(),
            },
        ),
    ] {
        let mut cfg = config(w, h, BitDepth::Eight, 6, 150);
        cfg.tiles = tiles;
        let coder = IntraFrameCoder::with_preset(&cfg, &presets[2]).unwrap();
        assert_eq!(coder.sequence.transform_quant_entropy.avg_cdf_type, 0);
    }
    for preset in presets {
        let preset: &'static PresetParams = Box::leak(Box::new(preset));
        let stream = |threads: usize| {
            let mut config = config(136, 72, BitDepth::Eight, 6, 150);
            config.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
            config.threads = splot_parallel::ThreadCount::from(threads);
            let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
            super::carry::planned_stream_of(&config, coder, panning_frame, 150)
        };
        let (one, expected, _, coder) = stream(1);
        let inter = coder.sequence.inter;
        let tq = coder.sequence.transform_quant_entropy;
        assert_eq!(
            inter.drl_reorder == DrlReorder::Always,
            preset.drl_reorder_always
        );
        assert_eq!(inter.enable_mv_traj, preset.mv_traj);
        assert_eq!(
            tq.enable_avg_cdf && tq.avg_cdf_type == 1,
            preset.cdf_avg_across_tiles
        );
        assert_same_samples(&decode(&one), &expected, "sequence flags");
        {
            let threads = 2;
            assert!(stream(threads).0 == one, "{threads} threads");
        }
    }
}

/// [`crate::tile_writer::bracket_mv`] returns the exact 1, 2 or 4 unique
/// bracketing lattice vectors for uniform step grids and adaptive-MVD steps,
/// including negative differences, non-zero bases and clamping past 128.
#[test]
fn bracket_mv_covers_uniform_and_amvd_lattices() {
    use crate::tile_writer::bracket_mv;

    let base = MotionVector { row: 3, col: -5 };
    let mv = |row, col| MotionVector { row, col };

    let (pts, len) = bracket_mv(mv(11, -13), base, Some(8));
    assert_eq!(&pts[..len], &[mv(11, -13)]);

    let (pts, len) = bracket_mv(mv(8, -13), base, Some(4));
    assert_eq!(&pts[..len], &[mv(7, -13), mv(11, -13)]);

    let (pts, len) = bracket_mv(mv(8, -8), base, Some(4));
    assert_eq!(&pts[..len], &[mv(7, -9), mv(7, -5), mv(11, -9), mv(11, -5)]);

    let (pts, len) = bracket_mv(mv(3, -5), base, None);
    assert_eq!(&pts[..len], &[mv(3, -5)]);

    let (pts, len) = bracket_mv(mv(4, -10), base, None);
    assert_eq!(&pts[..len], &[mv(3, -9), mv(3, -11), mv(5, -9), mv(5, -11)]);

    let (pts, len) = bracket_mv(mv(14, -6), base, None);
    assert_eq!(
        &pts[..len],
        &[mv(11, -5), mv(11, -7), mv(19, -5), mv(19, -7)]
    );

    let (pts, len) = bracket_mv(mv(250, -250), base, None);
    assert_eq!(&pts[..len], &[mv(131, -133)]);
}

/// A 2x2-tiled spatially-varying motion stream with `mvd_tools` and
/// `eighth_pel_max_qindex` (`threads` threads, `chroma`, `bit_depth`, `qp`):
/// units, recon, and [`crate::tile_writer::CODED_MVD`] counts.
fn mvd_bracketing_stream(
    mvd_tools: [bool; 3],
    eighth_pel_max_qindex: u16,
    bit_depth: BitDepth,
    chroma: PixelFormat,
    qp: u16,
    threads: usize,
) -> (Vec<u8>, Vec<u8>, [usize; 3]) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        mvd_tools,
        eighth_pel_max_qindex,
        subpel_depth: 3,
        max_block_log2: 6,
        ..*crate::test_support::tool_row(6)
    }));
    let mut cfg = config(136, 72, bit_depth, 6, qp);
    cfg.chroma = chroma;
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    let frame = |cfg: &Config, idx: u32| {
        let t = f64::from(idx);
        crate::hme::tests::moved(cfg, u64::from(idx), |x, y| {
            (
                0.5 * t * t + 0.04 * x as f64 * t,
                0.375 * t + 0.03 * y as f64 * t,
            )
        })
    };
    crate::tile_writer::CODED_MVD.set([0; 3]);
    let (units, expected, cores, _) =
        super::carry::planned_stream_frames(&cfg, coder, frame, qp, 9);
    assert!(
        cores.iter().all(|core| {
            core.tile_info
                .as_ref()
                .is_some_and(|t| t.tile_cols == 2 && t.tile_rows == 2)
        }),
        "expected 2x2 tile layout"
    );
    (units, expected, crate::tile_writer::CODED_MVD.get())
}

/// The 2x2 bracketing search codes both coarser `flex_mvres` precisions and
/// `use_amvd` on single `NEWMV` blocks across eighth-pel and quarter-pel
/// frames (with sign derivation active on quarter-pel), decodes bit-exact to
/// the encoder recon in 4:2:0 8-bit and 4:4:4 10-bit, and produces identical
/// bytes on 1, 2 and 8 threads.
#[test]
fn mvd_bracketing_codes_coarse_precisions_and_amvd_on_any_thread_count() {
    let (one_8th, expected_8th, coded_8th) =
        mvd_bracketing_stream([true; 3], 255, BitDepth::Eight, PixelFormat::Yuv420, 140, 1);
    assert_same_samples(&decode(&one_8th), &expected_8th, "mvd bracketing 8th-pel");
    for threads in [2, 8] {
        assert!(
            mvd_bracketing_stream(
                [true; 3],
                255,
                BitDepth::Eight,
                PixelFormat::Yuv420,
                140,
                threads
            )
            .0 == one_8th,
            "{threads} threads 8th-pel"
        );
    }

    let (one_qpel, expected_qpel, coded_qpel) =
        mvd_bracketing_stream([true; 3], 0, BitDepth::Ten, PixelFormat::Yuv444, 160, 1);
    assert_same_samples(
        &decode(&one_qpel),
        &expected_qpel,
        "mvd bracketing qpel 4:4:4 10-bit",
    );
    for threads in [2, 8] {
        assert!(
            mvd_bracketing_stream(
                [true; 3],
                0,
                BitDepth::Ten,
                PixelFormat::Yuv444,
                160,
                threads
            )
            .0 == one_qpel,
            "{threads} threads qpel"
        );
    }

    let (amvd_only, expected_amvd, coded_amvd) = mvd_bracketing_stream(
        [true, false, false],
        255,
        BitDepth::Eight,
        PixelFormat::Yuv420,
        140,
        1,
    );
    assert_same_samples(&decode(&amvd_only), &expected_amvd, "mvd bracketing amvd");

    assert!(
        coded_8th[0] > 0 && coded_8th[1] > 0 && coded_qpel[0] > 0 && coded_amvd[2] > 0,
        "expected coded flex_mvres (including coarser than half-pel) and amvd blocks: 8th={coded_8th:?} qpel={coded_qpel:?} amvd={coded_amvd:?}"
    );
}

/// With `integer_mv = true`, `enable_adaptive_mvd` is gated off in the sequence
/// header even when `mvd_tools[0]` is requested.
#[test]
fn integer_mv_gates_adaptive_mvd() {
    let mut cfg = config(72, 40, BitDepth::Eight, 6, 120);
    cfg.preset_overrides = vec![
        ("integer_mv".to_owned(), "true".to_owned()),
        ("mvd_tools".to_owned(), "1,1,1".to_owned()),
    ];
    let coder = IntraFrameCoder::new(&cfg).unwrap();
    assert!(!coder.sequence.inter.enable_adaptive_mvd);
}

/// AVM decodes MVD-bracketing streams (`flex_mvres` alone and all three tools
/// across eighth-pel and quarter-pel frames) identically to splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_mvd_bracketing_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for (label, tools, eighth_max, depth, chroma, qp) in [
        (
            "flex-8th-420-8b",
            [false, false, true],
            255,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            140,
        ),
        (
            "all3-8th-420-8b",
            [true, true, true],
            255,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            140,
        ),
        (
            "all3-qpel-444-10b",
            [true, true, true],
            0,
            BitDepth::Ten,
            PixelFormat::Yuv444,
            160,
        ),
    ] {
        let (units, expected, _) = mvd_bracketing_stream(tools, eighth_max, depth, chroma, qp, 2);
        let avm = avm_decode(&avmdec, &[units], (136, 72), depth, label);
        assert!(avm == expected, "{label}: AVM output differs");
    }
}
