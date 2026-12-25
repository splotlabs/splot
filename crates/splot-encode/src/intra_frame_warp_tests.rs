// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warped motion (§ 5.20.7.11 `is_warp`, § 5.20.7.14, § 5.20.7.7) in coded
//! streams. Random warp leaves of every model are covered by
//! `random_inter_leaves_decode_to_the_writer_recon`.

use super::*;
use crate::encoder_syntax::{WARP_DELTA_HIGH_MAX, WARP_DELTA_LOW_MAX, WarpModel, WarpModes};

/// A random warp prediction `leaf` can code, with a block vector near `mv`,
/// of the warp kind the coverage counts least so far; `None` where it codes
/// none.
pub(super) fn random_warp(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    rng: &mut Rng,
    mv: MotionVector,
    coverage: &mut Coverage,
) -> Option<InterPrediction> {
    let ref_frame = rng.below(syntax.reference_count() as u64) as usize;
    let options = syntax.warp_options(leaf, ref_frame).unwrap()?;
    let available = [
        options.local,
        options.extend,
        options.newmv && options.six_param,
        options.newmv,
        true,
    ];
    let kind = (0..5)
        .filter(|&kind| available[kind])
        .min_by_key(|&kind| coverage[23 + kind])?;
    let mut values = |count: usize, limit: i32| {
        let mut values = [0; 4];
        for value in values.iter_mut().take(count) {
            *value = rng.below(2 * limit as u64) as i32 - limit;
            *value += i32::from(*value >= 0);
        }
        values
    };
    let (model, warp_idx) = match kind {
        0 => (WarpModel::Local, 0),
        1 => (WarpModel::Extend, 0),
        2 => (
            WarpModel::Delta {
                high_precision: false,
                values: values(4, WARP_DELTA_LOW_MAX),
            },
            1,
        ),
        3 => (
            WarpModel::Delta {
                high_precision: true,
                values: values(2, WARP_DELTA_HIGH_MAX),
            },
            0,
        ),
        _ => (WarpModel::Candidate, rng.below(2) as usize),
    };
    let candidate = model == WarpModel::Candidate;
    let precisions = syntax.newmv_precisions(leaf).unwrap();
    let modes = WarpModes {
        ref_frame,
        model,
        warp_idx,
        drl: if candidate {
            0
        } else {
            rng.below(syntax.drl_count() as u64) as usize
        },
        mv: Some(mv),
        precision: if candidate {
            None
        } else {
            precisions
                .get(rng.below(precisions.len() as u64 + 1) as usize)
                .copied()
        },
        interintra: None,
    };
    let interintra = InterIntra {
        mode: rng.below(u64::from(INTERINTRA_MODES)) as u8,
        wedge: (rng.below(2) == 0).then(|| rng.below(68) as u8),
    };
    let with = WarpModes {
        interintra: Some(interintra),
        ..modes
    };
    let codes = syntax
        .inter_mvs(leaf, InterPrediction::Warp(WarpModes { mv: None, ..with }))
        .is_ok();
    assert!(codes <= candidate, "{with:?}");
    let modes = if codes {
        coverage[36] += 1;
        with
    } else {
        modes
    };
    coverage[22] += 1;
    coverage[23 + kind] += 1;
    Some(InterPrediction::Warp(modes))
}

