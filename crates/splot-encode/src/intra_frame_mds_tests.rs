// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Staged mode decision: MDS0 class budgets and the inter-frame intra
//! shortlist.

use super::*;
use crate::mode_decision::{
    CHAINED_REFERENCES, HME_REF_PRUNED, INTRA_SKIPPED, MDS0_PRUNED, MDS1_PRUNED, NEWMV_PRUNED,
    PD0_PASSES, SKIP_EARLY_BREAKOUTS,
};
use crate::preset::{FrameKind, Levels, PresetContext, PresetParams};
use crate::rd::partition::{BREAKOUTS, DEPTH_FLOORS};

/// Preset 6 searched in one pass, with MDS0 `budgets` and an inter-frame
/// intra shortlist of `intra`.
fn staged(budgets: [u8; 3], intra: u8) -> &'static PresetParams {
    let p6 = crate::test_support::tool_row(6);
    let key = p6.intra_modes.at(PresetContext::default());
    Box::leak(Box::new(PresetParams {
        mds0_budgets: Levels::all(budgets),
        intra_modes: Levels::by_frame([key, intra, intra, intra]),
        pd_window: Levels::all(u8::MAX),
        ..*p6
    }))
}

/// A noisy two-tile 10-bit mini-GOP stream at `qp` with `preset` on
/// `threads` threads: the units, the recon, the headers, and the candidates
/// MDS0 dropped (counted on one thread).
fn staged_stream(
    preset: &'static PresetParams,
    qp: u16,
    threads: usize,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, usize) {
    let mut config = config(136, 72, BitDepth::Ten, 6, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    MDS0_PRUNED.set(0);
    let (units, expected, cores, _) = super::carry::planned_stream_frames(
        &config,
        coder,
        super::compound::noisy_panning_frame,
        qp,
        9,
    );
    (units, expected, cores, MDS0_PRUNED.get())
}

/// Tight MDS0 budgets drop inter candidates in frames that later frames
/// reference, with deblocking and CDEF on; the stream decodes to the encoder
/// recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn staged_streams_decode_on_any_thread_count() {
    let preset = staged([1, 1, 1], 1);
    let (one, expected, cores, pruned) = staged_stream(preset, 200, 1);
    assert!(pruned > 0, "MDS0 dropped no candidate");
    assert!(cores.len() > 2 && cores.iter().any(|core| core.inter.is_some()));
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert!(
        cores
            .iter()
            .any(|core| core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable))
    );
    assert_same_samples(&decode(&one), &expected, "staged mode decision");
    each_case([2], |threads| {
        assert!(
            staged_stream(preset, 200, threads).0 == one,
            "{threads} threads"
        );
    });
}

/// The length and FNV-1a hash of the p5 stream of [`staged_stream`] at qp
/// 200, recorded from main e20662669 before the staged mode decision and
/// again for the long-side-first partition order alone and for the snapshot
/// of the chroma reference block samples, for the Wiener-NS normal
/// equations on the § 7.20.2 stripe sources, for the quadrants that both
/// binary partition paths share, for the reuse of luma transform types, for
/// the wedge ranking by cell sums, for the TCQ multiplier and for
/// `explicit_ref_frame_map`.
const P5_GOLDEN: (usize, u64) = (2498, 0x6980_4a44_d2a0_fce7);

/// The p5 row, whose MDS0 budgets are open and whose inter-frame intra
/// shortlist is `intra_modes`, codes the stream of the unstaged search
/// without the reference intra skip and the `NONE` breakout.
#[test]
fn open_budgets_code_the_unstaged_stream() {
    let p5: &'static PresetParams = Box::leak(Box::new(PresetParams {
        ref_intra_margin: u8::MAX,
        none_breakout: Levels::all(0),
        tcq_type_trellis: false,
        cctx: false,
        short_refresh: false,
        fast_filter_search: Levels::all(0),
        max_block_log2: 7,
        reference_layers: u8::MAX,
        ..*crate::test_support::tool_row(5)
    }));
    assert_eq!(p5.mds0_budgets, Levels::all([u8::MAX; 3]));
    let inter = PresetContext {
        frame: FrameKind::Leaf,
        ..PresetContext::default()
    };
    assert_eq!(
        p5.intra_modes.at(inter),
        p5.intra_modes.at(PresetContext::default())
    );
    let (units, _, _, pruned) = staged_stream(p5, 200, 1);
    assert_eq!(pruned, 0);
    assert_eq!((units.len(), fnv(&units)), P5_GOLDEN);
}

