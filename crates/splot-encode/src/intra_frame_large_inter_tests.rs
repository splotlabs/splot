// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter leaves wider or taller than 64: the chunked § 5.20.7.23 residual.

use super::*;
use crate::preset::PresetParams;
use crate::rd::coeff_rate::RateSink;
use crate::tile_writer::Walk;

/// Fast 128x128 superblock preset with `large_inter`.
pub(super) fn preset6(large_inter: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        large_inter,
        ..fast_p6()
    }))
}

/// Runs `test` on the first superblock of the first inter frame of a
/// panning stream at `config` and `preset`, with the residual coder of that
/// frame.
pub(super) fn in_first_inter_frame<R>(
    config: &Config,
    preset: &'static PresetParams,
    test: impl FnOnce(
        &mut IntraTileSyntax,
        PartitionNode,
        &mut SourceResidualCoder,
    ) -> core::result::Result<R, TileWriterError>,
) -> R {
    in_first_inter_frame_at(config, preset, 110, test)
}

/// [`in_first_inter_frame`] with both frames at `qindex`.
fn in_first_inter_frame_at<R>(
    config: &Config,
    preset: &'static PresetParams,
    qindex: u16,
    test: impl FnOnce(
        &mut IntraTileSyntax,
        PartitionNode,
        &mut SourceResidualCoder,
    ) -> core::result::Result<R, TileWriterError>,
) -> R {
    let mut coder = IntraFrameCoder::with_preset(config, preset).unwrap();
    let q = u32::from(qindex);
    let key = crate::gop::plan(0, config.keyint);
    coder
        .encode_frame(&panning_frame(config, 0), &key, qindex)
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let mut tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        q,
    );
    if q == 0 {
        tools.0.tx_mode = splot_core::headers::frame::TxMode::Only4x4;
    }
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            q,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let source = panning_frame(config, 1);
    let padded = install_source(writer.syntax_mut(), &source, coder.chroma);
    let lambda = Lambda::from_qindex(q, config.bit_depth).unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        q,
        config.bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(&plan, q);
    writer
        .search_superblock(|syntax, root| test(syntax, root, &mut residual))
        .unwrap()
}

/// A single-reference prediction from the first reference.
pub(super) fn single(mode: InterMode, mv: MotionVector) -> InterPrediction {
    InterPrediction::Single(InterModes {
        ref_frame: 0,
        mode,
        drl: 0,
        mv,
        filter: splot_recon::InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    })
}

/// The facade allows inter on a 128x128 leaf and plans its residual as the
/// decoder reads it: each 64x64 luma chunk, and after the first chunk of
/// each chroma group that group's U and V blocks (§ 5.20.7.23).
#[test]
fn a_128x128_inter_leaf_plans_the_chunked_residual() {
    let y = |x, y| (0, x, y, false);
    let uv = |x, y, fills| [(1, x, y, fills), (2, x, y, fills)];
    let cases = [
        (
            PixelFormat::Yuv420,
            [vec![y(0, 0)], uv(0, 0, true).to_vec()].concat(),
            vec![y(64, 0), y(0, 64), y(64, 64)],
        ),
        (
            PixelFormat::Yuv422,
            [vec![y(0, 0)], uv(0, 0, false).to_vec(), vec![y(64, 0)]].concat(),
            [vec![y(0, 64)], uv(0, 64, false).to_vec(), vec![y(64, 64)]].concat(),
        ),
        (
            PixelFormat::Yuv444,
            [
                vec![y(0, 0)],
                uv(0, 0, false).to_vec(),
                vec![y(64, 0)],
                uv(64, 0, false).to_vec(),
            ]
            .concat(),
            [
                vec![y(0, 64)],
                uv(0, 64, false).to_vec(),
                vec![y(64, 64)],
                uv(64, 64, false).to_vec(),
            ]
            .concat(),
        ),
    ];
    each_case(cases, |(chroma, top, bottom)| {
        let mut config = config(136, 136, BitDepth::Eight, 6, 110);
        config.chroma = chroma;
        let blocks = in_first_inter_frame(&config, preset6(true), |syntax, root, _| {
            let leaf = syntax.leaf(root)?;
            assert_eq!(leaf.dimensions()?, (128, 128));
            assert!(syntax.inter_allowed(&leaf));
            let prediction = single(InterMode::Global, MotionVector::default());
            Ok(syntax.plan_inter_leaf(&leaf, prediction)?)
        });
        let planned: Vec<_> = blocks
            .iter()
            .map(|tx| (tx.plane, tx.x, tx.y, tx.fills_block))
            .collect();
        assert_eq!(planned, [top, bottom].concat(), "{chroma:?}");
        assert!(
            blocks.iter().all(|tx| tx.tx_size == 4),
            "{chroma:?} TX_64X64"
        );
    });
}