/// Frame `index` of a smooth texture zooming in by `1/64` and turning by
/// about `1/128` radian per frame around the frame centre.
pub(super) fn zooming_frame(config: &Config, index: u32) -> SourceFrame {
    let max = i64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let (scale, turn) = (1024 - 16 * i64::from(index), 8 * i64::from(index));
    let planes = core::array::from_fn(|plane| {
        let size = sizes[plane];
        let (sx, sy) = match plane {
            0 => (0, 0),
            _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
        };
        let (cx, cy) = (size.width() as i64 / 2, size.height() as i64 / 2);
        (0..size.height() as i64)
            .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
            .map(|(x, y)| {
                let (dx, dy) = ((x - cx) << sx, (y - cy) << sy);
                let u = (dx * scale - dy * turn) / 1024 + 4096;
                let v = (dy * scale + dx * turn) / 1024 + 4096;
                let wave = |t: i64, period: i64| (t.rem_euclid(period) - period / 2).abs();
                let value =
                    (wave(u, 40) * 3 + wave(v, 28) * 4 + wave(u + v, 52) * 2 + plane as i64) * max
                        / 220;
                value.clamp(0, max) as u16
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Preset 6 with warped motion, and with `change` applied.
fn with_warp(change: impl FnOnce(&mut PresetParams)) -> &'static PresetParams {
    let mut params = PresetParams {
        warp: 1,
        ..fast_p6()
    };
    change(&mut params);
    Box::leak(Box::new(params))
}

/// A coded warp stream: its temporal units, the recon in display order, and
/// each coded frame's header and `(warp leaves, inter leaves)` in coding order.
pub(super) struct WarpStream {
    pub(super) units: Vec<u8>,
    pub(super) expected: Vec<u8>,
    pub(super) frames: Vec<(FrameHeaderCore, (usize, usize))>,
    coder: IntraFrameCoder,
}

/// Nine zooming frames in mini-GOPs at qp 180, where the encoder deblocks.
fn warp_stream(config: &Config, preset: &PresetParams) -> WarpStream {
    let coder = IntraFrameCoder::with_preset(config, preset).unwrap();
    zooming_stream(config, coder, |coded| {
        coded.warp.map_or((0, 0), |used| used.leaves)
    })
}

/// Nine zooming frames of `coder` in mini-GOPs at the constant qp of
/// `config`, each coded frame with the leaf counts `count` takes from it.
pub(super) fn zooming_stream(
    config: &Config,
    mut coder: IntraFrameCoder,
    count: impl Fn(&CodedFrame) -> (usize, usize),
) -> WarpStream {
    let RateControlMode::ConstantQp { qp } = config.rate_control else {
        unreachable!("these tests code at a constant qp")
    };
    let mini_gop = coder.preset.mini_gop_size.min(4);
    let mut planner = crate::gop::GopPlanner::new(config.keyint, mini_gop);
    let (mut units, mut recons, mut frames) = (Vec::new(), BTreeMap::new(), Vec::new());
    let mut queued = 9;
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            match step {
                crate::gop::GopStep::Code(plan) => {
                    let source = zooming_frame(config, plan.display_index as u32);
                    let mut coded = coder
                        .code_frame(&coder.state, &source, &plan, qp, &[])
                        .unwrap();
                    let core = coded
                        .tip_output
                        .clone()
                        .unwrap_or_else(|| coded.reference.as_ref().unwrap().0.clone());
                    frames.push((core, count(&coded)));
                    coder.commit(&mut coded).unwrap();
                    recons.insert(plan.display_index, recon_bytes(&coded, config.bit_depth));
                    units.extend(coded.temporal_unit);
                }
                crate::gop::GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    units.extend(
                        coder
                            .show_existing_frame(
                                slot,
                                None,
                                crate::gop::ShowExistingFlags::REGULAR,
                                display_index,
                            )
                            .unwrap(),
                    );
                }
            }
        }
    }
    WarpStream {
        units,
        expected: recons.into_values().flatten().collect(),
        frames,
        coder,
    }
}

/// Asserts that a frame codes warp leaves into a reference slot and a later
/// frame takes temporal vectors over that slot, so the decoder reads the warp
/// frame's § 7.22 motion records.
pub(super) fn assert_warp_records_consumed(
    frames: &[(FrameHeaderCore, (usize, usize))],
    case: &str,
) {
    let mut warp_slots = [false; 8];
    let mut consumed = false;
    for (core, (warp, _)) in frames {
        if let Some(inter) = &core.inter
            && inter.use_ref_frame_mvs == Some(true)
        {
            consumed |= inter
                .ref_frame_idx
                .iter()
                .any(|&slot| warp_slots[slot as usize]);
        }
        let refresh = core.refresh_frame_flags.unwrap_or(0);
        for (slot, has_warp) in warp_slots.iter_mut().enumerate() {
            if refresh & (1 << slot) != 0 {
                *has_warp = *warp > 0;
            }
        }
    }
    let warps: usize = frames.iter().map(|(_, (warp, _))| warp).sum();
    assert!(warps > 0, "{case}: no warp leaf");
    assert!(
        consumed,
        "{case}: no frame reads a warp frame's motion field"
    );
}

/// Mini-GOP streams with warped motion code warp leaves with every loop
/// filter enabled, later frames take temporal vectors from the warp frames,
/// and the streams decode to the encoder recon in 4:2:0 10-bit, 4:2:2 8-bit
/// and 4:4:4 10-bit.
#[test]
fn warp_streams_decode_to_the_encoder_recon() {
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut config = config(72, 56, bit_depth, 6, 180);
        config.chroma = chroma;
        let stream = warp_stream(&config, with_warp(|_| {}));
        let filter = stream.coder.sequence.filter;
        assert!(filter.enable_cdef && filter.enable_restoration && filter.enable_ccso);
        assert!(filter.enable_gdf, "{chroma:?}");
        assert!(
            stream.frames.iter().any(|(core, _)| core
                .deblocking_filter_params
                .as_ref()
                .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))),
            "{chroma:?}: no deblocked frame"
        );
        assert_warp_records_consumed(&stream.frames, &format!("{chroma:?}"));
        assert_same_samples(
            &decode(&stream.units),
            &stream.expected,
            &format!("{chroma:?}"),
        );
    }
}