/// Open MDS0 limits drop no candidate, and tight limits code another
/// stream.
#[test]
fn open_limits_drop_no_candidate() {
    let (units, _, _, pruned) = staged_stream(staged([u8::MAX; 3], 6), 200, 1);
    assert_eq!(pruned, 0);
    assert_ne!(staged_stream(staged([1, 1, 1], 1), 200, 1).0, units);
}

/// Preset 6 with two full trials per choice.
fn full_staged() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        full_trials: Levels::all(2),
        ..*crate::test_support::tool_row(6)
    }))
}

/// MDS1 gives only the two cheapest candidates of a choice by a `DCT_DCT`
/// deadzone trial the full trial, in frames that later frames reference,
/// with deblocking and CDEF on; the stream decodes to the encoder recon and
/// codes the same bytes on 1, 2 and 8 threads.
#[test]
fn mds1_streams_decode_on_any_thread_count() {
    MDS1_PRUNED.set(0);
    let (one, expected, cores, _) = staged_stream(full_staged(), 200, 1);
    assert!(MDS1_PRUNED.get() > 0, "MDS1 dropped no candidate");
    assert!(cores.len() > 2 && cores.iter().any(|core| core.inter.is_some()));
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert!(
        cores
            .iter()
            .any(|core| core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable))
    );
    assert_same_samples(&decode(&one), &expected, "MDS1");
    each_case([2], |threads| {
        assert!(
            staged_stream(full_staged(), 200, threads).0 == one,
            "{threads} threads"
        );
    });
}

/// The length and FNV-1a hash of the [`staged_stream`] at qp 200 of preset
/// 6 with every candidate on a full trial, recorded from main 36451046e with
/// `full_trials: true` and again for the long-side-first partition order
/// alone, for the Wiener-NS normal equations on the § 7.20.2 stripe sources,
/// for the quadrants that both binary partition paths share, for the reuse
/// of luma transform types, for the wedge ranking by cell sums, for the TCQ
/// multiplier and for `explicit_ref_frame_map`.
const FULL_GOLDEN: (usize, u64) = (2544, 0xbfbb_9e8b_630f_e034);

/// `full_trials` 255 gives every candidate a full trial: without the `NONE`
/// breakout it codes the stream of the old `full_trials: true`, and MDS1
/// drops nothing.
#[test]
fn full_trials_255_code_the_old_full_trial_stream() {
    let preset = Box::leak(Box::new(PresetParams {
        full_trials: Levels::all(u8::MAX),
        pd_window: Levels::all(u8::MAX),
        ref_intra_margin: u8::MAX,
        none_breakout: Levels::all(0),
        leaf_reuse: Levels::all(0),
        min_block_log2: Levels::all(3),
        mds0_budgets: Levels::all([4, 2, 2]),
        motion_range: Levels::all(48),
        intra_modes: Levels::by_frame([6, 3, 3, 3]),
        tcq_type_trellis: false,
        tx_type_depth: Levels::all(1),
        tx_type_model_keep: Levels::all(0),
        cctx: false,
        short_refresh: false,
        ..*crate::test_support::tool_row(6)
    }));
    MDS1_PRUNED.set(0);
    let (units, ..) = staged_stream(preset, 200, 1);
    assert_eq!(MDS1_PRUNED.get(), 0);
    assert_eq!((units.len(), fnv(&units)), FULL_GOLDEN);
}

/// FNV-1a over `bytes`.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A noisy two-tile 10-bit stream of 9 frames at preset 6 through the
/// encoder, whose lookahead gives the open-loop motion, on `threads`
/// threads: the units, the recon and the first-pass superblocks (counted on
/// one thread).
fn two_pass_stream(preset: u8, threads: usize) -> (Vec<u8>, Vec<u8>, usize, usize) {
    let mut config = config(136, 72, BitDepth::Ten, preset, 200);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    PD0_PASSES.set(0);
    BREAKOUTS.set(0);
    let frames = (0..9).map(|index| super::compound::noisy_panning_frame(&config, index));
    let (units, recon) = super::encode_frames(&config, frames);
    (units.concat(), recon, PD0_PASSES.get(), BREAKOUTS.get())
}

