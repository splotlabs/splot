// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound types (§ 5.20.7.16, § 5.20.7.6 `cwp_idx`) and the implicit mask
//! blend (§ 7.13.3.14). Random wedge, difference-weighted and weighted leaves
//! are covered by `random_inter_leaves_decode_to_the_writer_recon`.

use super::*;
use crate::preset::PresetParams;

/// Preset 6 with `compound_types` and `implicit_mask`.
fn with_compound(compound_types: u8, implicit_mask: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        compound_types,
        implicit_mask,
        ..fast_p6()
    }))
}

/// A tiled mini-GOP stream at preset 6 with every compound tool on: the
/// sequence enables them, the loop filters run, later frames reference the
/// compound frames, the stream decodes to the encoder recon and codes the
/// same bytes on 1, 2 and 8 threads.
#[test]
fn compound_type_streams_decode_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Ten, 6, 200);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&config, with_compound(2, true)).unwrap();
        super::carry::planned_stream_of(&config, coder, panning_frame, 200)
    };
    let (one, expected, cores, coder) = stream(1);
    let inter = coder.sequence.inter;
    assert!(inter.enable_masked_compound && inter.enable_cwp && inter.enable_imp_msk_bld);
    assert!(cores.iter().any(|core| {
        core.inter_tail
            .as_ref()
            .is_some_and(|tail| tail.reference_select)
    }));
    assert!(
        cores.iter().any(|core| {
            core.deblocking_filter_params
                .as_ref()
                .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
        }),
        "deblocking off"
    );
    assert_same_samples(&decode(&one), &expected, "compound types");
    each_case([2], |threads| {
        assert!(stream(threads).0 == one, "{threads} threads");
    });
}

/// `compound_types = 0` without the implicit mask codes the sequence with
/// every compound tool off.
#[test]
fn compound_types_off_disable_the_sequence_tools() {
    let config = config(72, 40, BitDepth::Eight, 6, 110);
    let coder = IntraFrameCoder::with_preset(&config, with_compound(0, false)).unwrap();
    let inter = coder.sequence.inter;
    assert!(!inter.enable_masked_compound && !inter.enable_cwp && !inter.enable_imp_msk_bld);
    let coder = IntraFrameCoder::with_preset(&config, with_compound(1, false)).unwrap();
    let inter = coder.sequence.inter;
    assert!(inter.enable_masked_compound && !inter.enable_cwp);
}

/// A panning frame with noise, which averaging two references removes.
pub(super) fn noisy_panning_frame(config: &Config, index: u32) -> SourceFrame {
    super::grain_streams::with_noise(config, &panning_frame(config, index), 3 + index)
}

/// A tiled mini-GOP stream at a coarse quantizer whose compound candidates
/// are forced to wedges, difference-weighted masks and `cwp_idx` weights,
/// with vector refinement on: masked `NEAR_NEARMV` blocks drop the refinement
/// the decoder infers (`DecidedAgainstRefinemv`, with its deblock sub-PU
/// size), the loop filters run, later frames take the motion and weights of
/// the earlier ones, the stream decodes to the encoder recon and codes the
/// same bytes on 1, 2 and 8 threads.
#[test]
fn forced_compound_types_decode_on_any_thread_count() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_types: crate::mode_decision::FORCED_COMPOUND_TYPES,
        implicit_mask: true,
        refinemv: true,
        ..fast_p6()
    }));
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 200);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, 200, 9)
    };
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    let (one, expected, cores, _) = stream(1);
    let [weighted, wedges, diffs, masked_near, ..] = crate::tile_writer::CODED_TYPES.get();
    assert!(
        weighted > 0 && wedges > 0 && diffs > 0 && masked_near > 0,
        "{weighted} {wedges} {diffs} {masked_near}"
    );
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert_same_samples(&decode(&one), &expected, "forced compound types");
    {
        let threads = 2;
        assert!(stream(threads).0 == one, "{threads} threads");
    }
}

/// AVM decodes the forced compound type stream like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_compound_types_like_splot() {
    let avmdec = required_avm_decoder();
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_types: crate::mode_decision::FORCED_COMPOUND_TYPES,
        implicit_mask: true,
        refinemv: true,
        ..fast_p6()
    }));
    let config = config(136, 72, BitDepth::Eight, 6, 200);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (units, ..) =
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, 200, 9);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 72),
        BitDepth::Eight,
        "compound-types",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// A tiled 10-bit noisy mini-GOP stream with the compound type search at
/// level 2 at `qp` on `threads` threads: the units, the recon, the headers
/// and the weighted, wedge and difference-weighted leaves of the final pass.
fn searched_stream(
    qp: u16,
    threads: usize,
    frames: usize,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, [usize; 3]) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_types: 2,
        pd_window: Levels::all(u8::MAX),
        tcq_type_trellis: false,
        ..fast_p6()
    }));
    let mut config = config(136, 72, BitDepth::Ten, 6, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    let (units, expected, cores, _) =
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, qp, frames);
    let [weighted, wedges, diffs, ..] = crate::tile_writer::CODED_TYPES.get();
    (units, expected, cores, [weighted, wedges, diffs])
}