/// A tiled warp stream codes warp leaves whose motion records a later frame
/// reads, codes the same bytes on 1, 2 and 8 threads, and decodes to the
/// encoder recon.
#[test]
fn warp_streams_match_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 180);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        warp_stream(&config, with_warp(|_| {}))
    };
    let one = stream(1);
    assert_warp_records_consumed(&one.frames, "tiled");
    assert_same_samples(&decode(&one.units), &one.expected, "tiled");
    {
        let threads = 2;
        let other = stream(threads);
        assert_warp_records_consumed(&other.frames, &format!("{threads} threads"));
        assert!(other.units == one.units, "{threads} threads");
    }
}

/// An inter frame of zooming content codes warp leaves and decodes to the
/// encoder recon.
#[test]
fn zoom_frames_code_warp_leaves() {
    let config = config(96, 64, BitDepth::Eight, 6, 90);
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        warp: 1,
        compound_types: 0,
        ..*crate::test_support::tool_row(6)
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let mut units = Vec::new();
    let mut expected = Vec::new();
    let mut warps = 0;
    for frame in 0..2 {
        let plan = crate::gop::plan(u64::from(frame), config.keyint);
        let mut coded = coder
            .code_frame(&coder.state, &zooming_frame(&config, frame), &plan, 90, &[])
            .unwrap();
        warps += coded.warp.map_or(0, |used| used.leaves.0);
        expected.extend(recon_bytes(&coded, config.bit_depth));
        coder.commit(&mut coded).unwrap();
        units.extend(coded.temporal_unit);
    }
    assert!(warps > 0);
    assert_same_samples(&decode(&units), &expected, "zoom");
}

/// A `force_integer_mv` warp stream codes `WARPMV` leaves only (§ 5.20.7.11),
/// which predict and store their motion by translation (§ 7.13.3.14), and
/// decodes to the encoder recon with later frames reading their motion.
#[test]
fn integer_mv_warp_streams_decode_to_the_encoder_recon() {
    let config = config(72, 56, BitDepth::Ten, 6, 180);
    let stream = warp_stream(&config, with_warp(|p| p.integer_mv = true));
    assert!(
        stream
            .frames
            .iter()
            .filter(|(core, (warp, _))| *warp > 0 && core.inter_tail.is_some())
            .all(|(core, _)| core
                .inter
                .as_ref()
                .is_some_and(|inter| inter.force_integer_mv == Some(true)))
    );
    assert_warp_records_consumed(&stream.frames, "integer mv");
    assert_same_samples(&decode(&stream.units), &stream.expected, "integer mv");
}

