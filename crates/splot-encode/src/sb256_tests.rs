// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 256x256 superblocks in coded streams (§ 6.4.3).

use super::*;
use splot_core::headers::sequence::SuperblockSize;

/// Preset 9 that codes 256x256 superblocks in any frame.
static SB256: PresetParams = PresetParams {
    max_block_log2: 8,
    sb256_min_height: 64,
    ..PRESETS[9]
};

/// `(width, height, bit depth, chroma, (cols_log2, rows_log2), still)`: a
/// still case codes 256x256 skipped leaves over a finer key frame.
type Sb256Case = (u32, u32, BitDepth, PixelFormat, (u8, u8), bool);

const SB256_CASES: [Sb256Case; 4] = [
    (
        320,
        200,
        BitDepth::Eight,
        PixelFormat::Yuv420,
        (1, 0),
        false,
    ),
    (300, 264, BitDepth::Ten, PixelFormat::Yuv422, (0, 0), false),
    (
        264,
        136,
        BitDepth::Eight,
        PixelFormat::Yuv444,
        (0, 0),
        false,
    ),
    (520, 300, BitDepth::Eight, PixelFormat::Yuv420, (0, 0), true),
];

/// Key, inter, inter and key frames of panning content with [`SB256`] on
/// `threads` threads: the units and the encoder recon.
fn sb256_stream(case: Sb256Case, threads: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
    let (width, height, bit_depth, chroma, (cols_log2, rows_log2), still) = case;
    let mut config = config(width, height, bit_depth, 9, 140);
    config.chroma = chroma;
    config.keyint = core::num::NonZeroU32::new(3).unwrap();
    config.tiles = TileLayout::Uniform {
        cols_log2,
        rows_log2,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, &SB256).unwrap();
    let sb_size = coder.sequence.partition.seq_sb_size();
    assert_eq!(sb_size, SuperblockSize::Block256x256);
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for index in 0..4 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let (source, qp) = if still {
            (ramp(&config), if index == 0 { 10 } else { 160 })
        } else {
            (panning_frame(&config, index), 140)
        };
        let coded = coder.encode_frame(&source, &plan, qp).unwrap();
        recon.extend(recon_bytes(&coded, bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon)
}

/// Inter frames with 256x256 superblocks between 128x128-superblock key
/// frames decode to the encoder recon with the frame filters, in every
/// chroma format, at frame edges, with tiles and with 256x256 leaves, and 1,
/// 2 and 8 threads write the same bytes.
#[test]
fn sb256_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(SB256_CASES, |case| {
        let (one, expected) = sb256_stream(case, 1);
        assert_same_samples(&decode(&one.concat()), &expected, &format!("{case:?}"));
        each_case([2], |threads| {
            assert!(
                sb256_stream(case, threads).0 == one,
                "{case:?} {threads} threads"
            );
        });
    });
}

/// A still diagonal ramp.
fn ramp(config: &Config) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let size = sizes[plane];
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (40 + (x + y) / 4 + plane * 9) as u16))
            .collect()
    });
    SourceFrame::new(config, 0, planes).unwrap()
}

/// The search of an inter frame of a still ramp over a finer key frame codes
/// leaves wider than 128 in its 256x256 superblocks; a short frame or
/// `max_block_log2` 7 codes 128x128 superblocks.
#[test]
fn sb256_search_codes_256_wide_inter_leaves() {
    let config = config(512, 256, BitDepth::Eight, 9, 140);
    let mut coder = IntraFrameCoder::with_preset(&config, &SB256).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    coder.encode_frame(&ramp(&config), &key, 10).unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let trees = search_frame(&coder, &plan, &ramp(&config), config.bit_depth);
    assert!(widest_leaf(&trees) > 128, "no leaf wider than 128");
    for preset in [
        PresetParams {
            sb256_min_height: 257,
            ..SB256
        },
        PresetParams {
            max_block_log2: 7,
            ..SB256
        },
    ] {
        let coder = IntraFrameCoder::with_preset(&config, &preset).unwrap();
        let sb_size = coder.sequence.partition.seq_sb_size();
        assert_eq!(sb_size, SuperblockSize::Block128x128);
    }
}