/// The compound type search at level 2 codes weighted, wedge and
/// difference-weighted leaves in frames that later frames reference with
/// compound blocks, with CDEF on. Two mini-GOPs at a coarser quantizer exercise
/// masked leaves with deblocking and loop restoration. Both streams decode to the
/// encoder recon, the first with the same bytes on 1 and 2 threads.
#[test]
fn searched_compound_types_decode_on_any_thread_count() {
    let (_, _, _, coded120) = searched_stream(120, 1, 5);
    assert!(coded120.iter().all(|&count| count > 0), "{coded120:?}");
    let (one, expected, cores, coded144) = searched_stream(144, 1, 5);
    assert!(coded144[1] > 0, "{coded144:?}");
    let compound_frames = cores
        .iter()
        .filter(|core| {
            core.inter_tail
                .as_ref()
                .is_some_and(|tail| tail.reference_select)
        })
        .count();
    assert!(compound_frames > 1, "{compound_frames} compound frames");
    assert!(
        cores
            .iter()
            .any(|core| core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable))
    );
    assert_same_samples(&decode(&one), &expected, "searched compound types");
    assert!(searched_stream(144, 2, 5).0 == one, "2 threads");
    let (coarse, expected, cores, coded) = searched_stream(240, 1, 9);
    assert!(coded[1] + coded[2] > 0, "{coded:?}");
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert!(
        cores
            .iter()
            .any(|core| core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr))
    );
    assert_same_samples(
        &decode(&coarse),
        &expected,
        "coarse searched compound types",
    );
}

/// A noisy mini-GOP stream with the inter-intra search codes smooth and
/// wedge inter-intra leaves through the filtered frames that later frames
/// reference, decodes to the encoder recon, and codes the same bytes on 1, 2
/// and 8 threads.
#[test]
fn interintra_streams_decode_on_any_thread_count() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        interintra: true,
        interintra_search: 1,
        tcq_type_trellis: false,
        ..*crate::test_support::tool_row(6)
    }));
    let ii_frame = |cfg: &Config, index: u32| -> SourceFrame {
        let base = noisy_panning_frame(cfg, index);
        if index == 0 {
            return base;
        }
        let w = cfg.width as usize;
        let h = cfg.height as usize;
        let mut planes = base.samples().clone();
        let dx = usize::try_from(index).unwrap_or(0) * 3;
        for row in 16..h.min(48) {
            for col in 16..w.min(64) {
                let above = planes[0][15 * w + col];
                let t = ((row - 16) * 4).min(64) as u32;
                let bg = u32::from(planes[0][row * w + col]);
                let fg = u32::from(above);
                planes[0][row * w + col] = (((64 - t) * fg + t * bg + 32) / 64) as u16;
            }
            for col in 88..w.min(120) {
                if col + row < 120 + dx {
                    planes[0][row * w + col] = 720;
                }
            }
        }
        SourceFrame::new(cfg, index.into(), planes).unwrap()
    };
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Ten, 6, 180);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        super::carry::planned_stream_frames(&config, coder, ii_frame, 180, 9)
    };
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    crate::tile_writer::CODED_WEDGE_INTERINTRA.set(0);
    let (one, expected, cores, coder) = stream(1);
    assert!(coder.sequence.inter.seq_enabled_motion_modes[1]);
    let interintra = crate::tile_writer::CODED_TYPES.get()[4];
    let wedges = crate::tile_writer::CODED_WEDGE_INTERINTRA.get();
    assert!(wedges > 0 && interintra > wedges, "{interintra} {wedges}");
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert_same_samples(&decode(&one), &expected, "inter-intra");
    each_case([2], |threads| {
        assert!(stream(threads).0 == one, "{threads} threads");
    });
}

/// The inter-intra preset of the tiled stream tests.
fn interintra_preset() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        interintra: true,
        interintra_search: 1,
        tcq_type_trellis: false,
        ..*crate::test_support::tool_row(6)
    }))
}

/// A two-tile 10-bit noisy mini-GOP stream at qp 200 whose leaves code their
/// inter-intra candidate wherever they have one: inter-intra leaves at the
/// left edge of the second tile predict without the left edge, as the
/// decoder does (§ 7.13.3.30 edge availability inside the tile), and the
/// stream decodes to the encoder recon; AVM decodes it like splot where a
/// decoder build is set.
#[test]
fn forced_interintra_at_tile_edges_decodes() {
    let mut config = config(136, 72, BitDepth::Ten, 6, 200);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(1);
    let coder = IntraFrameCoder::with_preset(&config, interintra_preset()).unwrap();
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    crate::mode_decision::FORCE_INTERINTRA.set(true);
    let (units, expected, ..) =
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, 200, 9);
    crate::mode_decision::FORCE_INTERINTRA.set(false);
    let [.., interintra, at_tile_edge, _] = crate::tile_writer::CODED_TYPES.get();
    assert!(
        at_tile_edge > 0,
        "{interintra} inter-intra leaves, none at a tile edge"
    );
    assert_same_samples(&decode(&units), &expected, "inter-intra at tile edges");
    if let Some(avmdec) = avm_decoder() {
        let avm = avm_decode(
            &avmdec,
            std::slice::from_ref(&units),
            (136, 72),
            BitDepth::Ten,
            "interintra-tiles",
        );
        assert!(avm == decode(&units), "AVM output differs");
    }
}

/// AVM decodes the two-tile inter-intra stream, which codes inter-intra
/// leaves, like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_interintra_like_splot() {
    let avmdec = required_avm_decoder();
    let mut config = config(136, 72, BitDepth::Ten, 6, 220);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(1);
    let coder = IntraFrameCoder::with_preset(&config, interintra_preset()).unwrap();
    crate::tile_writer::CODED_WEDGE_INTERINTRA.set(0);
    let (units, ..) =
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, 220, 9);
    assert!(
        crate::tile_writer::CODED_WEDGE_INTERINTRA.get() > 0,
        "no wedge inter-intra leaf"
    );
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 72),
        BitDepth::Ten,
        "interintra",
    );
    assert!(avm == decode(&units), "AVM output differs");
}

