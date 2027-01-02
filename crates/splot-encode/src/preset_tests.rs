// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::RngSeed;
use splot_recon::BitDepth;

use super::LeafRefine::Off;
use super::*;
use crate::test_support::{checked_stream, mixed_frames};
use crate::{Config, ContentClass, PixelFormat, RateControlMode};

/// `fast` is at most `slow` in every context.
fn at_most<T: PartialOrd + Copy>(fast: &Levels<T>, slow: &Levels<T>) -> bool {
    fast.values().iter().zip(slow.values()).all(|(f, s)| f <= s)
}

/// Fields without an assertion here have measured rows that are not monotone:
/// `pd_window`, `subpel_depth`, `eighth_pel_max_qindex`, and `inter_ddt`. A
/// slower row may omit `leaf_refine` where `fast_md` is `0`: after a full leaf
/// search the refinement gains nothing. Where only the slower row has `fast_md`
/// `0`, its `intra_modes` and `fast_partition` may search less: the full
/// decision at fewer candidates costs more than the fast one. A row with a
/// `guide_margin` codes each candidate in full, so its candidate limits may be
/// lower.
#[test]
fn every_field_is_monotone_from_slow_to_fast() {
    for pair in PRESETS.windows(2) {
        let (slow, fast) = (&pair[0], &pair[1]);
        let guided = slow.guide_margin != Levels::all(0);
        assert!(fast.max_block_log2 <= slow.max_block_log2);
        assert!(at_most(&slow.min_block_log2, &fast.min_block_log2));
        assert!(
            fast.min_block_log2
                .values()
                .iter()
                .all(|&m| m <= fast.max_block_log2)
        );
        let at_most_or_full = |low: &Levels<u8>, high: &Levels<u8>| {
            PresetContext::ALL.iter().all(|&at| {
                low.at(at) <= high.at(at) || (slow.fast_md.at(at) == 0 && fast.fast_md.at(at) > 0)
            })
        };
        assert!(at_most_or_full(&fast.intra_modes, &slow.intra_modes));
        assert!(guided || at_most(&fast.intra_gate, &slow.intra_gate));
        assert!(at_most(&slow.chroma_fast, &fast.chroma_fast));
        let (refined, full) = (slow.leaf_refine.values(), slow.fast_md.values());
        assert!(
            (0..refined.len())
                .all(|i| fast.leaf_refine.values()[i] == Off || refined[i] != Off || full[i] == 0)
        );
        assert!(at_most(&slow.estimate_residual, &fast.estimate_residual));
        assert!(fast.reference_layers <= slow.reference_layers);
        assert!(fast.tpl_pyramid <= slow.tpl_pyramid);
        assert!(at_most(
            &slow.partition_early_exit,
            &fast.partition_early_exit
        ));
        assert!(at_most(&slow.none_breakout, &fast.none_breakout));
        assert!(at_most(&slow.breakout_area, &fast.breakout_area));
        assert!(at_most(&slow.leaf_reuse, &fast.leaf_reuse));
        assert!(fast.sdp <= slow.sdp);
        assert!(fast.sdp_chroma_search <= slow.sdp_chroma_search);
        assert!(fast.extended_sdp <= slow.extended_sdp);
        assert!(fast.rdoq <= slow.rdoq);
        assert!(fast.rdoq_every_type <= slow.rdoq_every_type);
        assert!(fast.chroma_lambda_pct >= slow.chroma_lambda_pct);
        assert!(fast.lambda_pct >= slow.lambda_pct);
        assert!(fast.parity_hiding <= slow.parity_hiding);
        assert!(at_most(&fast.tcq, &slow.tcq));
        assert!(fast.tcq_search_trellis <= slow.tcq_search_trellis);
        assert!(fast.tcq_type_trellis <= slow.tcq_type_trellis);
        assert!(fast.tcq_search_trellis || !fast.tcq_type_trellis);
        assert!(fast.rdoq || !fast.rdoq_every_type);
        assert!(guided || at_most(&fast.full_trials, &slow.full_trials));
        let type_work = |p: &PresetParams, context| {
            let offered = crate::tx_choice::tx_type_candidates(p, context);
            match p.tx_type_model_keep.at(context) {
                0 => 3 * offered,
                keep => offered + 3 * offered.min(usize::from(keep)),
            }
        };
        assert!(
            guided
                || PresetContext::ALL
                    .iter()
                    .all(|&at| type_work(fast, at) <= type_work(slow, at))
        );
        assert!(fast.tx_eob_skip >= slow.tx_eob_skip);
        assert!(at_most(
            &fast.tx_partition_search,
            &slow.tx_partition_search
        ));
        assert!(at_most(&fast.motion_range, &slow.motion_range));
        assert!(fast.hme_range <= slow.hme_range && fast.me_range <= slow.me_range);
        assert!(slow.me_seeds == 0 || fast.me_seeds >= slow.me_seeds);
        assert!(at_most(&fast.newmv_ref_margin, &slow.newmv_ref_margin));
        assert!(at_most(&fast.light_leaf, &slow.light_leaf));
        assert!(at_most(
            &slow.skip_early_breakout,
            &fast.skip_early_breakout
        ));
        assert!(slow.compound_skip_sad == 0 || fast.compound_skip_sad >= slow.compound_skip_sad);
        assert!(
            slow.hme_ref_prune == 0
                || (fast.hme_ref_prune > 0 && fast.hme_ref_prune <= slow.hme_ref_prune)
        );
        assert!(at_most(&slow.fast_me, &fast.fast_me));
        assert!(fast.loop_filter_search <= slow.loop_filter_search);
        assert!(at_most(&slow.fast_filter_search, &fast.fast_filter_search));
        assert!(fast.mini_gop_size <= slow.mini_gop_size);
        assert!(fast.bitrate_mini_gop_size <= slow.bitrate_mini_gop_size);
        assert!(fast.lookahead_frames <= slow.lookahead_frames);
        assert!(fast.tpl_delta_q <= slow.tpl_delta_q);
        assert!(fast.xpsnr_aq <= slow.xpsnr_aq);
        assert!(fast.segmentation <= slow.segmentation);
        assert!(at_most(&fast.tf_frames, &slow.tf_frames));
        assert!(guided || fast.compound_candidates <= slow.compound_candidates);
        assert!(fast.compound_refs <= slow.compound_refs);
        assert!(fast.jmvd_scales <= slow.jmvd_scales);
        assert!(fast.same_ref_modes <= slow.same_ref_modes);
        assert!(fast.compound_amvd <= slow.compound_amvd);
        assert!(fast.tip_amvd <= slow.tip_amvd);
        assert!(fast.drl_reorder_always <= slow.drl_reorder_always);
        assert!(fast.mv_traj <= slow.mv_traj);
        assert!(
            fast.mvd_tools
                .iter()
                .zip(slow.mvd_tools)
                .all(|(&f, s)| f <= s)
        );
        assert!(fast.interp_filter_search <= slow.interp_filter_search);
        assert!(fast.warp_interintra <= slow.warp_interintra);
        assert!(fast.compound_local_warp <= slow.compound_local_warp);
        assert!(fast.cdf_carry <= slow.cdf_carry);
        assert!(fast.mv_prediction <= slow.mv_prediction);
        assert!(fast.drl_bits <= slow.drl_bits);
        assert!(fast.ext_partitions <= slow.ext_partitions);
        assert!(fast.ext_three_way_margin <= slow.ext_three_way_margin);
        assert!(fast.ext_four_way_margin <= slow.ext_four_way_margin);
        assert!(fast.pd0_leaf_bits >= slow.pd0_leaf_bits);
        assert!(at_most(&slow.hme_depth_floor, &fast.hme_depth_floor));
        assert!(at_most_or_full(&slow.fast_partition, &fast.fast_partition));
        assert!(fast.ref_intra_margin <= slow.ref_intra_margin);
        assert!(fast.ref_intra_refresh >= slow.ref_intra_refresh);
        assert!(fast.ccso_candidates <= slow.ccso_candidates);
        assert!(fast.ccso_bo_band_log2 <= slow.ccso_bo_band_log2);
        assert!(fast.ccso_bo_all_scales <= slow.ccso_bo_all_scales);
        assert!(fast.ccso_reuse <= slow.ccso_reuse);
        assert!(fast.wiener_ns <= slow.wiener_ns);
        assert!(fast.wiener_ns_chroma <= slow.wiener_ns_chroma);
        assert!(fast.wiener_ns_classes <= slow.wiener_ns_classes);
        assert!(fast.wiener_ns_all_refs <= slow.wiener_ns_all_refs);
        assert!(fast.lr_unit_sizes <= slow.lr_unit_sizes);
        assert!(fast.lr_chroma_unit_sizes <= slow.lr_chroma_unit_sizes);
        assert!(fast.mrl_trials <= slow.mrl_trials);
        assert!(fast.mrl_modes <= slow.mrl_modes);
        assert!(fast.intra_ist_trials <= slow.intra_ist_trials);
        assert!(fast.intra_ist_mode_trials <= slow.intra_ist_mode_trials);
        assert!(fast.cctx <= slow.cctx);
        assert!(fast.cctx_candidates <= slow.cctx_candidates);
        assert!(fast.mhccp <= slow.mhccp);
        assert!(fast.fsc <= slow.fsc);
        assert!(fast.palette <= slow.palette);
        assert!(fast.intrabc <= slow.intrabc);
        assert!(fast.integer_mv <= slow.integer_mv);
        assert!(fast.cfl_filter <= slow.cfl_filter);
        assert!(fast.cfl_zero_alpha <= slow.cfl_zero_alpha);
        assert!(fast.cfl_rdo <= slow.cfl_rdo);
        assert!(fast.dip <= slow.dip);
        assert!(fast.dip_trials <= slow.dip_trials);
        assert!(fast.intra_rate_rank <= slow.intra_rate_rank);
        assert!(fast.large_inter <= slow.large_inter);
        assert!(fast.gdf_candidates <= slow.gdf_candidates);
        assert!(fast.cdef_strengths <= slow.cdef_strengths);
        assert!(fast.cdef_pairs <= slow.cdef_pairs);
        assert!(fast.cdef_damping_search <= slow.cdef_damping_search);
        assert!(fast.cdef_refine <= slow.cdef_refine);
        assert!(fast.cdef_on_skip <= slow.cdef_on_skip);
        assert!(fast.deblock_luma_split <= slow.deblock_luma_split);
        assert!(fast.deblock_rd <= slow.deblock_rd);
        assert!(fast.deblock_offset_bits <= slow.deblock_offset_bits);
        assert!(fast.df_sub_pu <= slow.df_sub_pu);
        assert!(fast.inter_ist_trials <= slow.inter_ist_trials);
        assert!(fast.quant_matrices <= slow.quant_matrices);
        assert!(fast.qm_tuning <= slow.qm_tuning);
        assert!(fast.qm_rdo_alpha <= slow.qm_rdo_alpha);
        assert!(fast.tip <= slow.tip);
        assert!(fast.opfl <= slow.opfl);
        assert!(fast.opfl_refine_choose <= slow.opfl_refine_choose);
        assert!(fast.optflow_typed_rank <= slow.optflow_typed_rank);
        assert!(fast.refinemv <= slow.refinemv);
        assert!(fast.tip_refinemv <= slow.tip_refinemv);
        assert!(fast.warp <= slow.warp);
        assert!(fast.global_motion <= slow.global_motion);
        assert!(fast.global_motion_predict <= slow.global_motion_predict);
        assert!(fast.compound_types <= slow.compound_types);
        assert!(fast.implicit_mask <= slow.implicit_mask);
        assert!(fast.interintra <= slow.interintra);
        assert!(fast.interintra_search <= slow.interintra_search);
        assert!(fast.bawp <= slow.bawp);
        assert!(fast.bawp_search <= slow.bawp_search);
        assert!(fast.tip_newmv <= slow.tip_newmv);
        assert!(fast.wavefront >= slow.wavefront);
        assert!(fast.auto_tiles >= slow.auto_tiles);
        assert!(fast.cdf_avg_across_tiles >= slow.cdf_avg_across_tiles);
        assert!(
            guided
                || fast
                    .mds0_budgets
                    .values()
                    .as_flattened()
                    .iter()
                    .zip(slow.mds0_budgets.values().as_flattened())
                    .all(|(f, s)| f <= s)
        );
        assert!(fast.opfl <= slow.opfl);
        assert!(fast.tip_refinemv <= slow.tip_refinemv);
        assert!(fast.layer_records <= slow.layer_records);
        assert!(
            fast.inter_tx_split == 0
                || (slow.inter_tx_split != 0 && fast.inter_tx_split >= slow.inter_tx_split)
        );
    }
    for params in PRESETS {
        assert!((1..=32).contains(&params.mini_gop_size));
        assert!(params.bitrate_mini_gop_size <= params.mini_gop_size);
        assert!(params.lookahead_frames >= params.mini_gop_size);
        assert!((1..=5).contains(&params.drl_bits));
    }
}

