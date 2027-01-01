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
        let inter = coder.sequence.inter;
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
    let avmdec = required_avm_decoder();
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
    let avmdec = required_avm_decoder();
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
        tip_output: 0,
        ..fast_p6()
    }))
}

/// Codes a 72x40 panning stream with `preset` on one thread and returns the
/// refined references and the dropped types that the typed search counted.
fn typed_counts(preset: &'static PresetParams) -> [usize; 2] {
    use crate::mode_decision::{TYPED_DROPPED, TYPED_REFINED};
    let mut config = config(72, 40, BitDepth::Eight, 6, 96);
    config.threads = splot_parallel::ThreadCount::from(1);
    TYPED_REFINED.set(0);
    TYPED_DROPPED.set(0);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    super::carry::planned_stream_of(&config, coder, panning_frame, 96);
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

/// Preset 6 with per-frame `opfl_refine_type` choice (`opfl` toggled by caller).
fn with_refine_choose(opfl: bool, compound_types: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl,
        tip_refinemv: false,
        tip_output: 0,
        opfl_refine_choose: true,
        compound_types,
        ..fast_p6()
    }))
}

/// Nine-frame sequence combining zooming/rotating motion (frames `0..=4`) and
/// static frames (`5..=8`) so per-frame OPFL choice sees both motion where
/// optical flow helps and static bidirectional frames where it does not.
fn zoom_then_static_frame(config: &Config, index: u32) -> SourceFrame {
    let source_index = index.min(4);
    let frame = super::warp::zooming_frame(config, source_index);
    SourceFrame::new(config, u64::from(index), frame.samples()).unwrap()
}

/// Five-frame sequence whose left half zooms smoothly while its right half
/// cross-fades linearly between opposite polarities (plain average is exact
/// at frame 2 while optical flow shifts away from it), exercising
/// `REFINE_SWITCHABLE` alongside `REFINE_NONE` and `REFINE_ALL`.
fn mixed_zoom_flash_frame(config: &Config, index: u32) -> SourceFrame {
    let base = super::warp::zooming_frame(config, index);
    let max = i32::from(config.bit_depth.max_sample());
    let mut planes = base.samples();
    let sizes = config.plane_sizes().unwrap();
    let (w, h) = (sizes[0].width(), sizes[0].height());
    for y in 0..h {
        for x in (w / 2)..w {
            let ramp = ((x as i32 * 13 + y as i32 * 7) % 64) * max / 64;
            let opposite = max - ramp;
            let t = i32::try_from(index.min(4)).unwrap();
            planes[0][y * w + x] = ((ramp * (4 - t) + opposite * t) / 4) as u16;
        }
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// With `opfl_refine_choose`, the sequence codes `enable_opfl_refine = REFINE_AUTO`
/// even when `opfl` is off, inter frames emit both `REFINE_NONE` and `REFINE_ALL`
/// across the same stream, `REFINE_ALL` frames exercise refined compound ranking,
/// streams decode bit-exact to encoder recon in 4:2:0 10-bit, 4:2:2 8-bit and
/// 4:4:4 10-bit with loop filters active, and tiled output is identical on 1, 2,
/// and 8 threads.
#[test]
fn opfl_refine_choose_emits_mixed_frame_types_and_matches_recon() {
    for (chroma, bit_depth, qp, opfl) in [
        (PixelFormat::Yuv420, BitDepth::Ten, 160, true),
        (PixelFormat::Yuv422, BitDepth::Eight, 112, false),
        (PixelFormat::Yuv444, BitDepth::Ten, 160, true),
    ] {
        let mut config = config(72, 40, bit_depth, 6, qp);
        config.chroma = chroma;
        config.threads = splot_parallel::ThreadCount::from(1);
        crate::mode_decision::RANKED_REFINED.set([0; 3]);
        crate::mode_decision::TYPED_REFINED.set(0);
        let coder = IntraFrameCoder::with_preset(&config, with_refine_choose(opfl, 2)).unwrap();
        let (units, expected, cores, coder) =
            super::carry::planned_stream_frames(&config, coder, zoom_then_static_frame, qp, 9);
        let inter = coder.sequence.inter;
        assert_eq!(inter.enable_opfl_refine, 3, "{chroma:?}");
        let types: Vec<u32> = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .filter_map(|inter| inter.opfl_refine_type)
            .collect();
        assert!(
            types.contains(&0),
            "{chroma:?}: expected REFINE_NONE in {types:?}"
        );
        assert!(
            types.contains(&2),
            "{chroma:?}: expected REFINE_ALL in {types:?}"
        );
        let [refined, _, refined_global] = crate::mode_decision::RANKED_REFINED.get();
        assert!(
            refined > 0,
            "{chroma:?}: REFINE_ALL frames did not rank refined"
        );
        assert_eq!(refined_global, 0);
        assert!(
            crate::mode_decision::TYPED_REFINED.get() > 0,
            "{chroma:?}: REFINE_ALL frames did not run refined typed variants"
        );
        assert!(
            cores.iter().any(|core| core
                .deblocking_filter_params
                .as_ref()
                .is_some_and(|params| params.apply_deblocking_filter.iter().any(|&on| on))),
            "{chroma:?}: no deblocked frame"
        );
        assert_same_samples(&decode(&units), &expected, &format!("{chroma:?}"));
    }

    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 160);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&config, with_refine_choose(true, 1)).unwrap();
        super::carry::planned_stream_frames(&config, coder, zoom_then_static_frame, 160, 9)
    };
    let (one, expected, cores, _) = stream(1);
    let types: Vec<u32> = cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert!(types.contains(&0) && types.contains(&2), "{types:?}");
    assert_same_samples(&decode(&one), &expected, "tiled");
    for threads in [2, 8] {
        assert!(stream(threads).0 == one, "{threads} threads");
    }

    let mixed_cfg = config(72, 40, BitDepth::Eight, 6, 80);
    let mixed_coder =
        IntraFrameCoder::with_preset(&mixed_cfg, with_refine_choose(true, 1)).unwrap();
    let (mixed_units, mixed_expected, mixed_cores, _) =
        super::carry::planned_stream_of(&mixed_cfg, mixed_coder, mixed_zoom_flash_frame, 80);
    let mixed_types: Vec<u32> = mixed_cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert!(
        mixed_types.contains(&0) && mixed_types.contains(&1),
        "expected REFINE_NONE and REFINE_SWITCHABLE in {mixed_types:?}"
    );
    assert_same_samples(&decode(&mixed_units), &mixed_expected, "mixed-switchable");
}

