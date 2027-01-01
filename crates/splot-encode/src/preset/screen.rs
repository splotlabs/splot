// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::levels::frames_sd;
use super::{LeafRefine, Levels, PRESETS, PresetParams};

/// The rows of a sequence that starts with screen content: the
/// `PRESETS` row in `natural` with the screen-content tools on and extended SDP
/// off. p0 and p1 search every chroma partition: merges of their luma tree cost
/// 5% of the bits on 4:4:4 content. `none_breakout` off: it ends blocks before
/// their IntraBC leaves. `leaf_reuse` off, except on the frames of p0 and p1
/// that search every partition. p0 to p4 start from the p3 row: the other tools
/// of p0 to p2 give screen content about 1% for each doubling of the work. p1
/// to p4 search more vectors, compounds and filters than that row: its smaller
/// search saves 1% of the work and costs 0.26% of the bits. The key frame of p8
/// has the partition search of p7, because the other frames predict from it:
/// this saves 17% to 37% of the bits and doubles the work.
/// Every row searches intra where the reference has none (`ref_intra_margin`): text that
/// appears on a still page needs palettes and copies.
/// p7 to p10 test the identity where the DCT leaves no levels (`tx_eob_skip`): a thin
/// stroke that appears on a still page can have only DCT coefficients that quantize to 0.
/// Secondary transforms are off: they save 0.2% of the bits for 1.7% of the work.
pub(crate) static SCREEN_PRESETS: [PresetParams; 11] = {
    let mut rows = PRESETS;
    let mut i = 0;
    while i < rows.len() {
        let fast = i >= 8;
        let natural = PRESETS[match i {
            0..=4 => 3,
            8 => 9,
            _ => i,
        }];
        rows[i] = PresetParams {
            fsc: true,
            idtx_intra: false,
            parity_hiding: !fast,
            palette: true,
            palette_rdo: i <= 7,
            intrabc: true,
            intrabc_local: true,
            intrabc_inter: true,
            intrabc_drl: 2,
            intrabc_small: true,
            intrabc_subpel: i <= 6,
            intrabc_morph: i <= 4,
            integer_mv: true,
            lossless_dpcm: true,
            lossless_inter_tx: 2,
            lossless_fsc: 2,
            lossless_palette: true,
            lossless_intrabc: true,
            sdp_chroma_search: if i < 3 {
                2
            } else if i <= 7 {
                1
            } else {
                0
            },
            extended_sdp: if i <= 3 { 1 } else { 0 },
            min_block_log2: Levels::by_frame(match i {
                9 => [2, 3, 3, 3],
                _ => [2; 4],
            }),
            max_block_log2: 6,
            sb256_min_height: 720,
            partition_early_exit: Levels::all(i > 0),
            none_breakout: Levels::all(0),
            breakout_area: Levels::all(255),
            leaf_reuse: Levels::by_frame(match i {
                0 => [2, 2, 0, 0],
                1 => [2, 0, 0, 0],
                _ => [0; 4],
            }),
            full_trials: Levels::all(if i < 3 { 2 } else { 0 }),
            skip_early_breakout: Levels::all(0),
            pd_window: Levels::by_frame(match i {
                0..=7 => [255; 4],
                8 => [255, 0, 0, 0],
                _ => [0; 4],
            }),
            hme_depth_floor: Levels::all(if i < 10 { 0 } else { 8 }),
            fast_partition: Levels::by_frame(match i {
                0 => [0, 0, 2, 2],
                1 => [0, 2, 2, 2],
                2..=6 => [2; 4],
                7 => [2, 2, 4, 4],
                8 => [2, 3, 4, 4],
                _ => [4; 4],
            }),
            pd0_leaf_bits: if 3 <= i && i <= 7 {
                4
            } else {
                natural.pd0_leaf_bits
            },
            intra_gate: Levels::all(255),
            ref_intra_margin: 255,
            ext_partitions: if i < 4 { 1 } else { 0 },
            ext_three_way_margin: if i < 4 { 4 } else { 0 },
            ext_four_way_margin: 0,
            intra_modes: match i {
                0 => Levels::all(12),
                1..=3 => Levels::all(10),
                4 => Levels::all(9),
                6 => Levels::by_frame([2, 1, 1, 1]),
                _ => natural.intra_modes,
            },
            chroma_lambda_pct: if i < 9 { 70 } else { 100 },
            lambda_pct: if fast { 100 } else { natural.lambda_pct },
            tpl_delta_q: 0,
            tf_frames: Levels::all(0),
            tx_type_model_keep: match i {
                3 | 4 => Levels::by_frame([0, 0, 3, 3]),
                _ => Levels::all(0),
            },
            tx_eob_skip: if i >= 7 { 3 } else { natural.tx_eob_skip },
            reduced_tx_part_set: false,
            tcq: Levels::by_frame([!fast, !fast, false, false]),
            cctx: true,
            cctx_candidates: [6, 4, 4, 4, 3, 3, 2, 2, 1, 1, 1][i],
            cfl_zero_alpha: i <= 4,
            cfl_rdo: i == 0,
            mhccp: i == 0,
            dip: i <= 2,
            dip_trials: [4, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1][i],
            mrl_trials: if i <= 6 { 2 } else { 0 },
            mrl_modes: if i <= 3 { 4 } else { 2 },
            intra_rate_rank: i <= 9,
            df_sub_pu: i < 3,
            deblock_rd: i <= 8,
            deblock_luma_split: i <= 5,
            deblock_offset_bits: if i < 3 { 5 } else { 3 },
            intra_ist_trials: 0,
            intra_ist_mode_trials: 0,
            inter_ist_trials: 0,
            inter_ddt: false,
            quant_matrices: 0,
            qm_tuning: 0,
            qm_rdo_alpha: 0,
            motion_range: match i {
                0 => Levels::all(128),
                1..=3 => Levels::all(96),
                6 => frames_sd([[48; 11]; 4], [[48; 11], [48; 11], [48; 11], [24; 11]])[i],
                _ => natural.motion_range,
            },
            hme_range: match i {
                0 => 16,
                _ => 24,
            },
            me_range: match i {
                0 => 16,
                1..=4 => 12,
                8 | 9 => 6,
                10 => 2,
                _ => natural.me_range,
            },
            compound_skip_sad: if i < 5 { 16 } else { 24 },
            hme_ref_prune: if i < 5 { 0 } else { 2 },
            subpel_depth: [3, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2][i],
            eighth_pel_max_qindex: if i == 0 { 128 } else { 0 },
            compound_candidates: [6, 6, 6, 6, 4, 4, 3, 2, 1, 1, 1][i],
            compound_types: if i < 7 { 2 } else { 0 },
            implicit_mask: true,
            jmvd_scales: 1,
            same_ref_modes: false,
            interintra: false,
            interintra_search: 0,
            warp_interintra: 0,
            compound_local_warp: false,
            fast_me: match i {
                0..=3 => Levels::all(0),
                9 | 10 => Levels::all(2),
                _ => natural.fast_me,
            },
            drl_reorder_always: i <= 1,
            mv_traj: i <= 1,
            mvd_tools: [false; 3],
            compound_amvd: false,
            tip_amvd: false,
            refinemv: i < 5,
            tip: if i < 10 { 1 } else { 0 },
            tip_output: if i < 10 { 100 } else { 0 },
            tip_output_search: 0,
            tip_explicit_qp: false,
            tip_hole_fill: false,
            tip_hole_fill_choose: false,
            tip_newmv: false,
            opfl: i < 10,
            opfl_refine_all: false,
            opfl_refine_choose: i < 7,
            optflow_typed_rank: i < 7,
            tip_refinemv: i < 10,
            primary_ref_choose: true,
            cdf_avg_across_tiles: true,
            loop_filter_search: if i < 5 { 2 } else { natural.loop_filter_search },
            ccso_candidates: [32, 16, 12, 8, 6, 6, 4, 4, 2, 1, 0][i],
            ccso_bo_band_log2: [6, 6, 6, 5, 5, 4, 3, 3, 3, 3, 3][i],
            ccso_bo_all_scales: i <= 8,
            ccso_reuse: [2, 2, 2, 2, 1, 1, 0, 0, 0, 0, 0][i],
            wiener_ns: if i == 7 { 1 } else { natural.wiener_ns },
            wiener_ns_chroma: if i == 7 { 1 } else { natural.wiener_ns_chroma },
            wiener_ns_all_refs: false,
            reference_layers: match i {
                0 | 1 => 255,
                2..=7 => 1,
                _ => 2,
            },
            auto_tiles: false,
            warp: [3, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0][i],
            global_motion: [2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0][i],
            global_motion_predict: i < 5,
            bawp: !fast,
            bawp_search: [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0][i],
            chroma_fast: Levels::all(false),
            leaf_refine: Levels::all(LeafRefine::Off),
            estimate_residual: Levels::all(false),
            newmv_ref_margin: Levels::all(if fast { 0 } else { 255 }),
            tpl_pyramid: !fast && natural.tpl_pyramid,
            bitrate_mini_gop_size: match i {
                9 => 2,
                10 => 1,
                _ => PRESETS[i].bitrate_mini_gop_size,
            },
            xpsnr_aq: natural.xpsnr_aq,
            psnr_aq: 0,
            segmentation: 0,
            delta_q_res: 1,
            mds0_budgets: Levels::all(match i {
                0..=5 => [255; 3],
                6 => [4, 2, 2],
                7 => [2, 1, 1],
                _ => [1, 1, 1],
            }),
            light_leaf: Levels::all(255),
            fast_md: Levels::all(if i < 10 { 0 } else { 3 }),
            tx_type_depth: Levels::all([3, 3, 3, 3, 3, 2, 2, 2, 2, 1, 1][i]),
            tx_partition_search: Levels::all(i <= 6),
            inter_tx_split: if i < 6 { 24 } else { 0 },
            cdef_strengths: if fast { 4 } else { 8 },
            cdef_pairs: 0,
            cdef_refine: i <= 6,
            cdef_damping_search: false,
            cdef_on_skip: false,
            gdf_candidates: [16, 16, 16, 16, 8, 8, 8, 8, 4, 0, 0][i],
            gdf_unit_sb: i <= 8,
            interp_filter_search: if i <= 1 { 1 } else { 0 },
            ..natural
        };
        i += 1;
    }
    rows
};