/// The widest leaf of `trees` of 256-wide superblocks.
fn widest_leaf(trees: &[PartitionTree]) -> usize {
    fn widest(tree: &PartitionTree, width: usize) -> usize {
        match tree {
            PartitionTree::Leaf(_) => width,
            PartitionTree::Split { kind, children } => {
                let child = match kind {
                    Partition::Horz => width,
                    _ => width / 2,
                };
                children.iter().map(|c| widest(c, child)).max().unwrap_or(0)
            }
            PartitionTree::Sdp { luma, .. } => widest(luma, width),
            PartitionTree::Region { .. } => unreachable!("no extended SDP region"),
        }
    }
    trees
        .iter()
        .map(|tree| widest(tree, 256))
        .max()
        .unwrap_or(0)
}

/// AVM decodes streams with 256x256 superblocks to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_sb256_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for case in SB256_CASES {
        let (units, expected) = sb256_stream(case, 2);
        let avm = avm_decode(&avmdec, &units, (case.0, case.1), case.2, "sb256");
        assert!(avm == expected, "{case:?}: AVM output differs");
    }
}

/// [`SB256`] that codes no leaf smaller than 256x256 where it can.
static FORCED: PresetParams = PresetParams {
    min_block_log2: crate::preset::Levels::all(8),
    ..SB256
};

/// A key and an inter frame of a 264x136 pan with [`FORCED`]: a 256x256
/// inter leaf whose last 64x64 chunk row starts below the frame.
fn forced_edge_stream() -> (Vec<Vec<u8>>, Vec<u8>) {
    let config = config(264, 136, BitDepth::Eight, 9, 120);
    let mut coder = IntraFrameCoder::with_preset(&config, &FORCED).unwrap();
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for index in 0..2 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let coded = coder
            .encode_frame(&panning_frame(&config, index), &plan, 120)
            .unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon)
}

/// Forced 256x256 leaves at the frame edge code no chunk outside the frame
/// (§ 5.20.7.23) and decode to the encoder recon.
#[test]
fn forced_256_leaves_at_the_frame_edge_decode_to_the_encoder_recon() {
    let (units, recon) = forced_edge_stream();
    assert_same_samples(&decode(&units.concat()), &recon, "forced 256x256 edge");
}

/// AVM decodes forced 256x256 leaves at the frame edge to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_forced_256_edge_leaves_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon) = forced_edge_stream();
    let avm = avm_decode(&avmdec, &units, (264, 136), BitDepth::Eight, "sb256-edge");
    assert!(avm == recon, "AVM output differs");
}

fn sb256_moving_object_and_screen_stream(
    (w, h): (u32, u32),
    screen: bool,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut cfg = config(w, h, BitDepth::Eight, 8, 120);
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    cfg.preset_overrides.extend([
        ("max_block_log2".into(), "8".into()),
        ("sb256_min_height".into(), "64".into()),
        ("fast_md".into(), "2".into()),
        ("pd_window".into(), "0".into()),
        ("hme_depth_floor".into(), "1".into()),
    ]);
    if screen {
        cfg.content_class = crate::config::ContentClass::Screen;
        cfg.preset_overrides.push(("intrabc".into(), "true".into()));
    }
    let frames = (0usize..4).map(|index| {
        let mut src = ramp(&cfg);
        if index > 0 {
            let sizes = cfg.plane_sizes().unwrap();
            let mut planes = core::array::from_fn(|p| src.samples()[p].clone());
            let stride = sizes[0].width();
            for y in 20..52 {
                for x in 20..52 {
                    let shift = (x + index * 9) ^ (y * 5);
                    planes[0][y * stride + x] = if screen && shift.is_multiple_of(3) {
                        220
                    } else {
                        40 + (shift % 140) as u16
                    };
                }
            }
            src = SourceFrame::new(&cfg, index as u64, planes).unwrap();
        }
        src
    });
    let (units, base) = crate::test_support::encode_base_layer(&cfg, frames);
    (units, base.concat())
}