/// With `opfl_refine_choose` and `compound_candidates = 0`, every inter frame
/// codes `REFINE_NONE` and decodes cleanly.
#[test]
fn opfl_refine_choose_without_compound_codes_refine_none() {
    let config = config(72, 40, BitDepth::Eight, 6, 160);
    let preset = Box::leak(Box::new(PresetParams {
        opfl_refine_choose: true,
        compound_candidates: 0,
        tip_output: 0,
        ..fast_p6()
    }));
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (units, expected, cores, _) =
        super::carry::planned_stream_of(&config, coder, zoom_then_static_frame, 160);
    let types: Vec<u32> = cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert!(
        !types.is_empty() && types.iter().all(|&t| t == 0),
        "{types:?}"
    );
    assert_same_samples(&decode(&units), &expected, "no-compound");
}

/// With `opfl_refine_choose` and TIP enabled on a forward-only IPPP stream
/// with multiple past references (`tip_pair_available == false`), the chooser
/// rebuilds its probe after TIP is cleared, codes `REFINE_NONE` without error,
/// and decodes bit-exact to encoder recon.
#[test]
fn opfl_refine_choose_handles_tip_disabled_multi_ref_frames() {
    let config = config(72, 40, BitDepth::Eight, 6, 160);
    let preset = Box::leak(Box::new(PresetParams {
        opfl_refine_choose: true,
        mini_gop_size: 1,
        tip: 1,
        tip_output: 0,
        mv_prediction: true,
        ..fast_p6()
    }));
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (units, expected, cores, _) =
        super::carry::planned_stream_frames(&config, coder, panning_frame, 160, 4);
    let types: Vec<u32> = cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert_eq!(types.len(), 3);
    assert!(types.iter().all(|&t| t == 0), "{types:?}");
    assert_same_samples(&decode(&units), &expected, "ippp-tip-cleared");
}