/// The measured placement of the interpolation filter search across natural and
/// screen rows.
#[test]
fn interp_filter_search_placement() {
    const NATURAL: [u8; 11] = [2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1];
    for (p, params) in PRESETS.iter().enumerate() {
        assert_eq!(params.interp_filter_search, NATURAL[p]);
        assert_eq!(SCREEN_PRESETS[p].interp_filter_search, u8::from(p <= 1));
    }
}

/// The measured placement of IST (`p0` to `p9` intra, `p0` to `p8` inter,
/// not in screen rows) and inter DDT (`p0` to `p6`).
#[test]
fn ist_and_ddt_placement() {
    for (p, params) in PRESETS.iter().enumerate() {
        assert_eq!(params.inter_ist_trials > 0, p <= 8);
        assert_eq!(params.intra_ist_trials > 0, p <= 9);
        let screen = &SCREEN_PRESETS[p];
        assert_eq!(
            (
                screen.intra_ist_trials,
                screen.intra_ist_mode_trials,
                screen.inter_ist_trials,
            ),
            (0, 0, 0)
        );
        assert_eq!(params.inter_ddt, p <= 6);
    }
}

#[test]
fn screen_presets_transform_fields_are_monotone() {
    let type_work = |p: &PresetParams, context| {
        let offered = crate::tx_choice::tx_type_candidates(p, context);
        match p.tx_type_model_keep.at(context) {
            0 => 3 * offered,
            keep => offered + 3 * offered.min(usize::from(keep)),
        }
    };
    for pair in SCREEN_PRESETS.windows(2) {
        let (slow, fast) = (&pair[0], &pair[1]);
        assert!(
            PresetContext::ALL
                .iter()
                .all(|&at| type_work(fast, at) <= type_work(slow, at))
        );
        assert!(fast.intra_ist_trials <= slow.intra_ist_trials);
        assert!(fast.intra_ist_mode_trials <= slow.intra_ist_mode_trials);
        assert!(fast.inter_ist_trials <= slow.inter_ist_trials);
        assert!(fast.cctx <= slow.cctx);
        assert!(fast.cctx_candidates <= slow.cctx_candidates);
        assert!(fast.tx_eob_skip >= slow.tx_eob_skip);
        assert!(at_most(
            &fast.tx_partition_search,
            &slow.tx_partition_search
        ));
        assert!(
            fast.inter_tx_split == 0
                || (slow.inter_tx_split != 0 && fast.inter_tx_split >= slow.inter_tx_split)
        );
        assert!(fast.reduced_tx_part_set >= slow.reduced_tx_part_set);
    }
    for params in &SCREEN_PRESETS[7..=10] {
        assert_eq!(params.tx_eob_skip, 3);
    }
    for (i, params) in SCREEN_PRESETS.iter().enumerate() {
        assert!(!params.idtx_intra);
        assert_eq!(params.parity_hiding, i < 8);
    }
}