/// A noisy 10-bit mini-GOP stream of `width`x`height` in two tiles with the
/// BAWP search on `threads` threads: the units, the recon, the headers and
/// the BAWP leaves of the final pass (counted on one thread).
fn bawp_stream(
    (width, height): (u32, u32),
    threads: usize,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, usize) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        bawp: true,
        tx_type_depth: Levels::all(1),
        tx_type_model_keep: Levels::all(0),
        ..fast_p6()
    }));
    let mut config = config(width, height, BitDepth::Ten, 6, 200);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    assert!(coder.sequence.inter.enable_bawp);
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    let (units, expected, cores, _) =
        super::carry::planned_stream_frames(&config, coder, noisy_panning_frame, 200, 9);
    (
        units,
        expected,
        cores,
        crate::tile_writer::CODED_TYPES.get()[6],
    )
}

/// The BAWP search codes BAWP leaves in a deblocked two-tile stream that
/// decodes to the encoder recon with the same bytes on 1, 2 and 8 threads,
/// and in a 130x70 stream, whose planes end inside a 4x4 unit.
#[test]
fn bawp_streams_decode_on_any_thread_count() {
    let (one, expected, cores, bawp) = bawp_stream((136, 72), 1);
    assert!(bawp > 0, "no BAWP leaf");
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert_same_samples(&decode(&one), &expected, "BAWP");
    each_case([2], |threads| {
        assert!(
            bawp_stream((136, 72), threads).0 == one,
            "{threads} threads"
        );
    });
    let (odd, expected, _, bawp) = bawp_stream((130, 70), 1);
    assert!(bawp > 0, "no BAWP leaf at 130x70");
    assert_same_samples(&decode(&odd), &expected, "BAWP 130x70");
}

/// `(preset, mini_gop_size)` of the fade streams.
const FADES: [(u8, &str); 4] = [(4, "8"), (8, "8"), (8, "1"), (10, "1")];

/// 14 frames of a 10-bit fade with a scene cut inside it, and their recon.
fn fade_stream((preset, mini_gop): (u8, &str), threads: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut config = config(136, 72, BitDepth::Ten, preset, 120);
    config.preset_overrides = ["bitrate_mini_gop_size", "mini_gop_size"]
        .map(|field| (field.into(), mini_gop.into()))
        .to_vec();
    config.threads = splot_parallel::ThreadCount::from(threads);
    let frames = (0..14).map(|index| {
        let texture = crate::lookahead::tests::frame(&config, index, 0, u32::from(index >= 9));
        crate::lookahead::tests::dimmed(&config, &texture, 16 - index as usize)
    });
    encode_frames(&config, frames)
}

/// A fade with a cut inside it codes BAWP leaves, decodes to the encoder
/// recon and gives the same bytes on 1, 2 and 8 threads, in mini-GOPs of 8
/// frames and in low delay.
#[test]
fn fades_code_bawp_on_any_thread_count() {
    each_case(FADES, |case| {
        crate::tile_writer::CODED_TYPES.set([0; 7]);
        let (units, recon) = fade_stream(case, 1);
        let bawp = crate::tile_writer::CODED_TYPES.get()[6];
        assert!(bawp > 0, "{case:?}: no BAWP leaf");
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{case:?}"));
        for threads in [2, 8] {
            assert!(fade_stream(case, threads).0 == units, "{case:?} {threads}");
        }
    });
}

/// AVM decodes the BAWP streams, which code BAWP leaves, like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_bawp_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for size in [(136, 72), (130, 70)] {
        let (units, _, _, bawp) = bawp_stream(size, 1);
        assert!(bawp > 0, "no BAWP leaf at {size:?}");
        let avm = avm_decode(
            &avmdec,
            std::slice::from_ref(&units),
            size,
            BitDepth::Ten,
            "bawp",
        );
        assert!(avm == decode(&units), "{size:?}: AVM output differs");
    }
    for case in FADES {
        let (units, recon) = fade_stream(case, 1);
        let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Ten, "fade");
        assert!(avm == recon, "{case:?}: AVM output differs");
    }
    for (depth, chroma) in [
        (BitDepth::Eight, PixelFormat::Yuv420),
        (BitDepth::Ten, PixelFormat::Yuv422),
        (BitDepth::Eight, PixelFormat::Yuv444),
        (BitDepth::Ten, PixelFormat::Monochrome),
        (BitDepth::Eight, PixelFormat::Monochrome),
    ] {
        let (units, recon, bawp, _) = run_divergent_bawp(4, "1", depth, chroma, 1);
        assert!(bawp > 0, "divergent {depth:?} {chroma:?}: no BAWP");
        let avm = avm_decode(&avmdec, &units, (136, 72), depth, "bawp-div");
        assert_same_samples(&avm, &recon, &format!("bawp-div {depth:?} {chroma:?}"));
    }
    for (preset_num, depth) in [(8, BitDepth::Eight), (10, BitDepth::Ten)] {
        let (units, recon, bawp) = run_fast_md_fade(preset_num, "4", depth, 1);
        assert!(bawp > 0, "fast_md p{preset_num} {depth:?}: no BAWP");
        let avm = avm_decode(&avmdec, &units, (136, 72), depth, "bawp-fastmd");
        assert_same_samples(
            &avm,
            &recon,
            &format!("bawp-fastmd p{preset_num} {depth:?}"),
        );
    }
}