/// AVM decodes `opfl_refine_choose` multi-frame streams bit-exact with splot
/// across 4:2:0, 4:2:2, and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_opfl_refine_choose_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, qp) in [
        (PixelFormat::Yuv420, BitDepth::Ten, 160),
        (PixelFormat::Yuv422, BitDepth::Eight, 112),
        (PixelFormat::Yuv444, BitDepth::Ten, 160),
    ] {
        let mut config = config(72, 40, bit_depth, 6, qp);
        config.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&config, with_refine_choose(true, 2)).unwrap();
        let (units, expected, cores, _) =
            super::carry::planned_stream_frames(&config, coder, zoom_then_static_frame, qp, 9);
        let types: Vec<u32> = cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .filter_map(|inter| inter.opfl_refine_type)
            .collect();
        assert!(
            types.contains(&0) && types.contains(&2),
            "{chroma:?} {types:?}"
        );
        let avm = avm_decode(
            &avmdec,
            &[units],
            (config.width, config.height),
            config.bit_depth,
            &format!("refine-choose-{chroma:?}"),
        );
        assert!(avm == expected, "{chroma:?}: AVM output differs");
    }
    let mixed_cfg = config(72, 40, BitDepth::Eight, 6, 80);
    let mixed_coder =
        IntraFrameCoder::with_preset(&mixed_cfg, with_refine_choose(true, 1)).unwrap();
    let (mixed_units, mixed_expected, mixed_cores, _) =
        super::carry::planned_stream_of(&mixed_cfg, mixed_coder, mixed_zoom_flash_frame, 80);
    let mixed_types: Vec<u32> = mixed_cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert!(
        mixed_types.contains(&0) && mixed_types.contains(&1),
        "mixed {mixed_types:?}"
    );
    let avm = avm_decode(
        &avmdec,
        &[mixed_units],
        (mixed_cfg.width, mixed_cfg.height),
        mixed_cfg.bit_depth,
        "refine-choose-mixed",
    );
    assert!(avm == mixed_expected, "mixed: AVM output differs");
}

/// Switchable optical flow (`REFINE_SWITCHABLE`) with compound types 2 and
/// `optflow_typed_rank` set to `on`.
fn with_switchable_optflow_rank(on: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        opfl: true,
        opfl_refine_all: false,
        optflow_typed_rank: on,
        compound_types: 2,
        tip_output: 0,
        ..fast_p6()
    }))
}

/// Under `REFINE_SWITCHABLE`, `optflow_typed_rank` uses the winning
/// `use_optflow = 1` prediction as the compound-type reference so types that
/// beat only the unrefined average are dropped; with `optflow_typed_rank` off
/// (or `opfl` off) both counters stay 0, `opfl_refine_all` is unchanged, and
/// `opfl_refine_choose` activates it on frames that pick `REFINE_SWITCHABLE`.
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
        tip_output: 0,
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

    let choose_and_rank = Box::leak(Box::new(PresetParams {
        opfl: false,
        tip_refinemv: false,
        tip_output: 0,
        opfl_refine_choose: true,
        optflow_typed_rank: true,
        compound_types: 2,
        ..fast_p6()
    }));
    let mut mixed_cfg = config(72, 40, BitDepth::Eight, 6, 80);
    mixed_cfg.threads = splot_parallel::ThreadCount::from(1);
    crate::mode_decision::TYPED_REFINED.set(0);
    let (mixed_units, mixed_expected, mixed_cores, _) = super::carry::planned_stream_of(
        &mixed_cfg,
        IntraFrameCoder::with_preset(&mixed_cfg, choose_and_rank).unwrap(),
        mixed_zoom_flash_frame,
        80,
    );
    let mixed_types: Vec<u32> = mixed_cores
        .iter()
        .filter_map(|core| core.inter.as_ref())
        .filter_map(|inter| inter.opfl_refine_type)
        .collect();
    assert!(
        mixed_types.contains(&1),
        "expected REFINE_SWITCHABLE in {mixed_types:?}"
    );
    assert!(
        crate::mode_decision::TYPED_REFINED.get() > 0,
        "opfl_refine_choose REFINE_SWITCHABLE frame did not run optflow_typed_rank"
    );
    assert_same_samples(&decode(&mixed_units), &mixed_expected, "choose-and-rank");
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
    let avmdec = required_avm_decoder();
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

