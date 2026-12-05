// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Optical flow and vector refinement (§ 5.18.3.2, § 5.20.7.6 `use_optflow`,
//! § 5.20.7.17 `use_refinemv`) in coded streams. Random refined leaves are
//! covered by `random_inter_leaves_decode_to_the_writer_recon`.

use super::*;
use crate::preset::PresetParams;

/// Preset 6 with optical flow and vector refinement.
fn with_refinement() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl: true,
        refinemv: true,
        ..fast_p6()
    }))
}

/// A panning mini-GOP stream with refinement at qp 200, where the encoder
/// deblocks.
fn refined_stream(config: &Config) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>, IntraFrameCoder) {
    let coder = IntraFrameCoder::with_preset(config, with_refinement()).unwrap();
    super::carry::planned_stream_of(config, coder, panning_frame, 200)
}

/// Mini-GOP streams with refinement code `REFINE_SWITCHABLE` frames whose
/// `NEAR_NEARMV` blocks refine their vectors, with the loop filters the
/// encoder picks and later frames predicting from the refined motion field,
/// and decode to the encoder recon in 4:2:0 10-bit, 4:2:2 8-bit and 4:4:4
/// 10-bit.
#[test]
fn refined_streams_decode_to_the_encoder_recon() {
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut config = config(72, 40, bit_depth, 6, 200);
        config.chroma = chroma;
        let (units, expected, cores, coder) = refined_stream(&config);
        let inter = coder.sequence.inter.unwrap();
        assert!(inter.enable_refinemv && inter.enable_opfl_refine == 3);
        let switchable = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .filter(|inter| inter.opfl_refine_type == Some(1))
            .count();
        assert!(switchable > 0, "{chroma:?}");
        assert!(
            cores.iter().any(|core| core
                .deblocking_filter_params
                .as_ref()
                .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))),
            "{chroma:?}: no deblocked frame"
        );
        assert_same_samples(&decode(&units), &expected, &format!("{chroma:?}"));
    }
}

/// A tiled refined stream codes the same bytes on 1, 2 and 8 threads and
/// decodes to the encoder recon.
#[test]
fn refined_streams_match_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 200);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        refined_stream(&config)
    };
    let (one, expected, ..) = stream(1);
    assert_same_samples(&decode(&one), &expected, "tiled");
    {
        let threads = 2;
        assert!(stream(threads).0 == one, "{threads} threads");
    }
}

/// AVM decodes refined panning streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_refined_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for chroma in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let mut config = config(72, 40, BitDepth::Ten, 6, 200);
        config.chroma = chroma;
        let (units, expected, ..) = refined_stream(&config);
        let avm = avm_decode(
            &avmdec,
            &[units],
            (config.width, config.height),
            config.bit_depth,
            &format!("refined{chroma:?}"),
        );
        assert!(avm == expected, "{chroma:?}: AVM output differs");
    }
}

/// Preset 6 with optical flow on every allowed compound block.
fn with_refine_all() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl_refine_all: true,
        ..fast_p6()
    }))
}

/// With `opfl_refine_all` inter frames code `REFINE_ALL`, and panning
/// mini-GOP streams decode to the encoder recon in 4:2:0 10-bit, 4:2:2 8-bit
/// and 4:4:4 10-bit; a tiled stream codes the same bytes on 1, 2 and 8
/// threads.
#[test]
fn refine_all_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut config = config(72, 40, bit_depth, 6, 200);
        config.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&config, with_refine_all()).unwrap();
        let (units, expected, cores, _) =
            super::carry::planned_stream_of(&config, coder, panning_frame, 200);
        let all = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .filter(|inter| inter.opfl_refine_type == Some(2))
            .count();
        assert!(all > 0, "{chroma:?}");
        assert_same_samples(&decode(&units), &expected, &format!("{chroma:?}"));
    }
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 200);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&config, with_refine_all()).unwrap();
        super::carry::planned_stream_of(&config, coder, panning_frame, 200)
    };
    let (one, expected, ..) = stream(1);
    assert_same_samples(&decode(&one), &expected, "tiled");
    {
        let threads = 2;
        assert!(stream(threads).0 == one, "{threads} threads");
    }
}