/// The measured placement of the MVD tools: `[true; 3]` at p0-p3,
/// `[false, true, true]` at p4-p5, and off in p6-p10.
#[test]
fn mvd_tools_placement() {
    for (p, params) in PRESETS.iter().enumerate() {
        let expected = match p {
            0..=3 => [true, true, true],
            4..=5 => [false, true, true],
            _ => [false, false, false],
        };
        assert_eq!(params.mvd_tools, expected);
    }
}

/// A tool that adds a symbol to each block of its kind is on only in the rows
/// that search it on some inter frame (`fast_md <= 1`), and the fast rows try
/// no pair of equal references.
#[test]
fn tools_with_a_symbol_per_block_are_searched() {
    for (p, (natural, screen)) in PRESETS.iter().zip(&SCREEN_PRESETS).enumerate() {
        assert_eq!(natural.searches_same_ref_pairs(), p <= 4);
        assert_eq!(screen.searches_same_ref_pairs(), p <= 9);
        for params in [natural, screen] {
            let searches_mvd = PresetContext::ALL
                .iter()
                .any(|&at| at.frame != FrameKind::Key && params.fast_md.at(at) <= 1);
            assert!(searches_mvd || params.mvd_tools == [false; 3]);
        }
    }
}

/// Current p0 tool placement and the screen preset extended SDP reset.
#[test]
fn p0_tool_placement_and_screen_extended_sdp_reset() {
    let p0 = &PRESETS[0];
    assert_eq!(
        (
            p0.ext_partitions,
            p0.ext_three_way_margin,
            p0.ext_four_way_margin,
            p0.sdp_chroma_search,
            p0.extended_sdp,
            p0.compound_candidates,
            p0.compound_refs,
        ),
        (0, 8, 4, 2, 1, 6, 5)
    );
    assert_eq!(
        (
            p0.chroma_lambda_pct,
            p0.cctx_candidates,
            p0.u_delta_q,
            p0.v_delta_q,
        ),
        (58, 6, -3, -3)
    );
    assert_eq!(p0.tx_type_model_keep, Levels::by_frame([6, 6, 4, 4]));
    assert_eq!(p0.guide_margin, Levels::by_frame([100, 50, 15, 0]));
    assert_eq!(p0.intra_modes, Levels::by_frame([13, 13, 12, 12]));
    assert_eq!(p0.full_trials, Levels::by_frame([6, 4, 4, 4]));
    assert_eq!(
        (p0.cfl_zero_alpha, p0.mhccp, p0.dip, p0.dip_trials),
        (true, true, true, 4)
    );
    assert_eq!(
        (
            p0.intra_ist_trials,
            p0.intra_ist_mode_trials,
            p0.inter_ist_trials,
            p0.inter_ddt,
        ),
        (12, 4, 3, true)
    );
    assert_eq!(
        (
            p0.jmvd_scales,
            p0.warp_interintra,
            p0.compound_local_warp,
            p0.drl_bits,
            p0.drl_reorder_always,
            p0.mv_traj,
            p0.primary_ref_choose,
        ),
        (5, 3, true, 5, true, true, true)
    );
    assert_eq!(
        (
            p0.tip_output_search,
            p0.opfl_refine_all,
            p0.global_motion,
            p0.global_motion_predict,
            p0.interintra,
            p0.interintra_search,
            p0.bawp_search,
            p0.tip_newmv,
        ),
        (2, false, 2, true, true, 1, 2, true)
    );
    assert_eq!(
        (
            p0.ccso_reuse,
            p0.lr_unit_sizes,
            p0.lr_chroma_unit_sizes,
            p0.wiener_ns_all_refs,
            p0.cdef_pairs,
            p0.cdef_damping_search,
            p0.cdef_on_skip,
            p0.df_sub_pu,
        ),
        (2, 4, 4, true, 64, true, true, true)
    );
    for (i, row) in SCREEN_PRESETS.iter().enumerate() {
        let expected_sdp_chroma = if i < 3 { 2 } else { u8::from(i <= 7) };
        assert_eq!(row.sdp_chroma_search, expected_sdp_chroma);
        assert_eq!(row.extended_sdp, u8::from(i <= 3));
        assert_eq!(
            (
                row.max_block_log2,
                row.sb256_min_height,
                row.ext_partitions,
                row.ext_three_way_margin,
                row.ext_four_way_margin,
            ),
            (6, 720, u8::from(i < 4), if i < 4 { 4 } else { 0 }, 0)
        );
        assert!(!row.cdef_damping_search && !row.cdef_on_skip && !row.wiener_ns_all_refs);
        assert_eq!(row.tip_output_search, 0);
        assert!(
            !row.tip_explicit_qp
                && !row.tip_hole_fill
                && !row.tip_hole_fill_choose
                && !row.tip_newmv
        );
    }
    for (i, row) in PRESETS.iter().enumerate() {
        assert_eq!(row.tip, u8::from(i <= 2) + u8::from(i < 10));
        assert_eq!(row.tip_output_search, u8::from(i <= 1) + u8::from(i <= 5));
        assert!(!row.tip_explicit_qp);
        assert_eq!(row.tip_hole_fill_choose, i <= 1);
        assert_eq!(row.tip_newmv, i <= 2);
    }
}