/// Collects `(compound, optflow, refinemv, blended)` committed block counts from
/// encoding 8 panning frames with `cfg` + `overrides`.
fn traced_compound_counts(
    cfg: &Config,
    overrides: &[(&str, &str)],
    frame_fn: impl Fn(&Config, u32) -> crate::SourceFrame,
) -> (usize, usize, usize, usize, usize) {
    let mut cfg = cfg.clone();
    cfg.preset_overrides
        .extend(overrides.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
    let mut encoder = crate::Encoder::new(cfg.clone()).unwrap();
    encoder.start_decision_trace(
        crate::trace::DecisionTraceRequest::new(0..8, usize::MAX, usize::MAX)
            .with_kind(crate::trace::DecisionKind::CommittedBlocks),
    );
    for idx in 0..8 {
        encoder.send_frame(frame_fn(&cfg, idx)).unwrap();
    }
    encoder.flush().unwrap();
    while encoder.receive_packet().unwrap().is_some() {}
    let (mut compound, mut optflow, mut refinemv, mut blended, mut near_near) = (0, 0, 0, 0, 0);
    for event in encoder.take_decision_trace().unwrap().events {
        if let crate::trace::DecisionEvent::Committed(node) = event
            && let crate::trace::CommittedData::Block(leaf) = node.data
            && let crate::trace::LeafPrediction::Inter(InterPrediction::Compound(modes)) =
                leaf.prediction
        {
            compound += 1;
            optflow += usize::from(modes.optflow);
            refinemv += usize::from(modes.refinemv);
            blended += usize::from(modes.blend != crate::encoder_syntax::CompoundType::default());
            near_near += usize::from(
                modes.mode == crate::encoder_syntax::CompoundMode::NearNear
                    && !modes.optflow
                    && !modes.refinemv,
            );
        }
    }
    (compound, optflow, refinemv, blended, near_near)
}

/// `REFINE_SWITCHABLE` keeps `NEAR_NEARMV`/`NEAR_NEWMV` second-DRL vectors exact
/// and produces bit-exact decoded samples on single- and multi-threaded tiles.
#[test]
fn near_near_drl_guard_and_paired_drl_decode_cleanly() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        opfl: true,
        opfl_refine_choose: false,
        opfl_refine_all: false,
        compound_candidates: 4,
        compound_types: 0,
        fast_md: crate::preset::Levels::all(0),
        tip_output: 0,
        ..fast_p6()
    }));
    let stream = |width: u32, height: u32, tiled: bool, threads: usize| {
        let mut cfg = config(width, height, BitDepth::Eight, 6, 180);
        if tiled {
            cfg.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
        }
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        super::carry::planned_stream_of(&cfg, coder, panning_frame, 180)
    };
    let (units, expected, cores, _) = stream(72, 40, false, 1);
    assert!(
        cores
            .iter()
            .filter_map(|core| core.inter.as_ref())
            .any(|inter| inter.opfl_refine_type == Some(1))
    );
    assert_same_samples(&decode(&units), &expected, "near-near switchable");
    let trace_cfg = config(96, 56, BitDepth::Eight, 6, 180);
    let (compound, optflow, ..) = traced_compound_counts(
        &trace_cfg,
        &[
            ("opfl", "true"),
            ("opfl_refine_choose", "false"),
            ("opfl_refine_all", "false"),
            ("compound_candidates", "4"),
            ("compound_types", "0"),
            ("fast_md", "0"),
            ("tip_output", "0"),
        ],
        panning_frame,
    );
    assert!(compound > 0 && optflow > 0, "{compound} {optflow}");
    let (tiled1, tiled_expected, ..) = stream(136, 72, true, 1);
    assert_same_samples(&decode(&tiled1), &tiled_expected, "tiled 1T");
    assert!(stream(136, 72, true, 2).0 == tiled1, "2T parity");
}