/// The two-pass partition decision of preset 6 takes first-pass levels from
/// the lookahead motion in inter-frame superblocks, and its `NONE` breakout
/// ends nodes; the stream decodes to the encoder recon and codes the same
/// bytes on 1, 2 and 8 threads.
#[test]
fn two_pass_streams_decode_on_any_thread_count() {
    assert!(
        crate::test_support::tool_row(6)
            .pd_window
            .values()
            .iter()
            .all(|&w| w != u8::MAX)
    );
    let (one, expected, passes, breakouts) = two_pass_stream(6, 1);
    assert!(passes > 0, "no first pass ran");
    assert!(breakouts > 0, "no NONE breakout ended a node");
    assert_same_samples(&decode(&one), &expected, "two-pass partition");
    each_case([2], |threads| {
        assert!(two_pass_stream(6, threads).0 == one, "{threads} threads");
    });
}

/// AVM decodes the two-pass stream, whose first pass ran, like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_two_pass_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, _, passes, _) = two_pass_stream(6, 1);
    assert!(passes > 0);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 72),
        BitDepth::Ten,
        "two-pass",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// AVM decodes the staged stream like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_staged_streams_like_splot() {
    let avmdec = required_avm_decoder();
    MDS1_PRUNED.set(0);
    let (units, _, _, pruned) = staged_stream(
        Box::leak(Box::new(PresetParams {
            mds0_budgets: Levels::all([1, 1, 1]),
            ..*full_staged()
        })),
        200,
        1,
    );
    assert!(pruned > 0 && MDS1_PRUNED.get() > 0);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 72),
        BitDepth::Ten,
        "staged",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// Preset 6 searched in one pass with the reference-statistics intra skip
/// at a margin of one cell.
fn reference_intra() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        ref_intra_margin: 1,
        pd_window: Levels::all(u8::MAX),
        tx_type_depth: Levels::all(1),
        tx_type_model_keep: Levels::all(0),
        ..*crate::test_support::tool_row(6)
    }))
}

/// Inter leaves away from the intra leaves of their primary reference skip
/// the intra search, in frames that later frames reference, with deblocking
/// and CDEF on; the statistics come from the coded trees, so the stream
/// decodes to the encoder recon and codes the same bytes on 1, 2 and 8
/// threads. Frames read references that themselves skipped; with the skip
/// off no leaf skips and the stream differs. A search with an intra gate
/// skips no leaf.
#[test]
fn reference_intra_skip_streams_decode_on_any_thread_count() {
    INTRA_SKIPPED.set(0);
    CHAINED_REFERENCES.set(0);
    let (one, expected, cores, _) = staged_stream(reference_intra(), 230, 1);
    assert!(INTRA_SKIPPED.get() > 0, "no leaf skipped the intra search");
    assert!(
        CHAINED_REFERENCES.get() > 0,
        "no frame read a reference that skipped"
    );
    assert!(cores.len() > 2 && cores.iter().any(|core| core.inter.is_some()));
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert!(
        cores
            .iter()
            .any(|core| core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable))
    );
    assert_same_samples(&decode(&one), &expected, "reference intra skip");
    each_case([2], |threads| {
        assert!(
            staged_stream(reference_intra(), 230, threads).0 == one,
            "{threads} threads"
        );
    });
    INTRA_SKIPPED.set(0);
    let off = Box::leak(Box::new(PresetParams {
        ref_intra_margin: u8::MAX,
        ..*reference_intra()
    }));
    let (unskipped, ..) = staged_stream(off, 230, 1);
    assert_eq!(INTRA_SKIPPED.get(), 0);
    assert!(unskipped != one, "the skip coded the same stream");
    let gated = Box::leak(Box::new(PresetParams {
        intra_gate: Levels::all(0),
        ..*reference_intra()
    }));
    staged_stream(gated, 230, 1);
    assert_eq!(INTRA_SKIPPED.get(), 0, "a gated search skipped a leaf");
}

/// AVM decodes the stream with the reference-statistics intra skip like
/// splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_reference_intra_skip_streams_like_splot() {
    let avmdec = required_avm_decoder();
    INTRA_SKIPPED.set(0);
    let (units, ..) = staged_stream(reference_intra(), 230, 1);
    assert!(INTRA_SKIPPED.get() > 0);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 72),
        BitDepth::Ten,
        "reference-intra",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// The breakout reads the coefficient flag of the leaf coded last: a flat