/// The warp search of the superblock roots of a zooming inter frame
/// returns at most `keep` models, cheapest first, each cheaper than the
/// translational cost it must beat, with the rate and the SATD the leaf codes
/// it with; a cost of zero admits none.
#[test]
fn warp_search_keeps_the_cheapest_models_under_the_bar() {
    let config = config(128, 128, BitDepth::Eight, 6, 90);
    let mut coder = IntraFrameCoder::with_preset(&config, with_warp(|_| {})).unwrap();
    let mut key = coder
        .code_frame(
            &coder.state,
            &zooming_frame(&config, 0),
            &crate::gop::plan(0, config.keyint),
            90,
            &[],
        )
        .unwrap();
    coder.commit(&mut key).unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            90,
            &FrameFilterParams::default(),
            crate::gop::frame_tools(
                (&coder.preset, crate::preset::PresetContext::default()),
                &coder.tiles,
                90,
            ),
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let source = zooming_frame(&config, 1);
    let padded = install_source(writer.syntax_mut(), &source, coder.chroma);
    let lambda = Lambda::from_qindex(90, config.bit_depth).unwrap();
    let motion = MotionSearch::new(
        writer.syntax(),
        &padded,
        (&coder.preset, crate::preset::PresetContext::default()),
        lambda,
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        90,
        config.bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(&plan, 90);
    let mut found = 0;
    while writer.next_superblock_root().is_some() {
        writer
            .search_superblock(|syntax, root| {
                let leaf = syntax.leaf(root)?;
                for keep in [1, 2] {
                    let warps = crate::warp::search(
                        syntax,
                        &motion,
                        &leaf,
                        (0, MotionVector::default(), u64::MAX),
                        keep,
                    )?;
                    assert!(warps.len() <= keep);
                    assert!(warps.windows(2).all(|pair| pair[0].0 <= pair[1].0));
                    found += warps.len();
                    for &(cost, warp) in &warps {
                        let mut sink = crate::rd::coeff_rate::RateSink::adapting();
                        syntax.price_inter_modes(&leaf, warp, &mut sink)?;
                        syntax.price_interp_filter(&leaf, warp, &mut sink)?;
                        let mut coded = motion.bits_cost(sink.bits);
                        for tx in syntax.luma_prediction(&leaf, warp)? {
                            coded += syntax.samples.block_satd(&tx)?;
                        }
                        assert_eq!(cost, coded, "{warp:?}");
                    }
                    if let Some(&(cost, _)) = warps.first() {
                        let under = crate::warp::search(
                            syntax,
                            &motion,
                            &leaf,
                            (0, MotionVector::default(), cost + 1),
                            keep,
                        )?;
                        assert!(!under.is_empty() && under.iter().all(|&(c, _)| c <= cost));
                    }
                }
                let none = crate::warp::search(
                    syntax,
                    &motion,
                    &leaf,
                    (0, MotionVector::default(), 0),
                    2,
                )?;
                assert!(none.is_empty());
                Ok(PartitionTree::Leaf(LeafChoice::DC))
            })
            .unwrap();
        writer
            .write_superblock(
                &SuperblockDecision {
                    tree: PartitionTree::Leaf(LeafChoice::DC),
                    segment: None,
                    bru_mode: None,
                },
                &mut residual,
            )
            .unwrap();
    }
    assert!(found > 0);
}

/// A stream whose leaves give two warp models an RD trial decodes to the
/// encoder recon, with later frames reading the warp frames' motion.
#[test]
fn two_model_warp_streams_decode_to_the_encoder_recon() {
    let config = config(72, 56, BitDepth::Eight, 6, 180);
    let stream = warp_stream(&config, with_warp(|p| p.warp = 2));
    assert_warp_records_consumed(&stream.frames, "warp 2");
    assert_same_samples(&decode(&stream.units), &stream.expected, "warp 2");
}

/// AVM decodes warp streams, with and without `force_integer_mv`, like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_warp_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (chroma, bit_depth, integer_mv) in [
        (PixelFormat::Yuv420, BitDepth::Ten, false),
        (PixelFormat::Yuv444, BitDepth::Eight, false),
        (PixelFormat::Yuv420, BitDepth::Eight, true),
    ] {
        let mut config = config(72, 56, bit_depth, 6, 180);
        config.chroma = chroma;
        let stream = warp_stream(&config, with_warp(|p| p.integer_mv = integer_mv));
        let avm = avm_decode(
            &avmdec,
            &[stream.units],
            (config.width, config.height),
            bit_depth,
            &format!("warp{chroma:?}{integer_mv}"),
        );
        assert!(
            avm == stream.expected,
            "{chroma:?} integer_mv {integer_mv}: AVM output differs"
        );
    }
}

/// A tiled qp-40 stream with `warp_interintra` `level`, `compound_local_warp`
/// and every inter candidate in the trials, on `threads` threads, and the
/// `WARPMV` inter-intra and compound `LOCALWARP` leaves it codes.
fn warp_tools_stream(level: u8, threads: usize) -> (WarpStream, [usize; 2]) {
    let mut config = config(136, 72, BitDepth::Eight, 6, 40);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    crate::tile_writer::CODED_WARP_TOOLS.set([0; 2]);
    let preset = with_warp(|p| {
        p.warp_interintra = level;
        p.compound_local_warp = true;
        p.mds0_budgets = crate::preset::Levels::all([u8::MAX; 3]);
        p.light_leaf = crate::preset::Levels::all(u8::MAX);
    });
    let stream = warp_stream(&config, preset);
    (stream, crate::tile_writer::CODED_WARP_TOOLS.get())
}