#[test]
fn set_overrides_one_field() -> core::result::Result<(), PresetError> {
    let mut params = PRESETS[6];
    params.set("gdf_candidates", "4")?;
    params.set("rdoq", "false")?;
    params.set("tcq", "true")?;
    params.set("intra_modes", "5,4,3,2")?;
    params.set("mvd_tools", "1,0,true")?;
    params.set("motion_range", "48,48,32,24")?;
    params.set("mds0_budgets", "4,2,2/4,2,2/2,1,1/2,1,1")?;
    params.set("pd_window", "3")?;
    params.set("hme_depth_floor", "4")?;
    params.set("fast_partition", "2")?;
    params.set("hme_ref_prune", "4")?;
    params.set("skip_early_breakout", "0,2,4,8")?;
    params.set("fast_md", "0,1,2,2")?;
    params.set("leaf_refine", "1,true,2,false")?;
    params.set("tpl_pyramid", "0")?;
    let expected = PresetParams {
        gdf_candidates: 4,
        rdoq: false,
        tcq: Levels::all(true),
        intra_modes: Levels::by_frame([5, 4, 3, 2]),
        mvd_tools: [true, false, true],
        motion_range: Levels::by_frame([48, 48, 32, 24]),
        mds0_budgets: Levels::by_frame([[4, 2, 2], [4, 2, 2], [2, 1, 1], [2, 1, 1]]),
        pd_window: Levels::all(3),
        hme_depth_floor: Levels::all(4),
        fast_partition: Levels::all(2),
        hme_ref_prune: 4,
        skip_early_breakout: Levels::by_frame([0, 2, 4, 8]),
        fast_md: Levels::by_frame([0, 1, 2, 2]),
        leaf_refine: Levels::by_frame([LeafRefine::All, LeafRefine::All, LeafRefine::Splits, Off]),
        tpl_pyramid: false,
        ..PRESETS[6]
    };
    assert_eq!(params, expected);
    Ok(())
}

#[test]
fn fast_decode_and_gdf_unit_sb_resolution() {
    use crate::ContentClass;
    for content in [ContentClass::Auto, ContentClass::Screen] {
        for p in 0..=10u8 {
            let mut cfg = Config::new(64, 64);
            cfg.preset = Preset::new(p).unwrap();
            cfg.content_class = content;
            cfg.fast_decode = true;
            let resolved = cfg.resolve().unwrap();
            assert!(!resolved.normal.params.gdf_unit_sb, "preset={p}");
            if let Some(screen) = resolved.screen {
                assert!(!screen.params.gdf_unit_sb, "screen preset={p}");
            }
        }
    }
    let mut invalid = Config::new(64, 64);
    invalid.preset_overrides = vec![
        ("gdf_candidates".into(), "0".into()),
        ("gdf_unit_sb".into(), "1".into()),
    ];
    assert!(invalid.validate().is_err());
}

#[test]
fn set_rejects_unknown_fields_and_bad_values() {
    let mut params = PRESETS[6];
    let unknown = PresetError::UnknownField { name: "gdf".into() };
    assert_eq!(params.set("gdf", "4"), Err(unknown.clone()));
    let message = unknown.to_string();
    assert!(
        PresetParams::FIELDS
            .iter()
            .all(|field| message.contains(field))
    );
    for (field, value) in [
        ("gdf_candidates", "256"),
        ("gdf_candidates", "-1"),
        ("hme_ref_prune", "256"),
        ("hme_ref_prune", "-1"),
        ("hme_depth_floor", "256"),
        ("hme_depth_floor", "-1"),
        ("hme_depth_floor", "1,2"),
        ("fast_partition", "256"),
        ("fast_partition", "-1"),
        ("fast_partition", "1,2"),
        ("skip_early_breakout", "256"),
        ("skip_early_breakout", "-1"),
        ("skip_early_breakout", "1,2"),
        ("fast_md", "256"),
        ("fast_md", "-1"),
        ("fast_md", "1,2"),
        ("tpl_pyramid", "2"),
        ("motion_range", "65536"),
        ("rdoq", "2"),
        ("full_trials", "true"),
        ("leaf_refine", "3"),
        ("rdoq", "yes"),
        ("tcq", "base"),
        ("tcq", "1,1"),
        ("intra_modes", "1,2,3,4,5"),
        ("mvd_tools", "1,0"),
        ("mvd_tools", "1,0,1,1"),
        ("mds0_budgets", "4,2,2/2,1,1"),
        ("mds0_budgets", "4,2,2,1"),
        ("motion_range", "48,32"),
    ] {
        assert!(
            matches!(
                params.set(field, value),
                Err(PresetError::InvalidValue { .. })
            ),
            "{field}={value}"
        );
    }
    assert_eq!(params, PRESETS[6]);
}