/// 8x16 leaf codes none, the noisy leaf after it codes some, and the flat
/// leaf coded again from the saved state codes none again.
#[test]
fn leaf_coded_follows_the_last_coded_leaf() {
    use crate::rd::partition::PartitionSearch;
    use crate::tile_writer::{LeafChoice, Partition};
    let config = config(64, 64, BitDepth::Eight, 3, 90);
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (width, height) = (size.width(), size.height());
        (0..width * height)
            .map(|at| {
                let (x, y) = (at % width, at / width);
                let noisy = plane == 0 && y < 8 && (8..16).contains(&x);
                if noisy {
                    ((x * 37 + y * 101) % 200 + 20) as u16
                } else {
                    128
                }
            })
            .collect()
    });
    let source = SourceFrame::new(&config, 0, planes).unwrap();
    let frame = IntraFrameCoder::new(&config).unwrap();
    let tx = tx_choice::key_frame_tx_params(&frame.preset, crate::preset::PresetContext::default());
    let header = FrameFilterParams::default();
    let core = build_key_frame_header(&frame.sequence, 90, 0, &header, tx, &FrameTiles::default())
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&frame.sequence, &core, &refs_for(&frame.sequence), 0).unwrap();
    let padded = install_source(writer.syntax_mut(), &source, frame.chroma);
    let lambda = Lambda::from_qindex(90, config.bit_depth).unwrap();
    let mut coder = SourceResidualCoder::new(
        padded.subsampling(),
        90,
        config.bit_depth,
        &frame.preset,
        lambda,
    );
    let flags = writer
        .search_superblock(|syntax, root| {
            let mut trial = TrialCoder::new(syntax, &mut coder, &frame.preset, lambda, None);
            let mut node = trial.sdp_roots(root).map_or(root, |(luma, _)| luma);
            while trial.block_log2(node)? != (4, 4) {
                let (w, h) = trial.block_log2(node)?;
                let kind = if w > h {
                    Partition::Vert
                } else {
                    Partition::Horz
                };
                let kind = [Partition::Split, kind]
                    .into_iter()
                    .find(|p| {
                        trial
                            .partitions(node)
                            .is_ok_and(|all| all.iter().any(|(q, _)| q == p))
                    })
                    .unwrap();
                node = trial.children(node, kind)?[0];
            }
            let quarters = trial.children(node, Partition::Vert)?;
            let start = trial.save(node, None)?;
            let mut flags = Vec::new();
            for leaf in [quarters[0], quarters[1]] {
                trial.code_leaf(leaf, LeafChoice::DC)?;
                flags.push(trial.leaf_coded());
            }
            trial.restore(&start)?;
            trial.code_leaf(quarters[0], LeafChoice::DC)?;
            flags.push(trial.leaf_coded());
            Ok(flags)
        })
        .unwrap();
    assert_eq!(flags, [false, true, false]);
}

/// Some frame of `cores` codes each of deblocking, CDEF, LR, CCSO and GDF.
fn assert_every_loop_filter(cores: &[FrameHeaderCore]) {
    let mut filters = [false; 5];
    for core in cores {
        let used = [
            core.deblocking_filter_params
                .is_some_and(|df| df.apply_deblocking_filter.contains(&true)),
            core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable),
            core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr),
            core.ccso_params
                .as_ref()
                .is_some_and(|ccso| ccso.ccso_frame_flag == Some(true)),
            core.gdf_params.is_some_and(|gdf| gdf.gdf_frame_enable),
        ];
        filters = core::array::from_fn(|i| filters[i] || used[i]);
    }
    assert_eq!(filters, [true; 5], "deblock, CDEF, LR, CCSO, GDF");
}

/// Preset 10 with `NEWMV` reference pruning at `margin` in every frame and
/// the light leaf decision off.
fn newmv_pruned(margin: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        newmv_ref_margin: Levels::all(margin),
        light_leaf: Levels::all(u8::MAX),
        short_refresh: false,
        ..*crate::test_support::tool_row(10)
    }))
}

/// The length and FNV-1a hash of the p10 stream of [`staged_stream`] at qp
/// 160, recorded from main ac27288bb before `NEWMV` reference pruning and again
/// for the TCQ multiplier, for the filters and vectors of the single pass, for
/// `explicit_ref_frame_map` and for `cdf_avg_across_tiles`.
const P10_GOLDEN: (usize, u64) = (13790, 0xbf03_0d1b_f253_e14c);