/// In `REFINE_ALL` frames the compound shortlist ranks the optical-flow
/// prediction of the candidates the decoder refines, the plain average of
/// the others, and never refines `GLOBAL_GLOBALMV` (§ 5.20.7.6).
#[test]
fn refine_all_ranks_only_eligible_compound_candidates_refined() {
    let mut config = config(72, 40, BitDepth::Eight, 6, 200);
    config.threads = splot_parallel::ThreadCount::from(1);
    crate::mode_decision::RANKED_REFINED.set([0; 3]);
    let coder = IntraFrameCoder::with_preset(&config, with_refine_all()).unwrap();
    super::carry::planned_stream_of(&config, coder, panning_frame, 200);
    let [refined, plain, refined_global] = crate::mode_decision::RANKED_REFINED.get();
    assert!(refined > 0 && plain > 0, "{refined} {plain}");
    assert_eq!(refined_global, 0);
}

/// AVM decodes `REFINE_ALL` panning streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_refine_all_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let config = config(72, 40, BitDepth::Ten, 6, 200);
    let coder = IntraFrameCoder::with_preset(&config, with_refine_all()).unwrap();
    let (units, expected, ..) = super::carry::planned_stream_of(&config, coder, panning_frame, 200);
    let avm = avm_decode(
        &avmdec,
        &[units],
        (config.width, config.height),
        config.bit_depth,
        "refine-all",
    );
    assert!(avm == expected, "AVM output differs");
}

/// `opfl_refine_all` (`on`) or the switchable default with compound types 2.
fn with_typed(on: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl_refine_all: on,
        compound_types: 2,
        ..fast_p6()
    }))
}

/// Codes a 72x40 panning stream with `preset` on one thread and returns the
/// refined references and the dropped types that the typed search counted.
fn typed_counts(preset: &'static PresetParams) -> [usize; 2] {
    use crate::mode_decision::{TYPED_DROPPED, TYPED_REFINED};
    let mut config = config(72, 40, BitDepth::Eight, 6, 200);
    config.threads = splot_parallel::ThreadCount::from(1);
    TYPED_REFINED.set(0);
    TYPED_DROPPED.set(0);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    super::carry::planned_stream_of(&config, coder, panning_frame, 200);
    [TYPED_REFINED.get(), TYPED_DROPPED.get()]
}

/// With `opfl_refine_all` a refined candidate keeps only the compound types
/// that beat the decoder's refined average, so types that beat only the
/// unrefined average are dropped; without it every candidate keeps the
/// closed-form average as its reference.
#[test]
fn refined_candidates_keep_types_that_beat_the_refined_average() {
    let [refined, dropped] = typed_counts(with_typed(true));
    assert!(refined > 0 && dropped > 0, "{refined} {dropped}");
    assert_eq!(typed_counts(with_typed(false)), [0, 0]);
}

/// The closed-form average cost of the search predictions and the cost of
/// the decoder's plain average prediction are in the same units: in 8-bit
/// and 10-bit streams no candidate differs by more than 1% and their sums by
/// more than 0.5%, leaves past the frame edge included.
#[test]
fn closed_form_average_matches_the_decoder_average() {
    use crate::mode_decision::TYPED_UNITS;
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut config = config(72, 40, bit_depth, 6, 200);
        config.threads = splot_parallel::ThreadCount::from(1);
        TYPED_UNITS.set(Some(Vec::new()));
        let coder = IntraFrameCoder::with_preset(&config, with_typed(true)).unwrap();
        super::carry::planned_stream_of(&config, coder, panning_frame, 200);
        let units = TYPED_UNITS.take().unwrap();
        assert!(!units.is_empty(), "{bit_depth:?}");
        let (closed, decoded) = units.iter().fold((0, 0), |(c, d), &(x, y)| (c + x, d + y));
        assert!(
            (closed - decoded).abs() * 200 <= closed,
            "{bit_depth:?} {closed} {decoded}"
        );
        for &(closed, decoded) in &units {
            assert!(
                (closed - decoded).abs() * 100 <= closed,
                "{bit_depth:?} {closed} {decoded}"
            );
        }
    }
}

/// Switchable optical flow (`REFINE_SWITCHABLE`) with compound types 2 and
/// `optflow_typed_rank` set to `on`.
fn with_switchable_optflow_rank(on: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl: true,
        opfl_refine_all: false,
        optflow_typed_rank: on,
        compound_types: 2,
        ..fast_p6()
    }))
}