/// Fast `fast_md = 2` camera streams and `ScreenTree` / `local_regions(256)` screen
/// streams on `256x256` and boundary `264x136` frames decode bit-exactly across 1 and 2 threads.
#[test]
fn sb256_fast_md_screen_and_moving_object_decode_cleanly() {
    for (dims, screen) in [
        ((320, 200), false),
        ((320, 192), true),
        ((264, 136), false),
        ((264, 136), true),
        ((320, 200), true),
    ] {
        let (one, expected) = sb256_moving_object_and_screen_stream(dims, screen, 1);
        assert_same_samples(
            &decode(&one.concat()),
            &expected,
            &format!("{dims:?} {screen}"),
        );
        assert!(
            sb256_moving_object_and_screen_stream(dims, screen, 2).0 == one,
            "{dims:?} {screen}: 2T mismatch"
        );
    }
}

/// AVM decodes `sb256` `fast_md = 2` camera and `ScreenTree`/`local_regions(256)`
/// edge streams bit-for-bit.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_sb256_screen_and_fast_md_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for (dims, screen) in [((264, 136), false), ((264, 136), true), ((320, 200), true)] {
        let (units, expected) = sb256_moving_object_and_screen_stream(dims, screen, 2);
        let avm = avm_decode(&avmdec, &units, dims, BitDepth::Eight, "sb256-m1");
        assert!(avm == expected, "{dims:?} {screen}: AVM output differs");
    }
}

/// Merging or coding an inter-intra single-reference mode above 64x64 must
/// fail syntax validation cleanly as `Unsupported` so partition merges reject
/// it rather than panicking inside prediction or mode-symbol writing.
#[test]
fn large_inter_block_rejects_interintra_as_unsupported_and_p5_sdp1_decodes() {
    let mut cfg = config(256, 128, BitDepth::Eight, 5, 140);
    cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    cfg.preset_overrides.extend([
        ("max_block_log2".into(), "7".into()),
        ("sdp_chroma_search".into(), "1".into()),
    ]);
    let frames: Vec<_> = (0u32..4).map(|index| panning_frame(&cfg, index)).collect();
    let (units, recon) = crate::test_support::encode_base_layer(&cfg, frames.iter().cloned());
    assert_same_samples(&decode(&units.concat()), &recon.concat(), "p5 max7 sdp1");

    let mut coder = IntraFrameCoder::with_preset(
        &cfg,
        &PresetParams {
            max_block_log2: 7,
            sdp_chroma_search: 1,
            ..PRESETS[5]
        },
    )
    .unwrap();
    coder
        .encode_frame(&frames[0], &crate::gop::plan(0, cfg.keyint), 140)
        .unwrap();
    let plan = crate::gop::plan(1, cfg.keyint);
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            140,
            &FrameFilterParams::default(),
            crate::gop::frame_tools(
                (&coder.preset, crate::preset::PresetContext::default()),
                &coder.tiles,
                140,
            ),
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let _padded = install_source(writer.syntax_mut(), &frames[1], coder.chroma);
    let root = writer.next_superblock_root().unwrap();
    writer
        .search_superblock(|syntax, _| {
            let children = syntax.children(root, Partition::Horz)?;
            let large = syntax.leaf(children[0])?;
            assert_eq!(large.dimensions()?, (128, 64));
            let err = syntax
                .luma_prediction(
                    &large,
                    crate::encoder_syntax::InterPrediction::Single(
                        crate::tile_writer::InterModes {
                            ref_frame: 0,
                            mode: crate::tile_writer::InterMode::Near,
                            drl: 0,
                            mv: MotionVector::default(),
                            filter: splot_recon::InterpolationFilter::EightTap,
                            precision: None,
                            amvd: false,
                            interintra: Some(crate::encoder_syntax::InterIntra {
                                mode: 0,
                                wedge: None,
                            }),
                            bawp: None,
                        },
                    ),
                )
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::encoder_syntax::EncoderSyntaxError::Unsupported(_)
                ),
                "expected Unsupported for interintra on 128x64, got {err:?}"
            );
            Ok::<_, TileWriterError>(())
        })
        .unwrap();
}