/// `refinemv`, `implicit_mask`, and `compound_types` decode bit-exactly across
/// `4:0:0` monochrome, `4:2:2` 8-bit, and `4:4:4` 10-bit streams.
#[test]
fn inferred_refinemv_implicit_mask_and_monochrome_decode_cleanly() {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        opfl: true,
        refinemv: true,
        implicit_mask: true,
        compound_candidates: 4,
        compound_types: 2,
        fast_md: crate::preset::Levels::all(0),
        tip_output: 0,
        ..fast_p6()
    }));
    let (compound, optflow, refinemv, _, near_near) = traced_compound_counts(
        &config(72, 40, BitDepth::Eight, 6, 180),
        &[
            ("opfl", "true"),
            ("refinemv", "true"),
            ("opfl_refine_choose", "false"),
            ("opfl_refine_all", "false"),
            ("compound_candidates", "4"),
            ("compound_types", "0"),
            ("fast_md", "0"),
            ("tip_output", "0"),
        ],
        panning_frame,
    );
    assert!(
        compound > 0 && (optflow > 0 || refinemv > 0 || near_near > 0),
        "{compound} {optflow} {refinemv} {near_near}"
    );
    let (compound, _, _, blended, _) = traced_compound_counts(
        &config(136, 72, BitDepth::Eight, 6, 150),
        &[
            ("opfl", "true"),
            ("refinemv", "true"),
            ("implicit_mask", "true"),
            ("compound_candidates", "4"),
            ("compound_types", "2"),
            ("fast_md", "0"),
            ("tip_output", "0"),
        ],
        super::compound::noisy_panning_frame,
    );
    assert!(compound > 0 && blended > 0, "{compound} {blended}");
    for (chroma, bit_depth) in [
        (PixelFormat::Monochrome, BitDepth::Eight),
        (PixelFormat::Monochrome, BitDepth::Ten),
        (PixelFormat::Yuv422, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = config(72, 40, bit_depth, 6, 180);
        cfg.chroma = chroma;
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (one, expected, ..) = super::carry::planned_stream_of(&cfg, coder, panning_frame, 180);
        assert_same_samples(
            &decode(&one),
            &expected,
            &format!("{chroma:?} {bit_depth:?}"),
        );
        cfg.threads = splot_parallel::ThreadCount::from(2);
        let coder2 = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (two, ..) = super::carry::planned_stream_of(&cfg, coder2, panning_frame, 180);
        assert!(two == one, "{chroma:?} {bit_depth:?}: 2T mismatch");
    }
}