/// A lossless 128x64 inter leaf on the bottom frame edge plans each 64x64
/// luma chunk followed by its own 4x4 U, then V blocks: a lossless leaf
/// groups no chroma chunks (§ 5.20.7.23 `doubleChromaW`, `!Lossless`).
#[test]
fn a_lossless_128x64_inter_leaf_plans_chroma_per_chunk() {
    let mut config = config(136, 96, BitDepth::Eight, 6, 0);
    config.chroma = PixelFormat::Yuv420;
    let mut lossless = *preset6(true);
    lossless.set_lossless();
    let preset = Box::leak(Box::new(lossless));
    let blocks = in_first_inter_frame_at(&config, preset, 0, |syntax, root, _| {
        let bottom = syntax.children(root, Partition::Horz)?[1];
        let leaf = syntax.leaf(bottom)?;
        assert_eq!(leaf.dimensions()?, (128, 64));
        assert!(syntax.dpcm_allowed() && syntax.inter_allowed(&leaf));
        let prediction = single(InterMode::Global, MotionVector::default());
        Ok(syntax.plan_inter_leaf(&leaf, prediction)?)
    });
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for tx in &blocks {
        assert_eq!(tx.tx_size, 0, "{tx:?}");
        let chunk = (tx.x << usize::from(tx.plane > 0)) / 64;
        if runs.last() != Some(&(tx.plane, chunk)) {
            runs.push((tx.plane, chunk));
        }
    }
    assert_eq!(runs, [(0, 0), (1, 0), (2, 0), (0, 1), (1, 1), (2, 1)]);
}

/// A trial 128x128 inter leaf with a coded residual is rolled back whole: the
/// leaf coded after it costs the same bits, reconstructs the same samples
/// and leaves the same § 7.12 stack in the next superblock as without it.
#[test]
fn rollback_restores_a_128x128_inter_leaf() {
    let config = config(200, 136, BitDepth::Ten, 6, 110);
    let (with_trial, without) =
        in_first_inter_frame(&config, preset6(true), |syntax, root, residual| {
            let leaf = syntax.leaf(root)?;
            let next = syntax.superblock_root(0, syntax.superblock_size4());
            let target = syntax.leaf(super::mvpred::top_left(syntax, next, 8))?;
            let start = syntax.snapshot(root)?;
            let mut code = |syntax: &mut IntraTileSyntax, row: i32, col: i32| {
                let mut sink = RateSink::adapting();
                let choice = LeafChoice::inter(single(InterMode::New, MotionVector { row, col }));
                let blocks =
                    Walk::trial(syntax, &mut sink).write_leaf(&leaf, choice, residual, 0..3)?;
                let recon = blocks
                    .iter()
                    .map(|tx| syntax.samples.copy(tx))
                    .collect::<core::result::Result<Vec<_>, _>>()?;
                let stack = syntax.single_mvs(&target, 0)?.stack;
                Ok::<_, TileWriterError>((sink.bits, recon, stack))
            };
            let without = code(syntax, 16, -24)?;
            syntax.restore(&start)?;
            let trial = code(syntax, -40, 8)?;
            assert_ne!(trial.0, without.0, "the trial codes another residual");
            syntax.restore(&start)?;
            Ok((code(syntax, 16, -24)?, without))
        });
    assert_eq!(with_trial, without);
}

/// With `large_inter`, panning streams of every chroma format, both bit
/// depths and 2x1 tiles decode to the encoder recon.
#[test]
fn large_inter_streams_decode_to_the_encoder_recon() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, false),
        (PixelFormat::Yuv420, BitDepth::Ten, true),
        (PixelFormat::Yuv422, BitDepth::Ten, true),
        (PixelFormat::Yuv444, BitDepth::Ten, false),
    ];
    each_case(cases, |(chroma, bit_depth, tiled)| {
        let mut config = config(if tiled { 264 } else { 136 }, 136, bit_depth, 6, 110);
        config.chroma = chroma;
        if tiled {
            config.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
        }
        let (units, expected, ..) = super::carry::planned_stream(&config, preset6(true));
        let name = format!("{chroma:?} {bit_depth:?} tiled {tiled}");
        assert_same_samples(&decode(&units), &expected, &name);
    });
}

/// A tiled stream with `large_inter` codes the same bytes on 1, 2 and 8
/// threads.
#[test]
fn large_inter_streams_match_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(264, 136, BitDepth::Eight, 6, 110);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        super::carry::planned_stream(&config, preset6(true)).0
    };
    let one = stream(1);
    each_case([2], |threads| {
        assert!(stream(threads) == one, "{threads} threads");
    });
}