/// `NEWMV` reference pruning skips searches in frames that later frames
/// reference, under deblocking, CDEF, LR, CCSO and GDF; the stream decodes to
/// the encoder recon and codes the same bytes on 1, 2 and 8 threads. A
/// margin of 255 codes the stream of main before the pruning.
#[test]
fn newmv_pruned_streams_decode_on_any_thread_count() {
    let preset = newmv_pruned(0);
    NEWMV_PRUNED.set(0);
    let (one, expected, cores, _) = staged_stream(preset, 160, 1);
    assert!(NEWMV_PRUNED.get() > 0, "no reference skipped NEWMV");
    assert_every_loop_filter(&cores);
    assert_same_samples(&decode(&one), &expected, "NEWMV reference pruning");
    {
        let threads = 2;
        assert!(
            staged_stream(preset, 160, threads).0 == one,
            "{threads} threads"
        );
    }
    let off = staged_stream(newmv_pruned(u8::MAX), 160, 1).0;
    assert_ne!(off, one, "the pruning changes no byte");
    assert_eq!((off.len(), fnv(&off)), P10_GOLDEN);
}

/// Preset 10 with the light leaf decision at `margin` in every frame.
fn light_leaf(margin: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        light_leaf: Levels::all(margin),
        short_refresh: false,
        ..*crate::test_support::tool_row(10)
    }))
}

/// The length and FNV-1a hash of the p10 stream of [`staged_stream`] at qp
/// 160, recorded from main 4ebedb463 before the light leaf decision and again
/// for the TCQ multiplier, for the filters and vectors of the single pass, for
/// `explicit_ref_frame_map` and for `cdf_avg_across_tiles`.
const P10_LEAF_GOLDEN: (usize, u64) = (13878, 0x21de_6fa3_363b_ceb5);

/// The light leaf decision drops more MDS0 candidates in frames that later
/// frames reference, under deblocking, CDEF, LR, CCSO and GDF; the stream
/// decodes to the encoder recon and codes the same bytes on 1, 2 and 8
/// threads. A margin of 255 codes the stream of main before it.
#[test]
fn light_leaf_streams_decode_on_any_thread_count() {
    let (one, expected, cores, pruned) = staged_stream(light_leaf(0), 160, 1);
    let (off, _, _, open) = staged_stream(light_leaf(u8::MAX), 160, 1);
    assert!(
        pruned > open,
        "the light leaf decision dropped no candidate"
    );
    assert_every_loop_filter(&cores);
    assert_same_samples(&decode(&one), &expected, "light leaf decision");
    {
        let threads = 2;
        assert!(
            staged_stream(light_leaf(0), 160, threads).0 == one,
            "{threads} threads"
        );
    }
    assert_ne!(off, one, "the light leaf decision changes no byte");
    assert_eq!((off.len(), fnv(&off)), P10_LEAF_GOLDEN);
}

/// Preset 10 with coarse open-loop/pyramid reference pruning at `margin`
/// and `NEWMV` / light-leaf pruning disabled so every active reference enters.
fn hme_ref_pruned(margin: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        hme_ref_prune: margin,
        newmv_ref_margin: Levels::all(u8::MAX),
        light_leaf: Levels::all(u8::MAX),
        short_refresh: false,
        ..*crate::test_support::tool_row(10)
    }))
}