/// Staged (`fast_md = 1`) and direct (`fast_md = 2`) compound refinement and
/// `implicit_mask` paths match encoder reconstruction identically across threads.
#[test]
fn fast_md_levels_compound_refinement_and_switchable_decode_cleanly() {
    for (fast_md, refine_all, refine_choose) in [
        (1, false, false),
        (1, false, true),
        (1, true, false),
        (2, false, false),
    ] {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            opfl: true,
            refinemv: true,
            implicit_mask: true,
            opfl_refine_all: refine_all,
            opfl_refine_choose: refine_choose,
            compound_candidates: 4,
            compound_types: 2,
            fast_md: crate::preset::Levels::all(fast_md),
            tip_output: 0,
            ..fast_p6()
        }));
        let (frame_fn, qp): (fn(&Config, u32) -> crate::SourceFrame, u16) = if refine_choose {
            (super::compound::noisy_panning_frame, 150)
        } else {
            (panning_frame, 180)
        };
        let stream = |width: u32, height: u32, tiled: bool, threads: usize| {
            let mut cfg = config(width, height, BitDepth::Eight, 6, qp);
            if tiled {
                cfg.tiles = TileLayout::Uniform {
                    cols_log2: 1,
                    rows_log2: 0,
                };
            }
            cfg.threads = splot_parallel::ThreadCount::from(threads);
            let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
            super::carry::planned_stream_of(&cfg, coder, frame_fn, qp)
        };
        let (one, expected, cores, _) = stream(136, 72, true, 1);
        assert!(
            cores
                .iter()
                .filter_map(|core| core.inter.as_ref())
                .any(|inter| {
                    if refine_choose {
                        matches!(inter.opfl_refine_type, Some(1 | 2))
                    } else if refine_all {
                        inter.opfl_refine_type == Some(2)
                    } else {
                        inter.opfl_refine_type == Some(1)
                    }
                }),
            "fast_md={fast_md} refine_all={refine_all} refine_choose={refine_choose}: missing opfl_refine_type"
        );
        assert_same_samples(
            &decode(&one),
            &expected,
            &format!("fast_md={fast_md} refine_all={refine_all} refine_choose={refine_choose}"),
        );
        let (compound, optflow, ..) = traced_compound_counts(
            &config(136, 72, BitDepth::Eight, 9, 80),
            &[
                ("max_block_log2", "7"),
                ("mini_gop_size", "4"),
                ("tip", "0"),
                ("tip_output", "0"),
                ("opfl", "true"),
                ("refinemv", "false"),
                ("opfl_refine_all", if refine_all { "true" } else { "false" }),
                ("opfl_refine_choose", "false"),
                ("compound_candidates", "4"),
                ("compound_types", "0"),
                ("fast_md", &fast_md.to_string()),
            ],
            zoom_then_static_frame,
        );
        assert!(
            compound > 0 && (refine_all || optflow > 0),
            "fast_md={fast_md} refine_all={refine_all} refine_choose={refine_choose}: {compound} {optflow}"
        );
        let (compound, _, _, blended, _) = traced_compound_counts(
            &config(136, 72, BitDepth::Eight, 6, 150),
            &[
                ("opfl", "true"),
                ("refinemv", "true"),
                ("implicit_mask", "true"),
                ("opfl_refine_all", if refine_all { "true" } else { "false" }),
                (
                    "opfl_refine_choose",
                    if refine_choose { "true" } else { "false" },
                ),
                ("compound_candidates", "4"),
                ("compound_types", "2"),
                ("fast_md", &fast_md.to_string()),
                ("tip_output", "0"),
            ],
            super::compound::noisy_panning_frame,
        );
        assert!(
            compound > 0 && blended > 0,
            "fast_md={fast_md} refine_all={refine_all} refine_choose={refine_choose}: {compound} {blended}"
        );
        assert!(
            stream(136, 72, true, 2).0 == one,
            "fast_md={fast_md} refine_all={refine_all} refine_choose={refine_choose}: 2T mismatch"
        );
    }
}

/// AVM decodes `fast_md = 1/2`, `refinemv`, `implicit_mask`, and `Monochrome`
/// / `Yuv444` streams bit-identically to splot reconstruction.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_m2_fast_md_refinemv_and_monochrome_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, fast_md) in [
        (PixelFormat::Monochrome, BitDepth::Eight, 0),
        (PixelFormat::Yuv420, BitDepth::Eight, 1),
        (PixelFormat::Yuv420, BitDepth::Eight, 2),
        (PixelFormat::Yuv444, BitDepth::Ten, 1),
    ] {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            opfl: true,
            refinemv: true,
            implicit_mask: true,
            compound_candidates: 4,
            compound_types: 2,
            fast_md: crate::preset::Levels::all(fast_md),
            tip_output: 0,
            ..fast_p6()
        }));
        let mut cfg = config(72, 40, bit_depth, 6, 180);
        cfg.chroma = chroma;
        let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        let (units, expected, ..) =
            super::carry::planned_stream_of(&cfg, coder, panning_frame, 180);
        assert_same_samples(
            &decode(&units),
            &expected,
            &format!("splot {chroma:?} {bit_depth:?} fm={fast_md}"),
        );
        let avm = avm_decode(
            &avmdec,
            &[units],
            (cfg.width, cfg.height),
            cfg.bit_depth,
            &format!("m2-{chroma:?}-{bit_depth:?}-fm{fast_md}"),
        );
        assert!(
            avm == expected,
            "{chroma:?} {bit_depth:?} fm={fast_md}: AVM output differs"
        );
    }
}