/// A BAWP `NEWMV` at a superblock root whose luma template starts at
/// `refX = refY = 1` fits without chroma weighting but not with it, as the
/// 4:2:0 chroma template starts at 0 (§ 7.13.3.25 applies the requirement
/// to chroma only with `use_bawp_chroma`); `snap_prediction` drops the BAWP
/// that no longer fits instead of failing the frame.
#[test]
fn bawp_templates_fit_only_inside_the_reference() {
    let mut config = config(272, 200, BitDepth::Eight, 6, 140);
    config.chroma = PixelFormat::Yuv420;
    let mut checked = 0;
    let tree = |syntax: &mut IntraTileSyntax,
                node: PartitionNode,
                rng: &mut Rng,
                coverage: &mut Coverage| {
        let leaf = syntax.leaf(node)?;
        if checked == 0 && leaf.row4() == 0 && leaf.col4() == 0 && syntax.inter_allowed(&leaf) {
            let base = InterModes {
                ref_frame: 0,
                mode: InterMode::New,
                drl: 0,
                mv: MotionVector { row: 8, col: 8 },
                filter: splot_recon::InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            };
            let InterPrediction::Single(snapped) =
                crate::tile_writer::snap_prediction(syntax, &leaf, InterPrediction::Single(base))?
            else {
                unreachable!("a single-reference prediction snaps to one")
            };
            assert!(syntax.bawp_reads(&leaf, snapped)?);
            let with = |chroma| InterModes {
                bawp: Some(Bawp {
                    explicit_scale: None,
                    chroma,
                }),
                ..snapped
            };
            assert!(syntax.bawp_fits(&leaf, with(false))?);
            assert!(!syntax.bawp_fits(&leaf, with(true))?);
            let dropped = crate::tile_writer::snap_prediction(
                syntax,
                &leaf,
                InterPrediction::Single(with(true)),
            )?;
            assert_eq!(dropped, InterPrediction::Single(snapped));
            checked += 1;
        }
        super::random_tree(syntax, node, rng, coverage)
    };
    super::inter_stream_with(&config, 0xBA3F, tree);
    assert_eq!(checked, 1);
}

/// `EncoderInterTile::resolve_motion` compares the vectors from its kept stacks
/// with the derivation of the decoder for each motion that a search resolves.
#[test]
fn kept_stacks_give_the_vectors_of_the_decoder() {
    let (units, expected, ..) = searched_stream(150, 1, 5);
    assert_same_samples(&decode(&units), &expected, "kept stacks");
}

/// A noisy texture whose horizontal speed grows by 2 luma samples per frame
/// while its vertical speed stays 2, so the two vector components of a
/// frame scale differently with the distance to a reference.
fn accelerating_frame(config: &Config, index: u32) -> SourceFrame {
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
        let (dx, dy) = (i64::from(index * index) >> sx, i64::from(2 * index) >> sy);
        (0..size.height() as i64)
            .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
            .map(|(x, y)| texture(x + dx, y + dy, plane, max))
            .collect()
    });
    let frame = SourceFrame::new(config, u64::from(index), planes).unwrap();
    super::grain_streams::with_noise(config, &frame, 3 + index)
}

/// A tiled 10-bit [`accelerating_frame`] mini-GOP stream at preset 6 with
/// every reference pair, every `jmvd_scale_mode` and the same-reference
/// modes searched, at `qp` on `threads` threads: the units, the recon, the
/// headers and the [`crate::tile_writer::CODED_MODES`] counts of the final
/// pass.
fn compound_modes_stream(
    qp: u16,
    threads: usize,
    mvd_tools: [bool; 3],
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, [usize; 5]) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_refs: 7,
        jmvd_scales: 5,
        same_ref_modes: true,
        compound_amvd: true,
        mvd_tools,
        compound_candidates: 8,
        ..*crate::test_support::tool_row(6)
    }));
    let mut config = config(136, 32, BitDepth::Ten, 6, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    crate::tile_writer::CODED_MODES.set([0; 5]);
    let (units, expected, cores, _) =
        super::carry::planned_stream_frames(&config, coder, accelerating_frame, qp, 9);
    (
        units,
        expected,
        cores,
        crate::tile_writer::CODED_MODES.get(),
    )
}

/// A frame whose luma and chroma average two 1-sample-shifted copies of the
/// panning texture, simulating motion blur that same-reference `NEW_NEWMV`
/// predicts directly from a single reference.
fn blurred_panning_frame(config: &Config, index: u32) -> SourceFrame {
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
        let (dx, dy) = (i64::from(3 * index) >> sx, i64::from(2 * index) >> sy);
        let blur = i64::from(index % 2);
        (0..size.height() as i64)
            .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
            .map(|(x, y)| {
                let (s0, s1) = if blur == 0 || (y << sy) < 16 {
                    (0, blur)
                } else {
                    (-blur, blur)
                };
                let a = u32::from(texture(x + dx + s0, y + dy + s0, plane, max));
                let b = u32::from(texture(x + dx + s1, y + dy + s1, plane, max));
                ((a + b + 1) >> 1) as u16
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// A tiled 10-bit [`blurred_panning_frame`] stream restricted to the closest
/// reference pair (`compound_refs = 1`) with `same_ref_modes = true` at `qp`
/// on `threads` threads: the units, the recon, and the final-pass
/// [`crate::tile_writer::CODED_MODES`] counts.
fn same_ref_single_stream(qp: u16, threads: usize) -> (Vec<u8>, Vec<u8>, [usize; 5]) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_refs: 1,
        same_ref_modes: true,
        compound_skip_sad: 0,
        compound_candidates: 8,
        ..*crate::test_support::tool_row(6)
    }));
    let mut config = config(136, 32, BitDepth::Ten, 6, qp);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    crate::tile_writer::CODED_MODES.set([0; 5]);
    let (units, expected, ..) =
        super::carry::planned_stream_frames(&config, coder, blurred_panning_frame, qp, 5);
    (units, expected, crate::tile_writer::CODED_MODES.get())
}