/// The warp search codes `WARPMV` inter-intra and compound `LOCALWARP`
/// leaves in frames that later frames reference; the stream decodes to the
/// encoder recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn warp_interintra_and_compound_local_warp_decode_on_any_thread_count() {
    let (one, coded) = warp_tools_stream(2, 1);
    assert!(coded.iter().all(|&count| count > 0), "{coded:?}");
    assert_warp_records_consumed(&one.frames, "warp tools");
    assert_same_samples(&decode(&one.units), &one.expected, "warp tools");
    {
        let threads = 2;
        assert!(
            warp_tools_stream(2, threads).0.units == one.units,
            "{threads} threads"
        );
    }
}

/// `warp_interintra = 3` re-searches all four modes under the winning wedge,
/// codes `WARPMV` inter-intra leaves, decodes to the encoder recon, and
/// matches across thread counts.
#[test]
fn warp_interintra_mode_research_decodes_on_any_thread_count() {
    let (one, coded) = warp_tools_stream(3, 1);
    assert!(coded[0] > 0, "{coded:?}");
    assert_warp_records_consumed(&one.frames, "warp ii3");
    assert_same_samples(&decode(&one.units), &one.expected, "warp ii3");
    assert!(warp_tools_stream(3, 2).0.units == one.units, "2 threads");
}

/// AVM decodes the warp inter-intra and compound `LOCALWARP` stream like
/// splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_warp_tools_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let (stream, _) = warp_tools_stream(2, 1);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&stream.units),
        (136, 72),
        BitDepth::Eight,
        "warp-tools",
    );
    assert!(avm == decode(&stream.units), "AVM output differs");
}

/// AVM decodes `warp_interintra = 3` streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_warp_interintra_mode_research_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let (stream, _) = warp_tools_stream(3, 1);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&stream.units),
        (136, 72),
        BitDepth::Eight,
        "warp-ii3",
    );
    assert!(avm == decode(&stream.units), "AVM output differs");
}

/// At the first leaf of an inter frame no neighbour has warp samples, so a
/// compound `NEW_NEWMV` with `use_local_warp` (which a memoized subtree,
/// coded again under other neighbours, can carry there) is not codable;
/// `snap_prediction` drops `use_local_warp` instead of failing the frame.
#[test]
fn snapping_drops_compound_local_warp_a_block_cannot_code() {
    let config = config(96, 72, BitDepth::Eight, 9, 60);
    let mut checked = 0;
    let tree = |syntax: &mut IntraTileSyntax,
                node: PartitionNode,
                rng: &mut Rng,
                coverage: &mut Coverage| {
        let leaf = syntax.leaf(node)?;
        let first = leaf.row4() == 0 && leaf.col4() == 0;
        let pair = syntax
            .compound_pairs()
            .into_iter()
            .find(|refs| refs.0 != refs.1);
        if let (true, Some(refs), true) = (first, pair, syntax.compound_allowed(&leaf)) {
            let plain = CompoundModes {
                refs,
                mode: crate::encoder_syntax::CompoundMode::NewNew,
                drl: [0; 2],
                mvs: [MotionVector { row: 8, col: -8 }; 2],
                jmvd_scale_mode: 0,
                amvd: false,
                filter: splot_recon::InterpolationFilter::EightTap,
                optflow: false,
                refinemv: false,
                local_warp: false,
                blend: CompoundType::default(),
            };
            let local = CompoundModes {
                local_warp: true,
                ..plain
            };
            assert!(syntax.compound_bases(&leaf, &local).is_err());
            let mut snap = |modes| crate::tile_writer::snap_prediction(syntax, &leaf, modes);
            let want = snap(InterPrediction::Compound(plain))?;
            assert_eq!(snap(InterPrediction::Compound(local))?, want);
            checked += 1;
        }
        super::random_tree(syntax, node, rng, coverage)
    };
    super::inter_stream_with(&config, 0x10CA, tree);
    assert!(checked > 0);
}