/// Each context axis splits where its type documents.
#[test]
fn contexts_classify_frames() {
    assert_eq!(ResolutionClass::of(854, 480), ResolutionClass::Sd);
    assert_eq!(ResolutionClass::of(1280, 720), ResolutionClass::Hd);
    assert_eq!(ResolutionClass::of(1920, 1088), ResolutionClass::Hd);
    assert_eq!(ResolutionClass::of(2048, 1088), ResolutionClass::Uhd);
    assert_eq!(FrameKind::of(true, 0, 0xff), FrameKind::Key);
    assert_eq!(FrameKind::of(false, 0, 1), FrameKind::Base);
    assert_eq!(FrameKind::of(false, 0, 0), FrameKind::Base);
    assert_eq!(FrameKind::of(false, 1, 2), FrameKind::Mid);
    assert_eq!(FrameKind::of(false, 2, 0), FrameKind::Leaf);
    assert_eq!(CoeffLevel::of(104), CoeffLevel::High);
    assert_eq!(CoeffLevel::of(105), CoeffLevel::Normal);
    assert_eq!(CoeffLevel::of(193), CoeffLevel::Low);
    let mut values = [0u8; 36];
    for (i, value) in values.iter_mut().enumerate() {
        *value = i as u8;
    }
    let levels = Levels(values);
    let context = PresetContext {
        resolution: ResolutionClass::Uhd,
        frame: FrameKind::Mid,
        coeff: CoeffLevel::Low,
    };
    assert_eq!(levels.at(context), 2 * 9 + 2 * 3);
    assert_eq!(Levels::by_frame([1, 2, 3, 4]).at(context), 3);
    let split = frames_sd([[1; 11]; 4], [[2; 11]; 4])[5];
    assert_eq!(split.at(context), 1);
    let sd = PresetContext {
        resolution: ResolutionClass::Sd,
        ..context
    };
    assert_eq!(split.at(sd), 2);
    let split = frames_high([[1; 11]; 4], [[2; 11]; 4])[5];
    assert_eq!(split.at(sd), 1);
    let high = PresetContext {
        coeff: CoeffLevel::High,
        ..context
    };
    assert_eq!(split.at(high), 2);
}

#[test]
fn every_row_passes_validate() {
    for params in PRESETS.iter().chain(&SCREEN_PRESETS) {
        assert_eq!(params.validate(), Ok(()));
    }
}

#[test]
fn screen_presets_enable_screen_intrabc_and_lossless_tools_monotonically() {
    for (p, params) in PRESETS.iter().enumerate() {
        assert_eq!((params.intrabc, params.intrabc_local), (p == 0, p == 0));
        assert_eq!(
            (params.intrabc_small, params.intrabc_subpel),
            (p == 0, p == 0)
        );
        assert_eq!(
            (params.intrabc_inter, params.intrabc_morph),
            (false, p == 0)
        );
        assert_eq!(params.intrabc_drl, if p == 0 { 2 } else { 0 });
        assert_eq!(params.lossless_dpcm, p <= 6);
        assert!(!params.lossless_palette && !params.lossless_intrabc);
        assert_eq!((params.lossless_inter_tx, params.lossless_fsc), (0, 0));
    }
    for pair in PRESETS.windows(2) {
        let (slow, fast) = (&pair[0], &pair[1]);
        assert!(fast.lossless_dpcm <= slow.lossless_dpcm);
        assert!(fast.lossless_inter_tx <= slow.lossless_inter_tx);
    }
    for (i, params) in SCREEN_PRESETS.iter().enumerate() {
        assert!(params.intrabc_local && params.intrabc_inter && params.intrabc_small);
        assert_eq!(params.intrabc_drl, 2);
        assert_eq!(params.intrabc_subpel, i <= 6);
        assert_eq!(params.intrabc_morph, i <= 4);
        assert_eq!(params.palette_rdo, i <= 7);
        assert!(params.lossless_dpcm && params.lossless_palette && params.lossless_intrabc);
        assert_eq!((params.lossless_inter_tx, params.lossless_fsc), (2, 2));
        assert_eq!(params.tf_frames.values(), &[0; 36], "text is not filtered");
    }
    for pair in SCREEN_PRESETS.windows(2) {
        let (slow, fast) = (&pair[0], &pair[1]);
        assert!(fast.bawp <= slow.bawp);
        assert!(fast.bawp_search <= slow.bawp_search);
        assert!(fast.intrabc_local <= slow.intrabc_local);
        assert!(fast.intrabc_inter <= slow.intrabc_inter);
        assert!(fast.intrabc_drl <= slow.intrabc_drl);
        assert!(fast.intrabc_small <= slow.intrabc_small);
        assert!(fast.intrabc_subpel <= slow.intrabc_subpel);
        assert!(fast.intrabc_morph <= slow.intrabc_morph);
        assert!(fast.palette_rdo <= slow.palette_rdo);
        assert!(fast.lossless_dpcm <= slow.lossless_dpcm);
        assert!(fast.lossless_inter_tx <= slow.lossless_inter_tx);
        assert!(fast.lossless_fsc <= slow.lossless_fsc);
        assert!(fast.lossless_palette <= slow.lossless_palette);
        assert!(fast.lossless_intrabc <= slow.lossless_intrabc);
    }
}

/// Screen content keeps the full mode decision and lookahead search up to p9.
#[test]
fn screen_rows_up_to_p9_keep_the_full_search() {
    for params in &SCREEN_PRESETS[..=9] {
        assert_eq!(params.fast_md, Levels::all(0));
        assert_eq!(params.intra_gate, Levels::all(255));
        assert_eq!(params.chroma_fast, Levels::all(false));
        assert_eq!(params.estimate_residual, Levels::all(false));
        assert_eq!(params.hme_depth_floor, Levels::all(0));
    }
    assert!(SCREEN_PRESETS.iter().all(|row| row.ref_intra_margin == 255));
    assert!(
        SCREEN_PRESETS
            .iter()
            .all(|row| row.quant_matrices == 0 && row.qm_tuning == 0 && row.qm_rdo_alpha == 0)
    );
}

#[test]
fn disabling_intrabc_local_respects_the_content_class_and_explicit_inter_override() {
    let config_with = |overrides: &[(&str, &str)]| {
        let mut config = Config::new(64, 32);
        config.preset_overrides = overrides
            .iter()
            .map(|&(field, value)| (field.into(), value.into()))
            .collect();
        config
    };

    let mut natural = config_with(&[("intrabc_local", "0")]);
    natural.content_class = ContentClass::Natural;
    let resolved = natural.resolve().unwrap();
    assert!(!resolved.normal.params.intrabc_local);
    assert!(resolved.screen.is_none());

    let local_off = config_with(&[("intrabc_local", "0")]);
    let resolved = local_off.resolve().unwrap();
    let screen = resolved.screen.unwrap();
    assert!(!screen.params.intrabc_local);
    assert!(!screen.params.intrabc_inter);

    let explicit_conflict = config_with(&[("intrabc_local", "0"), ("intrabc_inter", "1")]);
    assert!(matches!(
        explicit_conflict.validate(),
        Err(crate::Error::Preset(err))
            if matches!(*err, PresetError::OutOfRange { field: "intrabc_inter", .. })
    ));
}