/// Rate-aware deduplication favors JOINT_NEWMV over NEW_NEWMV at equal vectors.
/// The compound search codes same-reference `NEAR_NEWMV` and `NEW_NEWMV`
/// leaves, pairs with a reference ranked 4 or later and `JOINT_NEWMV` leaves
/// with a nonzero `jmvd_scale_mode` over a fine and a coarse stream; later
/// frames reference those frames. The coarse stream runs the deblocking
/// filter and CDEF and codes the same bytes on 1, 2 and 8 threads. Both
/// decode to the encoder recon.
#[test]
fn searched_compound_modes_decode_on_any_thread_count() {
    crate::mode_decision::COMPOUND_DEDUP_REPLACED.set([0; 2]);
    crate::mode_decision::SAME_REF_PARTNER_STATS.set([0; 3]);
    let (fine, expected, _, fine_coded) = compound_modes_stream(40, 1, [false; 3]);
    let [total_replaced, joint_replaced_newnew] =
        crate::mode_decision::COMPOUND_DEDUP_REPLACED.get();
    assert!(
        total_replaced > 0 && joint_replaced_newnew > 0,
        "expected JointNew to replace NewNew at identical mvs: [{total_replaced}, {joint_replaced_newnew}]"
    );
    let [accepted, _, rate_rejected] = crate::mode_decision::SAME_REF_PARTNER_STATS.get();
    assert!(
        accepted > 0 && rate_rejected > 0,
        "expected same_ref_partner to accept profitable and rate-reject unprofitable partners: [{accepted}, {rate_rejected}]"
    );
    assert!(!fine.is_empty());

    assert_same_samples(&decode(&fine), &expected, "fine compound modes");
    let (one, expected, cores, coded) = compound_modes_stream(180, 1, [false; 3]);
    let (single_ref, single_expected, single_coded) = same_ref_single_stream(40, 1);
    assert!(
        single_coded[1] > 0,
        "same-ref NEW_NEWMV not coded in dedicated stream: {single_coded:?}"
    );
    assert_same_samples(&decode(&single_ref), &single_expected, "same-ref NEW_NEWMV");
    let total: Vec<usize> = coded
        .iter()
        .zip(fine_coded)
        .zip(single_coded)
        .map(|((a, b), c)| a + b + c)
        .collect();
    assert!(
        total[..4].iter().all(|&count| count > 0),
        "{fine_coded:?} {coded:?} {single_coded:?}"
    );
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
    assert_same_samples(&decode(&one), &expected, "searched compound modes");
    for threads in [2, 8] {
        assert!(
            compound_modes_stream(180, threads, [false; 3]).0 == one,
            "{threads} threads"
        );
        assert!(
            same_ref_single_stream(40, threads).0 == single_ref,
            "same-ref {threads} threads"
        );
    }
}

/// The same-reference search rejects unprofitable partners on a clean pan.
/// An 8-bit 4:4:4 tiled stream with `jmvd_scales = 5`
/// and `same_ref_modes = true` decodes to the encoder recon with identical
/// bytes on 1, 2 and 8 threads.
#[test]
fn gated_same_ref_partner_and_tiled_444() {
    let clean_preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_refs: 1,
        same_ref_modes: true,
        compound_skip_sad: 0,
        ..*crate::test_support::tool_row(6)
    }));
    let mut clean_cfg = config(136, 72, BitDepth::Eight, 6, 180);
    clean_cfg.threads = splot_parallel::ThreadCount::from(1);
    let clean_coder = IntraFrameCoder::with_preset(&clean_cfg, clean_preset).unwrap();
    crate::mode_decision::SAME_REF_PARTNER_STATS.set([0; 3]);
    let (clean_units, clean_expected, ..) =
        super::carry::planned_stream_frames(&clean_cfg, clean_coder, panning_frame, 180, 5);
    let [clean_accepted, clean_pre_rejected, clean_rate_rejected] =
        crate::mode_decision::SAME_REF_PARTNER_STATS.get();
    assert!(
        clean_rate_rejected > 0 && clean_accepted < clean_pre_rejected + clean_rate_rejected,
        "expected clean panning frame to reject partners by rate margin: [{clean_accepted}, {clean_pre_rejected}, {clean_rate_rejected}]"
    );
    assert_same_samples(&decode(&clean_units), &clean_expected, "clean same-ref");

    let stream_444 = |threads: usize| {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            jmvd_scales: 5,
            same_ref_modes: true,
            compound_candidates: 8,
            ..*crate::test_support::tool_row(6)
        }));
        let mut cfg = config(136, 32, BitDepth::Eight, 6, 150);
        cfg.chroma = PixelFormat::Yuv444;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        super::carry::planned_stream_frames(&cfg, coder, accelerating_frame, 150, 5)
    };
    let (one_444, expected_444, ..) = stream_444(1);
    assert_same_samples(&decode(&one_444), &expected_444, "4:4:4 jmvd + same-ref");
    for threads in [2, 8] {
        assert!(stream_444(threads).0 == one_444, "4:4:4 {threads} threads");
    }
}