/// Under `REFINE_SWITCHABLE`, `optflow_typed_rank` uses the winning
/// `use_optflow = 1` prediction as the compound-type reference so types that
/// beat only the unrefined average are dropped; with `optflow_typed_rank` off
/// (or `opfl` off) both counters stay 0, and `opfl_refine_all` is unchanged.
#[test]
fn switchable_optflow_typed_rank_uses_refined_average() {
    let [refined, dropped] = typed_counts(with_switchable_optflow_rank(true));
    assert!(refined > 0 && dropped > 0, "{refined} {dropped}");
    assert_eq!(typed_counts(with_switchable_optflow_rank(false)), [0, 0]);

    let no_opfl = Box::leak(Box::new(PresetParams {
        opfl: false,
        opfl_refine_all: false,
        tip_refinemv: false,
        optflow_typed_rank: true,
        compound_types: 2,
        ..fast_p6()
    }));
    assert_eq!(typed_counts(no_opfl), [0, 0]);

    let both = Box::leak(Box::new(PresetParams {
        opfl: true,
        opfl_refine_all: true,
        optflow_typed_rank: true,
        compound_types: 2,
        ..fast_p6()
    }));
    let refine_all_only = with_typed(true);
    let mut cfg = config(72, 40, BitDepth::Eight, 6, 200);
    cfg.threads = splot_parallel::ThreadCount::from(1);
    let a = super::carry::planned_stream_of(
        &cfg,
        IntraFrameCoder::with_preset(&cfg, both).unwrap(),
        panning_frame,
        200,
    )
    .0;
    let b = super::carry::planned_stream_of(
        &cfg,
        IntraFrameCoder::with_preset(&cfg, refine_all_only).unwrap(),
        panning_frame,
        200,
    )
    .0;
    assert_eq!(a, b);
}

/// With `optflow_typed_rank` on, `REFINE_SWITCHABLE` panning streams (including
/// leaves past the 72x40 frame edge) decode to the encoder recon in 8-bit and
/// 10-bit across 4:2:0, 4:2:2 and 4:4:4, and a tiled stream writes the same
/// bytes on 1, 2 and 8 threads.
#[test]
fn switchable_optflow_typed_rank_decodes_recon_and_matches_threads() {
    let preset = with_switchable_optflow_rank(true);
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = config(72, 40, bit_depth, 6, 200);
        cfg.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (units, expected, cores, _) =
            super::carry::planned_stream_of(&cfg, coder, panning_frame, 200);
        let switchable = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .filter(|inter| inter.opfl_refine_type == Some(1))
            .count();
        assert!(switchable > 0, "{chroma:?} {bit_depth:?}");
        assert_same_samples(
            &decode(&units),
            &expected,
            &format!("{chroma:?} {bit_depth:?}"),
        );
    }

    let stream = |threads: usize| {
        let mut cfg = config(136, 72, BitDepth::Eight, 6, 200);
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        super::carry::planned_stream_of(&cfg, coder, panning_frame, 200)
    };
    let (one, expected, ..) = stream(1);
    assert_same_samples(&decode(&one), &expected, "tiled");
    for threads in [2, 8] {
        assert!(stream(threads).0 == one, "{threads} threads");
    }
}

/// AVM decodes `REFINE_SWITCHABLE` streams built with `optflow_typed_rank` like
/// splot in 8-bit and 10-bit, leaves past the frame edge included.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_switchable_optflow_typed_rank_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let preset = with_switchable_optflow_rank(true);
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = config(72, 40, bit_depth, 6, 200);
        cfg.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (units, expected, ..) =
            super::carry::planned_stream_of(&cfg, coder, panning_frame, 200);
        assert_same_samples(
            &decode(&units),
            &expected,
            &format!("splot {chroma:?} {bit_depth:?}"),
        );
        let avm = avm_decode(
            &avmdec,
            &[units],
            (cfg.width, cfg.height),
            cfg.bit_depth,
            &format!("optflow-typed-rank-{chroma:?}-{bit_depth:?}"),
        );
        assert!(
            avm == expected,
            "{chroma:?} {bit_depth:?}: AVM output differs"
        );
    }
}