#[test]
fn validate_rejects_unsupported_ranges() {
    for (overrides, field) in [
        (
            &[("min_block_log2", "7"), ("max_block_log2", "6")][..],
            "min_block_log2",
        ),
        (&[("max_block_log2", "9")], "max_block_log2"),
        (&[("sb256_min_height", "63")], "sb256_min_height"),
        (&[("drl_bits", "6")], "drl_bits"),
        (&[("intra_ist_trials", "13")], "intra_ist_trials"),
        (&[("inter_ist_trials", "4")], "inter_ist_trials"),
        (&[("cctx_candidates", "0")], "cctx_candidates"),
        (&[("cctx_candidates", "7")], "cctx_candidates"),
        (&[("lossless_fsc", "3")], "lossless_fsc"),
        (&[("drl_bits", "0")], "drl_bits"),
        (&[("lookahead_frames", "3")], "lookahead_frames"),
        (&[("mini_gop_size", "0")], "mini_gop_size"),
        (&[("mini_gop_size", "33")], "mini_gop_size"),
        (&[("bitrate_mini_gop_size", "0")], "bitrate_mini_gop_size"),
        (&[("bitrate_mini_gop_size", "9")], "bitrate_mini_gop_size"),
        (&[("intra_modes", "0")], "intra_modes"),
        (&[("mds0_budgets", "4,0,2")], "mds0_budgets"),
        (&[("intra_modes", "3,3,0,3")], "intra_modes"),
        (&[("tf_frames", "9")], "tf_frames"),
        (&[("gdf_candidates", "17")], "gdf_candidates"),
        (&[("xpsnr_aq", "201")], "xpsnr_aq"),
        (&[("segmentation", "3")], "segmentation"),
        (&[("segmentation", "1"), ("xpsnr_aq", "0")], "segmentation"),
        (&[("chroma_lambda_pct", "24")], "chroma_lambda_pct"),
        (&[("chroma_lambda_pct", "201")], "chroma_lambda_pct"),
        (&[("lambda_pct", "24")], "lambda_pct"),
        (&[("lambda_pct", "201")], "lambda_pct"),
        (&[("tx_eob_skip", "4")], "tx_eob_skip"),
        (&[("fast_filter_search", "5")], "fast_filter_search"),
        (&[("fast_filter_search", "0,1,2,5")], "fast_filter_search"),
        (&[("fast_me", "4")], "fast_me"),
        (&[("fast_me", "0,1,2,4")], "fast_me"),
        (&[("cdef_strengths", "9")], "cdef_strengths"),
        (&[("ccso_candidates", "113")], "ccso_candidates"),
        (&[("ccso_bo_band_log2", "7")], "ccso_bo_band_log2"),
        (&[("ccso_reuse", "3")], "ccso_reuse"),
        (&[("lr_unit_sizes", "0")], "lr_unit_sizes"),
        (&[("lr_chroma_unit_sizes", "5")], "lr_chroma_unit_sizes"),
        (&[("deblock_offset_bits", "6")], "deblock_offset_bits"),
        (&[("cdef_pairs", "65")], "cdef_pairs"),
        (&[("compound_refs", "0")], "compound_refs"),
        (&[("compound_refs", "8")], "compound_refs"),
        (&[("jmvd_scales", "0")], "jmvd_scales"),
        (&[("jmvd_scales", "6")], "jmvd_scales"),
        (&[("interintra_search", "2")], "interintra_search"),
        (&[("sdp_chroma_search", "3")], "sdp_chroma_search"),
        (&[("extended_sdp", "3")], "extended_sdp"),
        (&[("warp_interintra", "4")], "warp_interintra"),
        (&[("bawp_search", "3")], "bawp_search"),
        (&[("tip", "3")], "tip"),
        (&[("cdf_update_tile", "2")], "cdf_update_tile"),
        (&[("tip_output", "201")], "tip_output"),
        (&[("tip_output_search", "3")], "tip_output_search"),
        (&[("quant_matrices", "5")], "quant_matrices"),
        (&[("qm_tuning", "3")], "qm_tuning"),
        (&[("qm_rdo_alpha", "101")], "qm_rdo_alpha"),
        (&[("opfl", "false")], "tip_refinemv"),
        (&[("warp", "5")], "warp"),
        (&[("global_motion", "3")], "global_motion"),
        (&[("compound_types", "4")], "compound_types"),
        (&[("intrabc_morph", "1"), ("bawp", "0")], "intrabc_morph"),
        (&[("intrabc_inter", "1")], "intrabc_inter"),
        (&[("layer_records", "3")], "layer_records"),
        (
            &[
                ("sef_repeat", "true"),
                ("max_tlayer_id", "2"),
                ("bitrate_mini_gop_size", "3"),
            ],
            "max_tlayer_id",
        ),
        (
            &[
                ("mini_gop_size", "14"),
                ("lookahead_frames", "16"),
                ("implicit_output", "true"),
                ("max_tlayer_id", "3"),
                ("open_loop_key", "1"),
                ("num_ref_frames", "10"),
            ],
            "num_ref_frames",
        ),
        (&[("hme_depth_floor", "33")], "hme_depth_floor"),
        (&[("hme_depth_floor", "0,0,0,33")], "hme_depth_floor"),
        (&[("fast_partition", "5")], "fast_partition"),
        (&[("fast_partition", "0,1,2,5")], "fast_partition"),
        (&[("skip_early_breakout", "33")], "skip_early_breakout"),
        (
            &[("skip_early_breakout", "0,0,0,33")],
            "skip_early_breakout",
        ),
        (&[("fast_md", "4")], "fast_md"),
        (&[("fast_md", "0,1,2,4")], "fast_md"),
    ] {
        let mut params = *crate::test_support::tool_row(6);
        for (name, value) in overrides {
            assert_eq!(params.set(name, value), Ok(()));
        }
        assert!(
            matches!(params.validate(), Err(PresetError::OutOfRange { field: f, .. }) if f == field),
            "{overrides:?}"
        );
    }
}