/// Coarse open-loop/pyramid reference pruning skips weak references in frames
/// that later frames reference, under deblocking, CDEF, LR, CCSO and GDF; the
/// stream decodes to the encoder recon and codes the same bytes on 1, 2 and 8
/// threads, while `hme_ref_prune = 0` matches the unpruned baseline byte for
/// byte. Also verifies 8-bit 4:4:4 through the full lookahead encoder.
#[test]
fn hme_ref_prune_streams_decode_on_any_thread_count() {
    let preset = hme_ref_pruned(4);
    HME_REF_PRUNED.set(0);
    let (one, expected, cores, _) = staged_stream(preset, 160, 1);
    assert!(HME_REF_PRUNED.get() > 0, "no reference pruned by HME mask");
    assert_every_loop_filter(&cores);
    assert_same_samples(&decode(&one), &expected, "HME reference pruning");
    for threads in [2, 8] {
        assert!(
            staged_stream(preset, 160, threads).0 == one,
            "{threads} threads"
        );
    }
    let off = staged_stream(hme_ref_pruned(0), 160, 1).0;
    assert_ne!(off, one, "HME reference pruning changes no byte");
    assert_eq!((off.len(), fnv(&off)), P10_GOLDEN);

    let encode_444 = |threads: usize, prune: &str| {
        let mut cfg = config(136, 72, BitDepth::Eight, 10, 160);
        cfg.chroma = PixelFormat::Yuv444;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides
            .extend([("hme_ref_prune".to_owned(), prune.to_owned())]);
        let frames = (0..9).map(|pts| super::compound::noisy_panning_frame(&cfg, pts));
        encode_frames(&cfg, frames)
    };
    HME_REF_PRUNED.set(0);
    let (units_1, recon_444) = encode_444(1, "4");
    assert!(
        HME_REF_PRUNED.get() > 0,
        "lookahead 4:4:4 stream pruned no reference"
    );
    assert_same_samples(&decode(&units_1.concat()), &recon_444, "HME prune 4:4:4");
    for threads in [2, 8] {
        assert!(encode_444(threads, "4").0 == units_1, "4:4:4 {threads}T");
    }
}

/// AVM decodes the `hme_ref_prune` stream to the encoder reconstruction.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_hme_ref_prune_like_splot() {
    let avmdec = required_avm_decoder();
    let mut cfg = config(136, 72, BitDepth::Ten, 10, 160);
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    cfg.threads = splot_parallel::ThreadCount::from(2);
    cfg.preset_overrides
        .extend([("hme_ref_prune".to_owned(), "4".to_owned())]);
    let frames = (0..9).map(|pts| super::compound::noisy_panning_frame(&cfg, pts));
    let (units, expected) = encode_frames(&cfg, frames);
    let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Ten, "hme_ref_prune");
    assert!(avm == expected, "AVM output differs");
}

/// Early inter-skip breakout triggers on static inter frames (skipping MDS0),
/// does not falsely fire on high-residual frames, and keeps decoder recon
/// parity while `level = 0` matches baseline byte for byte.
#[test]
fn skip_early_breakout_triggers_on_static_and_skips_high_residual() {
    let run = |static_frames: bool, qp: u16, level: &str| {
        let mut cfg = config(96, 64, BitDepth::Eight, 6, qp);
        cfg.threads = splot_parallel::ThreadCount::from(1);
        cfg.preset_overrides
            .extend([("skip_early_breakout".to_owned(), level.to_owned())]);
        let frames = (0..4usize).map(|pts| {
            let phase = if static_frames { 0 } else { pts };
            let y: Vec<u16> = (0..96 * 64)
                .map(|i| {
                    let (x, y) = (i % 96, i / 96);
                    if static_frames {
                        (64 + (x / 2 + y / 2)) as u16
                    } else {
                        let mix = (x * (17 + phase * 19) + y * (31 + phase * 23) + phase * 67)
                            ^ (x * 7 + y * 5 + phase * 41);
                        (mix % 200 + 28) as u16
                    }
                })
                .collect();
            let u = vec![(96 + phase * 25) as u16; 48 * 32];
            let v = vec![(176 - phase * 25) as u16; 48 * 32];
            SourceFrame::new(&cfg, pts as u64, [y, u, v]).unwrap()
        });
        SKIP_EARLY_BREAKOUTS.set(0);
        MDS0_PRUNED.set(0);
        let (units, recon) = encode_frames(&cfg, frames);
        (
            units.concat(),
            recon,
            SKIP_EARLY_BREAKOUTS.get(),
            MDS0_PRUNED.get(),
        )
    };

    let (base_static, _, base_hits, base_mds0) = run(true, 128, "0");
    assert_eq!(base_hits, 0);
    let (fast_static, recon_static, fast_hits, fast_mds0) = run(true, 128, "4");
    assert!(
        fast_hits > 0,
        "early skip breakout did not trigger on static frames"
    );
    assert!(
        fast_mds0 < base_mds0,
        "early skip breakout did not save MDS0 work: {fast_mds0} vs {base_mds0}"
    );
    assert_same_samples(&decode(&fast_static), &recon_static, "static early skip");
    assert_eq!(run(true, 128, "0").0, base_static);

    let (base_moving, _, _, _) = run(false, 40, "0");
    let (fast_moving, recon_moving, moving_hits, _) = run(false, 40, "4");
    assert_eq!(
        moving_hits, 0,
        "early skip breakout fired on high-residual frames"
    );
    assert_eq!(fast_moving, base_moving);
    assert_same_samples(&decode(&fast_moving), &recon_moving, "moving no breakout");
}