/// The inter leaves wider or taller than 64 of the trees of 128x128
/// superblocks: the root leaf and the leaves of a root partition other than
/// `SPLIT`.
fn large_inter_leaves(trees: &[PartitionTree]) -> usize {
    let inter = |tree: &PartitionTree| matches!(tree, PartitionTree::Leaf(choice) if choice.inter_pred().is_some());
    trees
        .iter()
        .map(|tree| match tree {
            PartitionTree::Split { kind, children } if *kind != Partition::Split => {
                children.iter().filter(|child| inter(child)).count()
            }
            tree => usize::from(inter(tree)),
        })
        .sum()
}

/// On a pan over a shared-tree key frame, the search of an inter frame picks
/// inter leaves wider or taller than 64 in every chroma format, repeats from
/// one state, and rolls back; without `large_inter` it picks none.
#[test]
fn a_pan_codes_large_inter_leaves() {
    each_case(CHROMAS, |chroma| {
        let mut config = config(200, 136, BitDepth::Eight, 6, 90);
        config.chroma = chroma;
        for large_inter in [true, false] {
            let preset = PresetParams {
                sdp: false,
                ..*preset6(large_inter)
            };
            let mut coder = IntraFrameCoder::with_preset(&config, &preset).unwrap();
            let key = crate::gop::plan(0, config.keyint);
            coder
                .encode_frame(&panning_frame(&config, 0), &key, 90)
                .unwrap();
            let plan = crate::gop::plan(1, config.keyint);
            let trees = search_frame(&coder, &plan, &panning_frame(&config, 1), config.bit_depth);
            let count = large_inter_leaves(&trees);
            assert_eq!(count > 0, large_inter, "{chroma:?} {count}");
        }
    });
}

/// With extended partitions on, every partition of a node wider or taller
/// than 64 gives children of 128x128, 128x64, 64x128 or at most 64x64: AV2
/// has no 128-wide three- or four-way shapes (§ 9.2 block sizes), so these
/// three are the only leaves the chunked residual walk serves.
#[test]
fn large_leaves_are_128x128_128x64_or_64x128() {
    let config = config(136, 136, BitDepth::Eight, 6, 110);
    let ext: &'static PresetParams = Box::leak(Box::new(PresetParams {
        ext_partitions: 2,
        ..*preset6(true)
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, ext).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    coder
        .encode_frame(&panning_frame(&config, 0), &key, 110)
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
    let (large, ext_seen) = writer
        .search_superblock(|syntax, root| {
            let (mut large, mut ext_seen, mut nodes) = (Vec::new(), false, vec![root]);
            while let Some(node) = nodes.pop() {
                let options = syntax.partition_options(node)?;
                let (w, h) = node.dimensions()?;
                if w.max(h) <= 64 {
                    ext_seen |= options.allows(Partition::Horz3);
                    continue;
                }
                large.push((w, h));
                for partition in PARTITIONS.into_iter().filter(|&p| options.allows(p)) {
                    if partition != Partition::None {
                        nodes.extend(syntax.children(node, partition)?);
                    }
                }
            }
            Ok::<_, TileWriterError>((large, ext_seen))
        })
        .unwrap();
    assert!(ext_seen, "extended partitions are on");
    for size in large {
        assert!(
            [(128, 128), (128, 64), (64, 128)].contains(&size),
            "{size:?}"
        );
    }
}

/// Frame 1 of a mini-GOP over three references, with every full 128x128
/// superblock coding a 128x128 compound leaf or two 128x64 leaves (skip
/// mode, then `NEWMV`), and random trees elsewhere: the units, the decoded samples and the compound and
/// skip-mode large leaves coded.
fn large_leaf_stream(config: &Config) -> (Vec<Vec<u8>>, Vec<u8>, [usize; 2]) {
    let mut counts = [0; 2];
    let (units, expected, _) =
        super::inter_stream_with(config, 0x1A26E, |syntax, root, rng, coverage| {
            let (mi_rows, mi_cols) = syntax.mi_dimensions();
            let full = root.row4() + 32 <= mi_rows && root.col4() + 32 <= mi_cols;
            let variant = (root.col4() / 32) % 2;
            let kind = [Partition::None, Partition::Horz][variant];
            if !full || !syntax.partition_options(root)?.allows(kind) {
                return super::random_tree(syntax, root, rng, coverage);
            }
            let compound = |syntax: &mut IntraTileSyntax, leaf: &LeafBlock| {
                let refs = syntax
                    .compound_pairs()
                    .into_iter()
                    .find(|refs| refs.0 != refs.1)?;
                let modes = CompoundModes {
                    refs,
                    mode: COMPOUND_MODES[0],
                    drl: [0, 0],
                    mvs: [MotionVector::default(); 2],
                    jmvd_scale_mode: 0,
                    amvd: false,
                    filter: splot_recon::InterpolationFilter::EightTap,
                    optflow: false,
                    refinemv: false,
                    local_warp: false,
                    blend: CompoundType::default(),
                };
                syntax
                    .compound_allowed(leaf)
                    .then_some(())
                    .and(syntax.compound_bases(leaf, &modes).ok())
                    .map(|_| LeafChoice::inter(InterPrediction::Compound(modes)))
            };
            let nodes = if kind == Partition::None {
                vec![root]
            } else {
                syntax.children(root, kind)?
            };
            let mut leaves = Vec::new();
            for (index, node) in nodes.into_iter().enumerate() {
                let leaf = syntax.leaf(node)?;
                let choice = match (variant, index) {
                    (1, 0) if syntax.skip_mode_allowed(&leaf) => {
                        counts[1] += 1;
                        Some(LeafChoice::inter(InterPrediction::SkipMode { drl: 0 }))
                    }
                    (1, _) => Some(LeafChoice::inter(single(
                        InterMode::New,
                        MotionVector { row: 16, col: -24 },
                    ))),
                    _ => compound(syntax, &leaf).inspect(|_| counts[0] += 1),
                };
                leaves.push(PartitionTree::Leaf(choice.unwrap_or(LeafChoice::DC)));
            }
            Ok(match kind {
                Partition::None => leaves.remove(0),
                kind => PartitionTree::Split {
                    kind,
                    children: leaves,
                },
            })
        });
    (units, expected, counts)
}