/// With adaptive MVD the compound search codes adaptive-MVD compound leaves,
/// in frames that later frames reference; the stream decodes to the encoder
/// recon and codes the same bytes on 1, 2 and 8 threads.
#[test]
fn searched_compound_amvd_decodes_on_any_thread_count() {
    let (one, expected, _, coded) = compound_modes_stream(120, 1, [true; 3]);
    assert!(coded[4] > 0, "{coded:?}");
    assert_same_samples(&decode(&one), &expected, "compound AMVD");
    {
        let threads = 2;
        let other = compound_modes_stream(120, threads, [true; 3]).0;
        assert!(other == one, "{threads} threads");
    }
}

/// AVM decodes the searched compound modes streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_searched_compound_modes_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, ..) = compound_modes_stream(180, 1, [false; 3]);
    let avm = avm_decode(
        &avmdec,
        std::slice::from_ref(&units),
        (136, 32),
        BitDepth::Ten,
        "compound-modes",
    );
    assert!(avm == decode(&units), "AVM output differs");
    let (same_ref, _, coded) = same_ref_single_stream(40, 1);
    assert!(coded[1] > 0, "no same-ref NEW_NEWMV leaf: {coded:?}");
    let avm_same_ref = avm_decode(
        &avmdec,
        std::slice::from_ref(&same_ref),
        (136, 32),
        BitDepth::Ten,
        "compound-same-ref",
    );
    assert!(
        avm_same_ref == decode(&same_ref),
        "AVM same-ref output differs"
    );
}