/// A mixed frame whose top-left 32x32 patch is a static smooth gradient and
/// whose remainder is [`super::compound::noisy_panning_frame`], exercising
/// both early skip breakout and full motion/loop-filter coding in one stream.
fn mixed_static_and_panning_frame(config: &Config, index: u32) -> SourceFrame {
    let base = super::compound::noisy_panning_frame(config, index);
    let [mut y, mut u, mut v] = base.samples();
    let shift = u32::from(config.bit_depth.bits()) - 8;
    let w = config.width as usize;
    for row in 0..32 {
        for col in 0..32 {
            y[row * w + col] = ((64 + (col + row) / 2) as u16) << shift;
        }
    }
    let sx = usize::from(config.chroma.subsampling_x());
    let sy = usize::from(config.chroma.subsampling_y());
    let cw = w >> sx;
    for row in 0..(32 >> sy) {
        for col in 0..(32 >> sx) {
            u[row * cw + col] = 112u16 << shift;
            v[row * cw + col] = 144u16 << shift;
        }
    }
    SourceFrame::new(config, u64::from(index), [y, u, v]).unwrap()
}

/// Early inter-skip breakout decodes identically to encoder reconstruction on
/// 10-bit 4:2:0 (with every loop filter enabled) and 8-bit 4:4:4 multi-tile
/// mini-GOP streams across 1, 2 and 8 threads, while `level = 0` matches the
/// golden baseline byte for byte.
#[test]
fn skip_early_breakout_streams_decode_on_any_thread_count() {
    let make_preset = |level: u8| -> &'static PresetParams {
        Box::leak(Box::new(PresetParams {
            skip_early_breakout: Levels::all(level),
            light_leaf: Levels::all(u8::MAX),
            short_refresh: false,
            ..*crate::test_support::tool_row(10)
        }))
    };
    let encode_mixed = |preset: &'static PresetParams, threads: usize| {
        let mut cfg = config(136, 72, BitDepth::Ten, 6, 160);
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        super::carry::planned_stream_frames(&cfg, coder, mixed_static_and_panning_frame, 160, 9)
    };
    let preset = make_preset(8);
    SKIP_EARLY_BREAKOUTS.set(0);
    let (one, expected, cores, _) = encode_mixed(preset, 1);
    assert!(
        SKIP_EARLY_BREAKOUTS.get() > 0,
        "early skip breakout did not trigger on 10-bit stream"
    );
    assert_every_loop_filter(&cores);
    assert_same_samples(&decode(&one), &expected, "early skip 10-bit");
    for threads in [2, 8] {
        assert!(encode_mixed(preset, threads).0 == one, "{threads}T");
    }
    let off = staged_stream(make_preset(0), 160, 1).0;
    assert_eq!((off.len(), fnv(&off)), P10_LEAF_GOLDEN);

    let encode_444 = |threads: usize| {
        let mut cfg = config(136, 72, BitDepth::Eight, 6, 160);
        cfg.chroma = PixelFormat::Yuv444;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides
            .extend([("skip_early_breakout".to_owned(), "8".to_owned())]);
        let frames = (0..9).map(|pts| mixed_static_and_panning_frame(&cfg, pts));
        encode_frames(&cfg, frames)
    };
    SKIP_EARLY_BREAKOUTS.set(0);
    let (units_444, recon_444) = encode_444(1);
    assert!(
        SKIP_EARLY_BREAKOUTS.get() > 0,
        "early skip breakout did not trigger on 8-bit 4:4:4 stream"
    );
    assert_same_samples(&decode(&units_444.concat()), &recon_444, "early skip 4:4:4");
    for threads in [2, 8] {
        assert!(encode_444(threads).0 == units_444, "4:4:4 {threads}T");
    }
}