#[test]
fn accepted_slot_counts_cover_short_and_full_plans() {
    let mut config = Config::new(64, 64);
    config.keyint = core::num::NonZeroU32::new(65535).unwrap();
    let mut row = PRESETS[10];
    row.lookahead_frames = 32;
    row.switch_frames = 3;
    for size in 1..=32 {
        row.mini_gop_size = size;
        row.bitrate_mini_gop_size = size;
        for layer in 0..=3 {
            row.max_tlayer_id = layer;
            for switch in 0..=2 {
                row.switch_type = switch;
                row.long_term_id_bits = u8::from(switch == 1);
                for implicit in [false, true] {
                    row.implicit_output = implicit;
                    row.num_ref_frames = 1;
                    while row.num_ref_frames < 16 && row.validate().is_err() {
                        row.num_ref_frames += 1;
                    }
                    row.validate().unwrap();
                    let mut planner = crate::encoder::gop_planner(&config, &row).unwrap();
                    for _ in 0..=4 * row.switch_frames {
                        let len = planner.next_len(usize::MAX, true).unwrap();
                        for tail in 1..len {
                            planner.clone().plan(tail).unwrap();
                        }
                        planner.plan(len).unwrap();
                    }
                }
            }
        }
    }
}

/// Values at the type extremes and around the supported bounds.
const PROBE_VALUES: [&str; 16] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "16", "17", "255", "65535", "1,1,0,0",
    "1,1,1",
];

/// Picture sides below, across and above the 8x8 grid and one superblock.
const PROBE_SIDES: &[u32] = &[8, 17, 24, 40, 72];

/// The [`PROBE_VALUES`] that parse as a value of `field`.
fn probe_values(field: &str) -> Vec<&'static str> {
    let mut row = PRESETS[0];
    let mut values = PROBE_VALUES.to_vec();
    values.retain(|value| row.set(field, value).is_ok());
    values
}

/// The [`checked_stream`] of 24x16 frames at preset 0 with `overrides`.
fn p0_stream(chroma: PixelFormat, frames: usize, overrides: &[(&str, &str)]) -> Vec<u8> {
    let mut config = Config::new(24, 16);
    config.preset = Preset::new(0).unwrap();
    config.chroma = chroma;
    config.preset_overrides = overrides
        .iter()
        .map(|&(field, value)| (field.into(), value.into()))
        .collect();
    checked_stream(&config, &mixed_frames(&config, frames, 3))
}

/// Preset 0 decodes to the encoder recon where a tool meets a header that omits
/// its syntax: restoration unit sizes without luma tools, extended SDP without
/// chroma, and segments whose `PRIMARY_REF_CHOOSE` would derive
/// `PRIMARY_REF_NONE`.
#[test]
fn preset_zero_tools_decode_without_their_syntax() {
    for mask in ["1,1,1", "1,1,0"] {
        let overrides = [("lr_unit_sizes", "2"), ("lr_tools_disable", mask)];
        p0_stream(PixelFormat::Yuv420, 2, &overrides);
    }
    p0_stream(PixelFormat::Monochrome, 2, &[]);
    p0_stream(PixelFormat::Yuv420, 4, &[("segmentation", "2")]);
}

/// Preset 0 enables `df_sub_pu`, `ccso_reuse`, `global_motion_predict`, and
/// `primary_ref_choose`; `switch_frames = 1` codes `OBU_SWITCH` / `OBU_RAS_FRAME`
/// frames that omit `allow_df_sub_pu` (§ 5.18.5.2) and CCSO reuse flags
/// (§ 5.18.7.12), and the stream decodes to the encoder recon.
#[test]
fn preset_zero_with_switch_frames_decodes_to_the_encoder_recon() {
    use splot_core::types::ObuType;
    for (expected_obu, overrides) in [
        (ObuType::Switch, &[("switch_frames", "1")][..]),
        (
            ObuType::Switch,
            &[("switch_frames", "1"), ("loop_filter_search", "0")][..],
        ),
        (
            ObuType::Switch,
            &[("switch_frames", "1"), ("switch_type", "2")][..],
        ),
        (
            ObuType::RasFrame,
            &[
                ("switch_frames", "1"),
                ("switch_type", "1"),
                ("long_term_id_bits", "3"),
            ][..],
        ),
    ] {
        let stream = p0_stream(PixelFormat::Yuv420, 4, overrides);
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(&stream);
        assert!(
            parsed
                .obus
                .iter()
                .any(|obu| obu.header.obu_type == expected_obu),
            "{overrides:?}: missing {expected_obu:?}"
        );
    }
}

/// The unmodified rows of presets 1 and 2 decode to the encoder recon.
#[test]
fn slow_rows_decode_to_the_encoder_recon() {
    use ContentClass::{Natural, Screen};
    for (preset, class, chroma, bit_depth) in [
        (1, Natural, PixelFormat::Yuv420, BitDepth::Ten),
        (1, Screen, PixelFormat::Yuv444, BitDepth::Eight),
        (2, Natural, PixelFormat::Yuv422, BitDepth::Eight),
        (2, Screen, PixelFormat::Yuv420, BitDepth::Ten),
    ] {
        let mut config = Config::new(40, 24);
        config.preset = Preset::new(preset).unwrap();
        (config.chroma, config.bit_depth, config.content_class) = (chroma, bit_depth, class);
        checked_stream(&config, &mixed_frames(&config, 3, 3));
    }
}

/// Replaying TCQ levels as plain levels can corrupt the tile or let it decode with the wrong luma.
#[test]
fn refined_leaves_keep_tcq_with_screen_tools() {
    let mut config = Config::new(24, 24);
    config.preset = Preset::new(8).unwrap();
    config.content_class = ContentClass::Natural;
    config.rate_control = RateControlMode::ConstantQp { qp: 110 };
    for (tool, seeds) in [("palette", [1021, 44]), ("fsc", [34, 36])] {
        config.preset_overrides = vec![
            ("leaf_refine".into(), "1".into()),
            (tool.into(), "1".into()),
        ];
        for seed in seeds {
            checked_stream(&config, &mixed_frames(&config, 2, seed));
        }
    }
}

/// 64 cases of a fixed seed. `PROPTEST_CASES` and `PROPTEST_RNG_SEED` replace
/// both for a longer search.
fn override_search() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 64;
    }
    if config.rng_seed == RngSeed::Random {
        config.rng_seed = RngSeed::Fixed(1);
    }
    config
}