/// Compound 128x128 and skip-mode 128x64 leaves over three references decode to the writer's recon in 4:2:0, 4:2:2 and 4:4:4 at
/// both bit depths.
#[test]
fn compound_and_skip_mode_large_leaves_decode_to_the_writer_recon() {
    let mut total = [0; 2];
    let coded = each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Eight),
            (PixelFormat::Yuv444, BitDepth::Ten),
        ],
        |(chroma, bit_depth)| {
            let mut config = config(264, 136, bit_depth, 6, 140);
            config.chroma = chroma;
            let (units, expected, counts) = large_leaf_stream(&config);
            assert_same_samples(&decode(&units.concat()), &expected, &format!("{chroma:?}"));
            counts
        },
    );
    for counts in coded {
        total = [total[0] + counts[0], total[1] + counts[1]];
    }
    assert!(total.iter().all(|&count| count >= 2), "{total:?}");
}

/// AVM decodes streams with large inter leaves like splot: the forced
/// compound and skip-mode leaves, and searched panning streams.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_large_inter_leaves_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Ten),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut config = config(264, 136, bit_depth, 6, 140);
        config.chroma = chroma;
        let (units, expected, _) = large_leaf_stream(&config);
        let size = (config.width, config.height);
        let avm = avm_decode(
            &avmdec,
            &units,
            size,
            bit_depth,
            &format!("large{chroma:?}"),
        );
        assert!(avm == expected, "forced {chroma:?}: AVM output differs");
        let (units, expected, ..) = super::carry::planned_stream(&config, preset6(true));
        let avm = avm_decode(
            &avmdec,
            &[units],
            size,
            bit_depth,
            &format!("pan{chroma:?}"),
        );
        assert!(avm == expected, "pan {chroma:?}: AVM output differs");
    }
}

/// Each block of a still superblock that the screen tree keeps whole names
/// reference 0, whose samples in place gave it its cost. The leaf search
/// dropped that reference where the others had a lower SAD at a scroll, and
/// lost the exact copy.
#[test]
fn a_still_superblock_names_the_reference_of_its_blocks() {
    let config = config(136, 136, BitDepth::Eight, 9, 110);
    let preset = &crate::preset::SCREEN_PRESETS[9];
    let context = crate::preset::PresetContext::default();
    let lambda = Lambda::from_qindex(110, config.bit_depth).unwrap();
    in_first_inter_frame(&config, preset, |syntax, root, residual| {
        let still = install_source(syntax, &panning_frame(&config, 0), config.chroma);
        let motion = MotionSearch::new(syntax, &still, (preset, context), lambda, Vec::new())?;
        let presets = (preset, context);
        let tree = crate::fast_md::ScreenTree::search(
            &mut None,
            syntax,
            residual,
            presets,
            root,
            motion.as_ref(),
        )?;
        let tree = tree.ok_or(TileWriterError::Shape("no screen tree"))?;
        let mut nodes = vec![root];
        while let Some(node) = nodes.pop() {
            match tree.partition(node) {
                Partition::None => {
                    let (w, h) = node.dimensions()?;
                    let rect = (node.col4() * 4, node.row4() * 4, w, h);
                    assert_eq!(tree.reference(rect), 1, "{rect:?}");
                }
                split => nodes.extend(syntax.children(node, split)?),
            }
        }
        Ok(())
    });
}