fn assert_avm_mds_override(field: &str, value: &str, source: fn(&Config, usize) -> SourceFrame) {
    let avmdec = required_avm_decoder();
    let mut cfg = config(136, 72, BitDepth::Ten, 6, 160);
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    cfg.threads = splot_parallel::ThreadCount::from(2);
    cfg.preset_overrides
        .extend([(field.to_owned(), value.to_owned())]);
    let frames = (0..9).map(|pts| source(&cfg, pts));
    let (units, expected) = encode_frames(&cfg, frames);
    let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Ten, field);
    assert!(avm == expected, "AVM output differs");
}

/// AVM decodes the `skip_early_breakout` stream to the encoder reconstruction.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_skip_early_breakout_like_splot() {
    assert_avm_mds_override("skip_early_breakout", "8", |cfg, pts| {
        mixed_static_and_panning_frame(cfg, pts as u32)
    });
}

/// A frame with a static background on the right half and a moving textured
/// square on the left half so open-loop depth floor fires on static regions
/// while keeping moving regions unfloored.
fn half_static_frame(cfg: &Config, pts: usize) -> SourceFrame {
    let shift = cfg.bit_depth.bits() - 8;
    let sizes = cfg.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        let sx = if plane == 0 {
            1
        } else {
            1usize << usize::from(cfg.chroma.subsampling_x())
        };
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let luma_x = x * sx;
                let base = if luma_x < 64 {
                    let dx = (x + pts * 3) % w;
                    let dy = (y + pts * 2) % h;
                    ((dx * 37 + dy * 71) % 160 + 40) as u16
                } else {
                    ((x * 3 + y * 5) % 32 + 112) as u16
                };
                base << shift
            })
            .collect()
    });
    SourceFrame::new(cfg, pts as u64, planes).unwrap()
}

/// Open-loop adaptive partition depth floor clamps static squares during
/// first-pass partition guidance, decodes to the encoder reconstruction, and
/// codes identical bytes on 1, 2 and 8 threads across 10-bit 4:2:0 with levels
/// from open-loop SADs and 8-bit 4:4:4 with levels from transforms, with
/// non-multiple-of-64 dimensions, while `hme_depth_floor = 0` clamps no square.
#[test]
fn hme_depth_floor_streams_decode_on_any_thread_count() {
    let run = |bit_depth: BitDepth, chroma: PixelFormat, threads: usize, floor: &str| {
        let mut cfg = config(136, 72, bit_depth, 6, 160);
        cfg.chroma = chroma;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let fast_md = u8::from(chroma == PixelFormat::Yuv444).to_string();
        cfg.preset_overrides.extend([
            ("hme_depth_floor".to_owned(), floor.to_owned()),
            ("fast_md".to_owned(), fast_md),
        ]);
        let frames = (0..9).map(|pts| half_static_frame(&cfg, pts));
        encode_frames(&cfg, frames)
    };
    DEPTH_FLOORS.set(0);
    let (units_10, recon_10) = run(BitDepth::Ten, PixelFormat::Yuv420, 1, "8");
    assert!(DEPTH_FLOORS.get() > 0, "no square clamped by depth floor");
    assert_same_samples(&decode(&units_10.concat()), &recon_10, "depth floor 10-bit");
    for threads in [2, 8] {
        assert!(
            run(BitDepth::Ten, PixelFormat::Yuv420, threads, "8").0 == units_10,
            "10-bit {threads}T"
        );
    }
    DEPTH_FLOORS.set(0);
    let (off_10, _) = run(BitDepth::Ten, PixelFormat::Yuv420, 1, "0");
    assert_eq!(DEPTH_FLOORS.get(), 0);
    assert_ne!(off_10, units_10, "depth floor changed no byte");

    DEPTH_FLOORS.set(0);
    let (units_444, recon_444) = run(BitDepth::Eight, PixelFormat::Yuv444, 1, "8");
    assert!(DEPTH_FLOORS.get() > 0, "4:4:4 stream clamped no square");
    assert_same_samples(
        &decode(&units_444.concat()),
        &recon_444,
        "depth floor 4:4:4",
    );
    for threads in [2, 8] {
        assert!(
            run(BitDepth::Eight, PixelFormat::Yuv444, threads, "8").0 == units_444,
            "4:4:4 {threads}T"
        );
    }
}

/// AVM decodes the `hme_depth_floor` stream to the encoder reconstruction.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_hme_depth_floor_like_splot() {
    assert_avm_mds_override("hme_depth_floor", "8", half_static_frame);
}