fn flex_mvres_tree(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    rng: &mut Rng,
    coverage: &mut Coverage,
    counts: &mut [usize; 2],
    depth: u8,
) -> core::result::Result<PartitionTree, TileWriterError> {
    use crate::encoder_syntax::CompoundMode;
    if counts[0] > 0 && counts[1] > 0 {
        return super::random_tree(syntax, node, rng, coverage);
    }
    let options = syntax.partition_options(node)?;
    if depth == 0 && options.allows(Partition::Split) {
        let mut children = Vec::new();
        for child in syntax.children(node, Partition::Split)? {
            children.push(if syntax.in_frame(child) {
                flex_mvres_tree(syntax, child, rng, coverage, counts, depth + 1)?
            } else {
                PartitionTree::Leaf(LeafChoice::DC)
            });
        }
        return Ok(PartitionTree::Split {
            kind: Partition::Split,
            children,
        });
    }
    if options.allows(Partition::None) {
        let leaf = syntax.leaf(node)?;
        if syntax.compound_allowed(&leaf) {
            let precisions = syntax.compound_newmv_precisions(&leaf)?;
            assert!(!precisions.is_empty(), "expected flex_mvres precisions");
            let pairs = syntax.compound_pairs();
            if let Some(&refs) = pairs.iter().find(|&&(a, b)| a != b) {
                let idx = counts[0] + counts[1];
                let prec = precisions[idx % precisions.len()];
                let step = syntax.compound_step(Some(prec));
                let mode = if idx.is_multiple_of(2) {
                    CompoundMode::JointNew
                } else {
                    CompoundMode::NewNew
                };
                let template = CompoundModes {
                    refs,
                    mode,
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
                let bases = syntax
                    .compound_bases_with_prec(&leaf, &template, Some(prec))
                    .unwrap_or_else(|e| panic!("bases {mode:?} prec={prec}: {e:?}"));
                let mvs = match mode {
                    CompoundMode::JointNew => {
                        let bl = syntax.compound_joint_base_list(refs).unwrap();
                        let mut out = [MotionVector::default(); 2];
                        let b = bases[bl].unwrap();
                        out[bl] = MotionVector {
                            row: b.row + step,
                            col: b.col - 2 * step,
                        };
                        out
                    }
                    CompoundMode::NewNew => {
                        let b0 = bases[0].unwrap();
                        let b1 = bases[1].unwrap();
                        [
                            MotionVector {
                                row: b0.row + step,
                                col: b0.col + step,
                            },
                            MotionVector {
                                row: b1.row + step,
                                col: b1.col - step,
                            },
                        ]
                    }
                    _ => unreachable!(),
                };
                let pred = InterPrediction::Compound(CompoundModes { mvs, ..template });
                let InterPrediction::Compound(snapped) =
                    crate::tile_writer::snap_leaf_prediction(syntax, &leaf, pred, Some(prec))
                        .unwrap_or_else(|e| panic!("snap {mode:?} prec={prec}: {e:?}"))
                else {
                    unreachable!()
                };
                if mode == CompoundMode::NewNew {
                    let b0 = bases[0].unwrap();
                    let b1 = bases[1].unwrap();
                    let nnz = usize::from(snapped.mvs[0].row != b0.row)
                        + usize::from(snapped.mvs[0].col != b0.col)
                        + usize::from(snapped.mvs[1].row != b1.row)
                        + usize::from(snapped.mvs[1].col != b1.col);
                    assert_eq!(nnz, 4, "NewNew snap must preserve nnz == 4");
                    counts[1] += 1;
                } else {
                    counts[0] += 1;
                }
                return Ok(PartitionTree::Leaf(LeafChoice::compound_with_prec(
                    InterPrediction::Compound(snapped),
                    Some(prec),
                )));
            }
        }
    }
    super::random_tree(syntax, node, rng, coverage)
}

fn compound_flex_mvres_stream() -> (Vec<Vec<u8>>, Vec<u8>, [usize; 2]) {
    let mut cfg = config(136, 72, BitDepth::Eight, 6, 140);
    cfg.preset_overrides
        .push(("eighth_pel_max_qindex".to_owned(), "0".to_owned()));
    let mut counts = [0usize; 2];
    let tree = |syntax: &mut IntraTileSyntax,
                node: PartitionNode,
                rng: &mut Rng,
                coverage: &mut Coverage| {
        flex_mvres_tree(syntax, node, rng, coverage, &mut counts, 0)
    };
    let (units, expected, _) = super::inter_stream_with(&cfg, 0xF1EA, tree);
    (units, expected, counts)
}

/// Compound `FLEX_MVRES` and `MVD_SIGN_DERIVE` (`JointNew` `base_list`
/// perturbation and `NewNew` `nnz == 4` preservation) round-trip cleanly
/// through `splot-decode`.
#[test]
fn compound_blend_costs_match_exact_price_inter_modes() {
    use crate::rd::coeff_rate::RateSink;
    let mut cfg = config(136, 72, BitDepth::Ten, 6, 144);
    cfg.chroma = PixelFormat::Yuv420;
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_types: 2,
        pd_window: Levels::all(u8::MAX),
        tcq_type_trellis: false,
        ..fast_p6()
    }));
    let mut coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    let frame0 = noisy_panning_frame(&cfg, 0);
    let frame1 = noisy_panning_frame(&cfg, 1);
    let plan0 = crate::gop::plan(0, cfg.keyint);
    coder.encode_frame(&frame0, &plan0, 144).unwrap();
    let plan1 = crate::gop::plan(1, cfg.keyint);
    coder.encode_frame(&frame1, &plan1, 144).unwrap();
    let plan2 = crate::gop::plan(2, cfg.keyint);
    let tools = crate::gop::frame_tools((preset, PresetContext::default()), &coder.tiles, 144);
    let core = plan2
        .header(
            &coder.sequence,
            &coder.state.references,
            144,
            &crate::headers::FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let mut syntax =
        IntraTileSyntax::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let child = syntax.children(root, Partition::Split).unwrap()[0];
    let leaf = syntax.leaf(child).unwrap();
    let base = CompoundModes {
        refs: (0, 1),
        mode: crate::encoder_syntax::CompoundMode::NearNear,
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
    let lut = syntax.compound_blend_costs(&leaf, base).unwrap();
    let mut sink0 = RateSink::adapting();
    syntax
        .price_inter_modes(&leaf, InterPrediction::Compound(base), &mut sink0)
        .unwrap();
    syntax
        .price_interp_filter(&leaf, InterPrediction::Compound(base), &mut sink0)
        .unwrap();
    for blend in [
        CompoundType::Average { cwp: 0 },
        CompoundType::Average { cwp: 1 },
        CompoundType::Average { cwp: 4 },
        CompoundType::DiffWeighted { inverse: false },
        CompoundType::DiffWeighted { inverse: true },
        CompoundType::Wedge {
            index: 0,
            sign: false,
        },
        CompoundType::Wedge {
            index: 67,
            sign: true,
        },
    ] {
        let m = CompoundModes { blend, ..base };
        let mut sink = RateSink::adapting();
        syntax
            .price_inter_modes(&leaf, InterPrediction::Compound(m), &mut sink)
            .unwrap();
        syntax
            .price_interp_filter(&leaf, InterPrediction::Compound(m), &mut sink)
            .unwrap();
        let exact_blend_bits = sink.bits.0 as i64 - sink0.bits.0 as i64 + i64::from(lut.average);
        assert_eq!(
            i64::from(lut.cost(blend)),
            exact_blend_bits,
            "mismatch for {blend:?}: lut={} exact_delta_plus_avg={}",
            lut.cost(blend),
            exact_blend_bits
        );
    }
}

#[test]
fn compound_flex_mvres_and_sign_derive_round_trip() {
    let (units, expected, [joint_count, newnew_count]) = compound_flex_mvres_stream();
    assert!(
        joint_count > 0 && newnew_count > 0,
        "expected both JointNew and NewNew flex_mvres leaves: joint={joint_count}, newnew={newnew_count}"
    );
    assert_same_samples(
        &decode(&units.concat()),
        &expected,
        "compound flex_mvres + sign_derive",
    );
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_compound_flex_mvres_and_sign_derive_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, expected, _) = compound_flex_mvres_stream();
    let avm = avm_decode(
        &avmdec,
        &units,
        (136, 72),
        BitDepth::Eight,
        "compound-flex-mvres",
    );
    assert!(avm == expected, "AVM output differs");
}

/// Compound `JMVD` / `same_ref_modes` / `refine_compound_mvs` streams
/// round-trip across 8/10-bit depths and 4:2:0/4:2:2/4:4:4/4:0:0 chroma
/// formats with thread-count determinism.
#[test]
fn compound_search_round_trips_chroma_formats_and_bit_depths() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        compound_refs: 4,
        jmvd_scales: 5,
        same_ref_modes: true,
        compound_types: 2,
        compound_candidates: 8,
        ..*crate::test_support::tool_row(6)
    }));
    let cases = [
        (BitDepth::Eight, PixelFormat::Yuv420),
        (BitDepth::Ten, PixelFormat::Yuv422),
        (BitDepth::Eight, PixelFormat::Yuv444),
        (BitDepth::Ten, PixelFormat::Monochrome),
    ];
    for (depth, chroma) in cases {
        let run = |threads: usize| {
            let mut cfg = config(72, 40, depth, 6, 140);
            cfg.chroma = chroma;
            cfg.threads = splot_parallel::ThreadCount::from(threads);
            let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
            super::carry::planned_stream_frames(&cfg, coder, accelerating_frame, 140, 5)
        };
        let (one, expected, ..) = run(1);
        assert_same_samples(
            &decode(&one),
            &expected,
            &format!("compound {depth:?} {chroma:?}"),
        );
        assert!(run(2).0 == one, "compound {depth:?} {chroma:?} 2 threads");
    }
}