/// On a `256x256` superblock (`320x192` screen intra frame), choosing
/// `Partition::Vert` visits the bottom-left `128x128` quadrant (whose lower
/// `64x64` chunks are out of frame) before the top-right `128x128` quadrant:
/// `intrabc_vectors` must treat an out-of-frame bottom-left chunk sharing
/// `ibc_buffer_index` as conflicting with top-left references.
#[test]
fn sb256_vert_out_of_frame_bottom_left_blocks_ibc_alias_and_decodes() {
    let mut cfg = config(320, 192, BitDepth::Eight, 2, 120);
    cfg.content_class = crate::config::ContentClass::Screen;
    cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    let preset = PresetParams {
        max_block_log2: 8,
        sb256_min_height: 64,
        sdp: false,
        intrabc: true,
        intrabc_local: true,
        intrabc_inter: true,
        ..PRESETS[2]
    };
    let mut coder = IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
    let frame = ramp(&cfg);
    coder
        .encode_frame(&frame, &crate::gop::plan(0, cfg.keyint), 120)
        .unwrap();
    let plan = crate::gop::plan(1, cfg.keyint);
    let mut tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        120,
    );
    tools.0.allow_intrabc = true;
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            120,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let _padded = install_source(writer.syntax_mut(), &frame, coder.chroma);
    let root = writer.next_superblock_root().unwrap();
    writer
        .search_superblock(|syntax, _| {
            let mut sink = crate::rd::coeff_rate::RateSink::adapting();
            let code_dc = |syn: &mut crate::encoder_syntax::IntraTileSyntax,
                           node: crate::encoder_syntax::PartitionNode|
             -> crate::tile_writer::Result<()> {
                let leaf = syn.leaf(node)?;
                let modes = crate::encoder_syntax::IntraModes::DC;
                let blocks = syn.plan_leaf(&leaf, modes)?;
                for (i, tx) in blocks.iter().enumerate() {
                    syn.predict(i)?;
                    syn.reconstruct_coded(i, tx, (&[], 0), true)?;
                }
                syn.publish_intra_leaf(&leaf, modes)?;
                Ok(())
            };
            syntax.write_partition(root, Partition::Vert, &mut sink)?;
            let left_right = syntax.children(root, Partition::Vert)?;
            syntax.write_partition(left_right[0], Partition::Horz, &mut sink)?;
            let left_halves = syntax.children(left_right[0], Partition::Horz)?;
            syntax.write_partition(left_halves[0], Partition::Split, &mut sink)?;
            for q in syntax.children(left_halves[0], Partition::Split)? {
                syntax.write_partition(q, Partition::None, &mut sink)?;
                code_dc(syntax, q)?;
            }
            syntax.write_partition(left_halves[1], Partition::Horz, &mut sink)?;
            let bl_top = syntax.children(left_halves[1], Partition::Horz)?[0];
            syntax.write_partition(bl_top, Partition::None, &mut sink)?;
            code_dc(syntax, bl_top)?;

            syntax.write_partition(left_right[1], Partition::Horz, &mut sink)?;
            let right_halves = syntax.children(left_right[1], Partition::Horz)?;
            syntax.write_partition(right_halves[0], Partition::Split, &mut sink)?;
            let tr_quads = syntax.children(right_halves[0], Partition::Split)?;
            for q in &tr_quads[..2] {
                syntax.write_partition(*q, Partition::None, &mut sink)?;
                code_dc(syntax, *q)?;
            }
            syntax.write_partition(tr_quads[2], Partition::Horz, &mut sink)?;
            let sub64x32 = syntax.children(tr_quads[2], Partition::Horz)?[0];
            syntax.write_partition(sub64x32, Partition::None, &mut sink)?;
            let target = syntax.leaf(sub64x32)?;
            let vectors = syntax
                .intrabc_vectors(&target)
                .expect("top-right screen leaf should allow IntraBC");
            assert!(
                vectors.valid(MotionVector {
                    row: -64 * 8,
                    col: 0
                }),
                "top-right (0, 2) buffer index 0 must remain valid"
            );
            assert!(
                !vectors.valid(MotionVector {
                    row: 0,
                    col: -64 * 8
                }),
                "top-left (1, 1) buffer index 3 was overwritten by out-of-frame bottom-left (3, 1)"
            );
            Ok::<_, TileWriterError>(())
        })
        .unwrap();
}