proptest! {
    #![proptest_config(override_search())]

    /// Every valid set of overrides codes a small picture sequence to the same
    /// bytes on any thread count and decodes to the encoder recon. An override
    /// that the overrides before it do not allow is dropped. The slow
    /// presets take the smaller pictures.
    #[test]
    fn random_overrides_decode_to_the_encoder_recon(
        preset in prop_oneof![1 => 0..=1_u8, 19 => 2..=Preset::MAX],
        overrides in prop::collection::vec(
            select(PresetParams::FIELDS)
                .prop_flat_map(|field| (Just(field), select(probe_values(field)))),
            0..=24,
        ),
        class in select(vec![ContentClass::Auto, ContentClass::Screen, ContentClass::Natural]),
        qp in select(vec![0, 40, 110, 200]),
        chroma in select(vec![
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
            PixelFormat::Monochrome,
        ]),
        bit_depth in select(vec![BitDepth::Eight, BitDepth::Ten]),
        (width, height) in (select(PROBE_SIDES), select(PROBE_SIDES)),
        frames in 2..=5_usize,
        seed in 0..1024_u64,
    ) {
        let largest = match preset {
            0..=1 => 17,
            2..=4 => 40,
            _ => 72,
        };
        let mut config = Config::new(width.min(largest), height.min(largest));
        config.preset = Preset::new(preset).unwrap();
        config.rate_control = RateControlMode::ConstantQp { qp };
        (config.chroma, config.bit_depth, config.content_class) = (chroma, bit_depth, class);
        prop_assert!(config.validate().is_ok());
        for (field, value) in overrides {
            config.preset_overrides.push((field.into(), value.into()));
            if config.validate().is_err() {
                config.preset_overrides.pop();
            }
        }
        checked_stream(&config, &mixed_frames(&config, frames, seed));
    }
}

#[test]
fn every_field_is_settable_by_name() {
    let mut params = PRESETS[10];
    for &field in PresetParams::FIELDS {
        assert!(
            ["1", "1,1,1"]
                .iter()
                .any(|value| params.set(field, value).is_ok()),
            "{field}"
        );
    }
    assert_ne!(params, PRESETS[10]);
}

#[test]
fn rejects_out_of_range_preset() {
    assert!(Preset::new(Preset::MAX).is_ok());
    assert!(matches!(
        Preset::new(Preset::MAX + 1),
        Err(Error::InvalidPreset { preset: 11 })
    ));
}

/// `SCREEN_PRESETS` explicitly pins optical-flow selection fields rather than
/// silently inheriting `PRESETS[3]` or `PRESETS[9]`.
#[test]
fn screen_presets_keep_explicit_opfl_policy() {
    for (i, row) in PRESETS.iter().enumerate() {
        assert!(!row.opfl_refine_choose, "natural p{i}");
    }
    for (i, row) in SCREEN_PRESETS.iter().enumerate() {
        assert!(!row.opfl_refine_all, "p{i}");
        assert_eq!(row.opfl_refine_choose, i < 7, "p{i}");
        assert_eq!(row.optflow_typed_rank, i < 7, "p{i}");
        assert_eq!(row.opfl, i < 10, "p{i}");
    }
}

#[test]
fn opfl_overrides_precede_default_opfl_refine_choose() {
    use crate::config::PresetOrigin;
    use crate::gop::{REFINE_ALL, REFINE_NONE, REFINE_SWITCHABLE, frame_tools};
    use crate::headers::FrameTiles;

    let ctx = PresetContext::default();
    let desc = |name| {
        PresetParams::FIELD_DESCRIPTORS
            .iter()
            .find(|f| f.name == name)
            .unwrap()
    };
    let opfl_choose = desc("opfl_refine_choose");
    let tip_refinemv = desc("tip_refinemv");
    let mode = |params: &PresetParams| frame_tools((params, ctx), &FrameTiles::default(), 128).2.5;
    let try_resolve = |preset, class, overrides: &[(&str, &str)]| {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(preset).unwrap();
        cfg.content_class = class;
        cfg.preset_overrides = overrides
            .iter()
            .map(|&(k, v)| (k.into(), v.into()))
            .collect();
        cfg.resolve()
    };
    let resolve =
        |preset, class, overrides: &[(&str, &str)]| try_resolve(preset, class, overrides).unwrap();

    for (preset, class) in [(3, ContentClass::Screen), (6, ContentClass::Screen)] {
        let off = resolve(preset, class, &[("opfl", "false")]);
        assert!(!off.normal.params.opfl_refine_choose);
        assert_eq!(mode(&off.normal.params), REFINE_NONE);
        assert_eq!(off.normal.origin(opfl_choose, ctx), PresetOrigin::Explicit);
        if preset == 6 {
            assert!(!off.normal.params.tip_refinemv);
            assert_eq!(off.normal.origin(tip_refinemv, ctx), PresetOrigin::Explicit);
        }

        let all = resolve(preset, class, &[("opfl_refine_all", "true")]);
        assert!(!all.normal.params.opfl_refine_choose);
        assert_eq!(mode(&all.normal.params), REFINE_ALL);
        assert_eq!(all.normal.origin(opfl_choose, ctx), PresetOrigin::Explicit);
    }

    for preset in [5, 6] {
        let auto = resolve(preset, ContentClass::Auto, &[("opfl", "false")]);
        let screen = auto.screen.as_ref().unwrap();
        assert!(!screen.params.opfl_refine_choose);
        assert!(!screen.params.tip_refinemv);
        assert_eq!(mode(&screen.params), REFINE_NONE);
        assert_eq!(screen.origin(opfl_choose, ctx), PresetOrigin::Explicit);
        assert_eq!(screen.origin(tip_refinemv, ctx), PresetOrigin::Explicit);

        assert!(matches!(
            try_resolve(
                preset,
                ContentClass::Auto,
                &[("opfl", "false"), ("tip_refinemv", "true")],
            ),
            Err(crate::Error::Preset(err))
                if matches!(*err, PresetError::OutOfRange { field: "tip_refinemv", .. })
        ));
    }

    for (preset, class) in [(4, ContentClass::Natural), (3, ContentClass::Screen)] {
        for order in [
            &[("opfl", "false"), ("opfl_refine_choose", "true")][..],
            &[("opfl_refine_choose", "true"), ("opfl", "false")],
        ] {
            let keep_choose = resolve(preset, class, order);
            assert!(keep_choose.normal.params.opfl_refine_choose);
            assert_eq!(mode(&keep_choose.normal.params), REFINE_SWITCHABLE);
        }
        let all_with_choose = resolve(
            preset,
            class,
            &[("opfl_refine_all", "true"), ("opfl_refine_choose", "true")],
        );
        assert!(all_with_choose.normal.params.opfl_refine_choose);
        assert_eq!(mode(&all_with_choose.normal.params), REFINE_SWITCHABLE);
    }
}