fn run_divergent_bawp(
    preset_num: u8,
    bawp_search: &str,
    depth: BitDepth,
    chroma: PixelFormat,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, usize, usize) {
    let mut cfg = config(136, 72, depth, preset_num, 130);
    cfg.chroma = chroma;
    cfg.preset_overrides = [
        ("bawp", "true"),
        ("bawp_search", bawp_search),
        ("chroma_lambda_pct", "25"),
    ]
    .map(|(k, v)| (k.into(), v.into()))
    .to_vec();
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    let sizes = cfg.plane_sizes().unwrap();
    let max = depth.max_sample() as i32;
    let frames: Vec<SourceFrame> = (0..5)
        .map(|index| {
            let mut color_cfg = cfg.clone();
            color_cfg.chroma = PixelFormat::Yuv420;
            let mut planes = crate::lookahead::tests::frame(&color_cfg, index, 0, 0).samples();
            let scale = 16usize.saturating_sub(index as usize * 3).max(4);
            for s in &mut planes[0] {
                *s = ((*s as usize) * scale / 16) as u16;
            }
            if sizes.len() == 1 {
                planes[1].clear();
                planes[2].clear();
            } else {
                let chroma_size = sizes[1];
                let mut c = Vec::with_capacity(chroma_size.width() * chroma_size.height());
                for y in 0..chroma_size.height() {
                    for x in 0..chroma_size.width() {
                        let v = ((((x * 13 + y * 17) % 180) + 32) << (depth.bits() - 8)) as u16;
                        c.push(v.min(max as u16));
                    }
                }
                planes[1] = c.clone();
                planes[2] = c;
            }
            SourceFrame::new(&cfg, index, planes).unwrap()
        })
        .collect();
    let (units, recon) = encode_frames(&cfg, frames.iter().cloned());
    let bawp = crate::tile_writer::CODED_TYPES.get()[6];
    let chroma_zero = if threads == 1 {
        crate::test_support::count_committed_blocks(&cfg, frames, 1..5, |pred| {
            matches!(
                pred,
                crate::trace::LeafPrediction::Inter(InterPrediction::Single(modes))
                    if modes.bawp.is_some_and(|b| !b.chroma)
            )
        })
    } else {
        0
    };
    (units, recon, bawp, chroma_zero)
}

fn run_fast_md_fade(
    preset_num: u8,
    extra_val: &str,
    depth: BitDepth,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, usize) {
    let mut cfg = config(136, 72, depth, preset_num, 120);
    let extra_key = if preset_num < 8 {
        "bawp_search"
    } else {
        "mini_gop_size"
    };
    cfg.preset_overrides = vec![
        ("bawp".into(), "true".into()),
        (extra_key.into(), extra_val.into()),
        ("bitrate_mini_gop_size".into(), "4".into()),
    ];
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    crate::tile_writer::CODED_TYPES.set([0; 7]);
    let frames = (0..6).map(|index| {
        let shift = if preset_num >= 8 {
            (index as usize) * 14
        } else {
            0
        };
        let texture = crate::lookahead::tests::frame(&cfg, index, shift, 0);
        crate::lookahead::tests::dimmed(&cfg, &texture, 16 - index as usize * 2)
    });
    let (units, recon) = encode_frames(&cfg, frames);
    (units, recon, crate::tile_writer::CODED_TYPES.get()[6])
}

#[test]
fn bawp_stage_b_prefers_use_bawp_chroma_0_on_chroma_divergence() {
    for (preset_num, bawp_search) in [(4, "0"), (6, "0"), (8, "0"), (4, "1")] {
        let (one, recon, bawp, chroma_zero) = run_divergent_bawp(
            preset_num,
            bawp_search,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            1,
        );
        assert!(bawp > 0, "p{preset_num} bawp_search={bawp_search}: no BAWP");
        assert!(
            chroma_zero > 0,
            "p{preset_num} bawp_search={bawp_search}: expected use_bawp_chroma == 0"
        );
        assert_same_samples(&decode(&one.concat()), &recon, "chroma-divergent BAWP");
        let (two, ..) = run_divergent_bawp(
            preset_num,
            bawp_search,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            2,
        );
        assert!(two == one, "p{preset_num} bawp_search={bawp_search} 2T");
    }
}

#[test]
fn bawp_search_multi_base_nearmv_and_fast_md_single_pass_without_matched0() {
    for (preset_num, val) in [(4, "1"), (8, "4"), (10, "4")] {
        let (one, recon, bawp) = run_fast_md_fade(preset_num, val, BitDepth::Eight, 1);
        assert!(bawp > 0, "p{preset_num} {val}: no BAWP");
        assert_same_samples(&decode(&one.concat()), &recon, &format!("p{preset_num}"));
        let (two, ..) = run_fast_md_fade(preset_num, val, BitDepth::Eight, 2);
        assert!(two == one, "p{preset_num} 2T");
    }
}
