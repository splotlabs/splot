// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::write_frame_header_core;
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::headers::frame::{
    CdefStrengthSet, CdefStrengthSets, FrameRestorationType, FrameSize, FrameType, TxMode,
};
use splot_core::headers::sequence::{CdefOnSkipTxfm, DrlReorder};

const SIZES: [(u32, u32); 9] = [
    (200, 136),
    (1, 1),
    (2, 2),
    (17, 9),
    (64, 64),
    (65, 65),
    (352, 288),
    (1920, 1080),
    (4096, 2160),
];

fn params(
    width: u32,
    height: u32,
    bit_depth: BitDepthIdc,
    sb: SuperblockSize,
) -> EncoderStreamParams {
    EncoderStreamParams {
        width,
        height,
        bit_depth,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: sb,
        tools: EncoderToolFlags::default(),
    }
}

fn reparse_sequence(seq: &SequenceHeader) -> SequenceHeader {
    let mut w = BitWriter::new();
    write_sequence_header(&mut w, seq).unwrap();
    let bytes = w.into_bytes();
    parse_sequence_header(&mut BitReader::new(&bytes, ByteOffset::new(0))).unwrap()
}

fn reparse_core(core: &FrameHeaderCore, view: &SequenceHeader) -> FrameHeaderCore {
    let mut w = BitWriter::new();
    write_frame_header_core(&mut w, core, view, None, true).unwrap();
    let bytes = w.into_bytes();
    let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
    let prefix =
        parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)).unwrap();
    let mut reparsed = init_core_from_prefix(&prefix, ObuType::ClosedLoopKey, true);
    parse_core_body(&mut reader, &mut reparsed, view, None, None).unwrap();
    reparsed.consumed_bits = reader.consumed_bits();
    reparsed
}

#[test]
fn headers_round_trip_for_every_size_bit_depth_and_superblock() {
    for (width, height) in SIZES {
        for bit_depth in [BitDepthIdc::Eight, BitDepthIdc::Ten] {
            for sb in [
                SuperblockSize::Block64x64,
                SuperblockSize::Block128x128,
                SuperblockSize::Block256x256,
            ] {
                let seq =
                    build_encoder_sequence_header(&params(width, height, bit_depth, sb)).unwrap();
                assert_eq!(seq.general.max_frame_width.get(), width);
                assert_eq!(seq.general.max_frame_height.get(), height);
                assert_eq!(seq.general.bit_depth_idc, bit_depth);
                assert!(!seq.general.single_picture_header_flag);
                assert!(!seq.general.still_picture);
                assert_eq!(seq.partition.seq_sb_size(), sb);
                assert_eq!(reparse_sequence(&seq), seq);

                let view = seq.clone();
                let max_q = if bit_depth == BitDepthIdc::Eight {
                    255
                } else {
                    511
                };
                for (index, (base_q_idx, order_hint)) in
                    [(1, 0), (80, 7), (max_q, 255)].into_iter().enumerate()
                {
                    let tx = KeyFrameTxParams {
                        tx_mode: [TxMode::Largest, TxMode::Select][index % 2],
                        reduced_tx_set: (index + usize::from(sb == SuperblockSize::Block64x64))
                            as u8,
                        allow_tcq: false,
                        delta_q_res: [None, Some(0), Some(3)][index],
                        allow_intrabc: index == 1,
                        allow_local_intrabc: index == 1 && sb == SuperblockSize::Block64x64,
                        film_grain: None,
                        disable_cdf_update: index == 2,
                        disable_cross_frame_cdf_init: false,
                        choose_primary_ref_frame: false,
                        allow_bawp: true,
                        allow_screen_content_tools: true,
                        qm_levels: [
                            None,
                            Some(QmSetLevels {
                                qm_y: 0,
                                qm_u: 0,
                                qm_v: 0,
                            }),
                            Some(QmSetLevels {
                                qm_y: 14,
                                qm_u: 12,
                                qm_v: 12,
                            }),
                        ][index],
                        segment_qm: None,
                        plane_delta_q: [0; 3],
                        long_term_id_plus_1: 0,
                        segmentation: [
                            None,
                            Some(EncoderSegmentation::alt_q_4([-9, -3, 3, 9])),
                            None,
                        ][index],
                        multi_frame_header: false,
                        frame_size: None,
                    };
                    let core = build_key_frame_header(
                        &view,
                        base_q_idx,
                        order_hint,
                        &FrameFilterParams::default(),
                        tx,
                        &FrameTiles::default(),
                    )
                    .unwrap();
                    assert_eq!(core.frame_type, Some(FrameType::Key));
                    assert_eq!(core.frame_size, Some(FrameSize::new(width, height)));
                    assert_eq!(core.immediate_output_frame, Some(true));
                    assert_eq!(core.order_hint_lsb, Some(order_hint));
                    assert_eq!(core.quantization_params.unwrap().base_q_idx, base_q_idx);
                    let tiles = core.tile_info.as_ref().unwrap();
                    assert_eq!((tiles.tile_cols, tiles.tile_rows), (1, 1));
                    let tail = core.intra_tail.unwrap();
                    assert_eq!(tail.tx_mode, tx.tx_mode);
                    assert_eq!(tail.reduced_tx_set, tx.reduced_tx_set);
                    assert_eq!(core.allow_intrabc, Some(tx.allow_intrabc));
                    assert_eq!(core.disable_cdf_update, Some(tx.disable_cdf_update));
                    let intrabc = core.intrabc.unwrap();
                    let global = tx.allow_intrabc.then_some(true);
                    assert_eq!(intrabc.allow_global_intrabc, global);
                    let local = global.map(|_| tx.allow_local_intrabc);
                    assert_eq!(intrabc.allow_local_intrabc, local);
                    let dq = core.delta_q_params.unwrap();
                    assert_eq!(dq.delta_q_present.then_some(dq.delta_q_res), tx.delta_q_res);
                    let qm = core.setup_qm_params.unwrap();
                    assert_eq!(qm.using_qmatrix.then_some(qm.levels[0]), tx.qm_levels);
                    let seg = core.segmentation_params.unwrap();
                    let alt_q: [i16; 4] = core::array::from_fn(|i| seg.features[i][0].data);
                    assert_eq!(
                        seg.segmentation_enabled
                            .then_some(EncoderSegmentation::alt_q_4(alt_q)),
                        tx.segmentation
                    );
                    assert_eq!(reparse_core(&core, &view), core);
                }
            }
        }
    }
}

#[test]
fn every_tool_flag_reaches_the_parsed_header() {
    let tools = EncoderToolFlags {
        cdef: true,
        loop_restoration: true,
        lr_tools_disable: [true, false, true],
        cdef_on_skip_txfm: CdefOnSkipTxfm::AlwaysOn,
        ccso: true,
        gdf: true,
        sdp: true,
        extended_sdp: true,
        ext_partitions: true,
        uneven_4way_partitions: true,
        ext_seg: true,
        reduce_pb_aspect_ratio: Some(true),
        gdf_unit_matches_sb_size: true,
        ccso_unit_matches_sb_size: true,
        chroma_dct_only: true,
        reduced_tx_part_set: true,
        cfl: true,
        mhccp: true,
        cfl_ds_filter: 2,
        screen_content: true,
        ibp: true,
        mrls: true,
        fsc: true,
        dip: true,
        idtx_intra: true,
        intra_edge_filter: true,
        intra_ist: true,
        inter_ddt: true,
        inter_ist: true,
        tip: true,
        tip_output: true,
        tip_explicit_qp: true,
        tip_hole_fill: true,
        opfl_refine: true,
        refinemv: true,
        tip_refinemv: false,
        cctx: true,
        tcq: true,
        parity_hiding: false,
        film_grain: false,
        avg_cdf: Some(false),
        ref_frame_mvs: true,
        refmvbank: true,
        drl_reorder: Some(true),
        mv_traj: true,
        max_drl_bits_minus_1: 3,
        max_bvp_drl_bits_minus_1: 2,
        same_ref_compound: true,
        mvd_tools: [true, false, true],
        warp: true,
        global_motion: true,
        long_term_frame_id_bits: 3,
        num_ref_frames: Some(5),
        order_hint_bits: Some(12),
        explicit_ref_frame_map: true,
        implicit_output: true,
        profile: Some(ProfileIdc::Configurable),
        level: None,
        tier: Tier::Main,
        single_picture: false,
        seq_tiles: None,
        disable_loopfilters_across_tiles: false,
        plane_delta_q: [0; 3],
        short_refresh: true,
        masked_compound: true,
        cwp: true,
        implicit_mask: true,
        df_sub_pu: true,
        df_par_bits_extra: 1,
        interintra: true,
        bawp: true,
        crop: None,
        initial_display_delay_minus_1: None,
        num_units_in_decoding_tick: None,
        decoder_model_info: None,
        bru: false,
        max_tlayer_id: TemporalLayerId::BASE,
        max_mlayer_id: EmbeddedLayerId::BASE,
        seq_lcr_id: LcrId::from_bits(1),
        seq_header_id: 0,
    };
    let mut p = params(640, 360, BitDepthIdc::Ten, SuperblockSize::Block64x64);
    p.tools = tools;
    let seq = build_encoder_sequence_header(&p).unwrap();
    let part = seq.partition;
    assert!(part.enable_sdp && part.enable_extended_sdp);
    assert!(part.enable_ext_partitions && part.enable_uneven_4way_partitions);
    assert!(part.reduce_pb_aspect_ratio && part.max_pb_aspect_ratio == 4);
    let seg = seq.segment;
    assert!(seg.enable_ext_seg && seg.max_segments == 16);
    let intra = seq.intra;
    assert!(intra.enable_dip && intra.enable_mrls && intra.enable_cfl_intra);
    assert!(intra.enable_mhccp && intra.enable_ibp && intra.enable_intra_edge_filter);
    assert_eq!(intra.cfl_ds_filter_index, 2);
    let tq = seq.transform_quant_entropy;
    assert!(
        tq.enable_fsc && tq.enable_idtx_intra && tq.enable_intra_ist,
        "{tq:?}"
    );
    assert!(tq.enable_cctx && tq.enable_tcq && tq.choose_tcq_per_frame);
    assert!(tq.enable_chroma_dctonly && tq.reduced_tx_part_set);
    assert!(tq.enable_avg_cdf && tq.avg_cdf_type == 0);
    let inter = seq.inter;
    assert_eq!(inter.order_hint_bits, 12);
    assert!(inter.enable_ref_frame_mvs && !inter.reduced_ref_frame_mvs_mode);
    assert!(inter.enable_refmvbank && inter.drl_reorder == DrlReorder::Constraint);
    assert_eq!(inter.seq_max_drl_bits_minus_1, 3);
    assert_eq!(inter.seq_max_bvp_drl_bits_minus_1, 2);
    assert!(inter.enable_tip && inter.enable_tip_output && inter.enable_tip_hole_fill);
    assert_eq!(inter.num_same_ref_compound, 2);
    assert!(inter.enable_adaptive_mvd && !inter.enable_mvd_sign_derive && inter.enable_flex_mvres);
    assert_eq!(
        inter.seq_enabled_motion_modes,
        [false, true, true, true, true]
    );
    assert!(inter.seq_frame_motion_modes_present_flag && inter.enable_six_param_warp_delta);
    assert!(inter.enable_masked_compound && inter.enable_cwp && inter.enable_imp_msk_bld);
    assert!(inter.enable_bawp && inter.enable_mv_traj && inter.enable_df_sub_pu);
    assert!(inter.enable_tip_explicit_qp && inter.enable_short_refresh_frame_flags);
    assert_eq!(inter.long_term_frame_id_bits, 3);
    assert_eq!(inter.num_ref_frames, 5);
    assert!(inter.explicit_ref_frame_map && !seq.general.monotonic_output_order_flag);
    let filter = seq.filter;
    assert!(filter.enable_cdef && filter.enable_gdf && filter.enable_restoration);
    assert!(filter.lr_pc_wiener_disabled && !filter.lr_wiener_nonsep_disabled);
    assert!(filter.lr_tools_uv_present && filter.lr_uv_wiener_nonsep_disabled);
    assert_eq!(filter.cdef_on_skip_txfm, CdefOnSkipTxfm::AlwaysOn);
    assert!(filter.enable_ccso && filter.ccso_unit_matches_sb_size);
    assert!(filter.gdf_unit_matches_sb_size);
    assert_eq!(filter.df_par_bits_minus_2, 2);
    assert!(seq.general.seq_profile_idc.is_configurable());
    assert_eq!(seq.screen_content.seq_force_screen_content_tools, 2);
    assert_eq!(reparse_sequence(&seq), seq);

    let view = seq.clone();
    let core = build_key_frame_header(
        &view,
        100,
        1,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    assert_eq!(core.allow_screen_content_tools, Some(true));
    assert_eq!(core.force_integer_mv, Some(false));
    assert_eq!(core.allow_intrabc, Some(false));
    assert_eq!(reparse_core(&core, &view), core);
}

/// `MaxPbAspectRatio = 2` parses back; the unit and chroma switches are
/// not coded where § 5.4.8 and § 5.4.10 infer them `0`.
#[test]
fn restriction_switches_follow_their_syntax_conditions() {
    let mut p = params(352, 288, BitDepthIdc::Eight, SuperblockSize::Block128x128);
    p.tools.reduce_pb_aspect_ratio = Some(false);
    p.tools.gdf = true;
    p.tools.gdf_unit_matches_sb_size = true;
    p.tools.ccso_unit_matches_sb_size = true;
    p.tools.chroma_dct_only = true;
    p.chroma = ChromaFormatIdc::Monochrome;
    let seq = build_encoder_sequence_header(&p).unwrap();
    assert_eq!(reparse_sequence(&seq), seq);
    assert_eq!(seq.partition.max_pb_aspect_ratio, 2);
    let filter = seq.filter;
    assert!(filter.enable_gdf && !filter.gdf_unit_matches_sb_size);
    assert!(!filter.enable_ccso && !filter.ccso_unit_matches_sb_size);
    assert!(!seq.transform_quant_entropy.enable_chroma_dctonly);
}

/// An edge-classified CCSO plane with asymmetric offsets.
fn ccso_plane() -> CcsoPlaneParams {
    CcsoPlaneParams {
        ccso_planes: true,
        ccso_bo_only: Some(false),
        ccso_scale_idx: Some(1),
        ccso_quant_idx: Some(2),
        ccso_ext_filter: Some(4),
        ccso_edge_clf: Some(true),
        ccso_max_band_log2: Some(1),
        ccso_offset_idx: splot_core::headers::frame::CcsoOffsets::from_iter_checked([
            3, 0, 7, 1, 2, 6, 5, 4,
        ])
        .unwrap(),
        ..CcsoPlaneParams::default()
    }
}

#[test]
fn filter_params_reach_the_parsed_header() {
    let set = |y_pri, y_sec, uv_pri, uv_sec| CdefStrengthSet {
        y_pri_strength: y_pri,
        y_sec_strength: y_sec,
        uv_pri_strength: uv_pri,
        uv_sec_strength: uv_sec,
    };
    for sb in [SuperblockSize::Block64x64, SuperblockSize::Block128x128] {
        let mut p = params(352, 288, BitDepthIdc::Ten, sb);
        p.tools.cdef = true;
        p.tools.loop_restoration = true;
        p.tools.ccso = true;
        let seq = build_encoder_sequence_header(&p).unwrap();
        let view = seq.clone();
        let lr_sizes: &[u32] = if sb == SuperblockSize::Block64x64 {
            &[64, 128, 256, 512]
        } else {
            &[128, 256, 512]
        };
        for &lr_size in lr_sizes {
            let filters = FrameFilterParams {
                deblocking: [true, true, true, false],
                deblocking_delta_q: [-2, 1, 0, 0],
                cdef_damping: 5,
                cdef_strengths: CdefStrengthSets::from_slice(&[
                    set(0, 0, 0, 0),
                    set(4, 2, 1, 4),
                    set(15, 1, 0, 0),
                ])
                .unwrap(),
                cdef_on_skip: lr_size % 256 == 0,
                deblocking_sub_pu: false,
                lr_luma_unit_size: Some(lr_size),
                lr_luma_wiener_ns: None,
                lr_chroma_unit_size: None,
                lr_chroma_wiener_ns: [None; 2],
                ccso: [ccso_plane(), CcsoPlaneParams::default(), ccso_plane()],
                gdf: None,
            };
            let core = build_key_frame_header(
                &view,
                120,
                3,
                &filters,
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
            .unwrap();
            let deblock = core.deblocking_filter_params.unwrap();
            assert_eq!(deblock.apply_deblocking_filter, filters.deblocking);
            assert_eq!(deblock.df_delta_q, filters.deblocking_delta_q);
            let cdef = core.cdef_params.unwrap();
            assert!(cdef.cdef_frame_enable);
            assert_eq!(cdef.cdef_damping, Some(5));
            assert_eq!(cdef.strengths, filters.cdef_strengths);
            assert_eq!(
                cdef.cdef_on_skip_txfm_frame_enable,
                Some(filters.cdef_on_skip)
            );
            let lr = core.lr_params.as_ref().unwrap();
            assert_eq!(
                lr.planes[0].restoration_type,
                FrameRestorationType::PcWiener
            );
            assert_eq!(lr.planes[1].restoration_type, FrameRestorationType::None);
            assert_eq!(lr.loop_restoration_size[0], lr_size);
            let ccso = core.ccso_params.as_ref().unwrap();
            assert_eq!(ccso.ccso_frame_flag, Some(true));
            assert_eq!(ccso.planes[..], filters.ccso[..]);
            assert_eq!(reparse_core(&core, &view), core);
        }
        let off = build_key_frame_header(
            &view,
            120,
            3,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        assert!(!off.cdef_params.unwrap().cdef_frame_enable);
        assert_eq!(off.ccso_params.unwrap().ccso_frame_flag, Some(false));
        assert!(!off.lr_params.unwrap().uses_lr);
        assert_eq!(
            off.deblocking_filter_params
                .unwrap()
                .apply_deblocking_filter,
            [false; 4]
        );
    }
}

/// A luma bank of two coded classes and one class merged into the first,
/// switchable or not, parses back to the same coefficients.
#[test]
fn wiener_ns_bank_reaches_the_parsed_header() {
    use splot_core::headers::frame::{WienerNsCoeffs, WienerNsFrameFilterClass};
    let class = |match_index, merged, subset, coeffs: [i16; 16]| WienerNsFrameFilterClass {
        match_index,
        merged,
        subset,
        wiener_ns_uv_sym: false,
        coeffs: WienerNsCoeffs::from_iter_checked(coeffs).unwrap(),
    };
    let first = [9, -3, 4, 0, -7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let second = [-24, 39, -14, 17, -16, 15, -8, 7, 1, -1, 2, 3, -5, 6, 0, -8];
    let bank = WienerNsFrameFilterBank {
        classes: splot_core::tile::InlineVec::from_iter_checked([
            class(0, false, Some(0), first),
            class(1, false, Some(3), second),
            class(1, true, None, first),
        ])
        .unwrap(),
    };
    let mut p = params(200, 136, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.loop_restoration = true;
    let seq = build_encoder_sequence_header(&p).unwrap();
    let view = seq.clone();
    for switchable in [false, true] {
        let filters = FrameFilterParams {
            lr_luma_unit_size: Some(64),
            lr_luma_wiener_ns: Some(FrameWienerNs {
                switchable,
                rst_ref_pic_idx: None,
                bank,
            }),
            ..FrameFilterParams::default()
        };
        let build = |q| {
            build_key_frame_header(
                &view,
                q,
                0,
                &filters,
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
        };
        let core = build(120).unwrap();
        let plane = &core.lr_params.as_ref().unwrap().planes[0];
        assert!(plane.frame_filters_on);
        assert_eq!(plane.num_filter_classes, Some(3));
        assert_eq!(plane.frame_filter_bank.as_deref(), Some(&bank));
        assert_eq!(
            plane.restoration_type,
            if switchable {
                FrameRestorationType::Switchable
            } else {
                FrameRestorationType::WienerNonsep
            }
        );
        assert_eq!(reparse_core(&core, &view), core);
    }
    let mut wrong = bank;
    wrong.classes[2].coeffs[0] = 1;
    let filters = FrameFilterParams {
        lr_luma_unit_size: Some(64),
        lr_luma_wiener_ns: Some(FrameWienerNs {
            switchable: true,
            rst_ref_pic_idx: None,
            bank: wrong,
        }),
        ..FrameFilterParams::default()
    };
    assert!(
        build_key_frame_header(
            &view,
            120,
            0,
            &filters,
            KeyFrameTxParams::default(),
            &FrameTiles::default()
        )
        .is_err()
    );
}

/// Chroma banks with and without `wiener_ns_uv_sym` parse back on U and V
/// with luma restoration off.
#[test]
fn chroma_wiener_ns_banks_reach_the_parsed_header() {
    use splot_core::headers::frame::{WienerNsCoeffs, WienerNsFrameFilterClass};
    let bank = |subset, sym, coeffs: [i16; 18]| WienerNsFrameFilterBank {
        classes: splot_core::tile::InlineVec::from_iter_checked([WienerNsFrameFilterClass {
            match_index: 0,
            merged: false,
            subset: Some(subset),
            wiener_ns_uv_sym: sym,
            coeffs: WienerNsCoeffs::from_iter_checked(coeffs).unwrap(),
        }])
        .unwrap(),
    };
    let u = bank(
        2,
        true,
        [9, -3, 4, 0, -7, 2, 3, 3, -2, -2, 1, 1, 0, 0, 5, 5, -8, -8],
    );
    let v = bank(
        1,
        false,
        [
            -24, 39, -14, 15, 2, 1, -16, 15, 3, -4, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    let mut p = params(200, 136, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.loop_restoration = true;
    let seq = build_encoder_sequence_header(&p).unwrap();
    let view = seq.clone();
    let choice = |bank| {
        Some(FrameWienerNs {
            switchable: false,
            rst_ref_pic_idx: None,
            bank,
        })
    };
    let filters = FrameFilterParams {
        lr_chroma_unit_size: Some(32),
        lr_chroma_wiener_ns: [choice(u), choice(v)],
        ..FrameFilterParams::default()
    };
    let core = build_key_frame_header(
        &view,
        120,
        0,
        &filters,
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let lr = core.lr_params.as_ref().unwrap();
    assert!(lr.uses_lr);
    assert_eq!(lr.planes[0].restoration_type, FrameRestorationType::None);
    assert_eq!(lr.loop_restoration_size[1..], [32, 32]);
    for (plane, bank) in [(1, u), (2, v)] {
        assert_eq!(
            lr.planes[plane].restoration_type,
            FrameRestorationType::WienerNonsep
        );
        assert_eq!(lr.planes[plane].frame_filter_bank.as_deref(), Some(&bank));
    }
    assert_eq!(reparse_core(&core, &view), core);
}

/// GDF parses back on and off; `gdf_per_block` is coded only when the frame
/// spans more than one GDF block, including the 64-sample blocks of a
/// two-tile 64x64-superblock frame (§ 5.18.7.9).
#[test]
fn gdf_params_reach_the_parsed_header() {
    let cases = [
        (64, 64, SuperblockSize::Block64x64, 0, Some(false)),
        (200, 136, SuperblockSize::Block128x128, 0, Some(true)),
        (128, 64, SuperblockSize::Block64x64, 1, Some(true)),
    ];
    for (width, height, sb, cols_log2, per_block) in cases {
        let mut p = params(width, height, BitDepthIdc::Eight, sb);
        p.tools.gdf = true;
        let seq = build_encoder_sequence_header(&p).unwrap();
        let view = seq.clone();
        let tiles = FrameTiles {
            cols_log2,
            ..FrameTiles::default()
        };
        for gdf in [
            None,
            Some(FrameGdf {
                qc_idx: 2,
                scale_idx: 1,
            }),
        ] {
            let filters = FrameFilterParams {
                gdf,
                ..FrameFilterParams::default()
            };
            let core = build_key_frame_header(
                &view,
                120,
                0,
                &filters,
                KeyFrameTxParams::default(),
                &tiles,
            )
            .unwrap();
            let parsed = core.gdf_params.unwrap();
            assert_eq!(parsed.gdf_frame_enable, gdf.is_some());
            if gdf.is_some() {
                assert_eq!(parsed.gdf_per_block, per_block, "{width}x{height}");
                assert_eq!(
                    (parsed.gdf_pic_qc_idx, parsed.gdf_pic_scale_idx),
                    (Some(2), Some(1))
                );
            }
            assert_eq!(reparse_core(&core, &view), core);
        }
    }
}

#[test]
fn rejects_filters_the_sequence_cannot_carry() {
    let seq = build_encoder_sequence_header(&params(
        64,
        64,
        BitDepthIdc::Eight,
        SuperblockSize::Block64x64,
    ))
    .unwrap();
    let view = seq.clone();
    let cdef = FrameFilterParams {
        cdef_damping: 3,
        cdef_strengths: CdefStrengthSets::from_slice(&[CdefStrengthSet::default()]).unwrap(),
        ..FrameFilterParams::default()
    };
    let lr = FrameFilterParams {
        lr_luma_unit_size: Some(64),
        ..FrameFilterParams::default()
    };
    let chroma_only = FrameFilterParams {
        deblocking: [false, false, true, true],
        ..FrameFilterParams::default()
    };
    for filters in [cdef, lr, chroma_only] {
        assert!(matches!(
            build_key_frame_header(
                &view,
                60,
                0,
                &filters,
                KeyFrameTxParams::default(),
                &FrameTiles::default()
            ),
            Err(EncoderHeaderError::Write(_))
        ));
    }
}

#[test]
fn default_tools_are_all_off() {
    let seq = build_encoder_sequence_header(&params(
        64,
        64,
        BitDepthIdc::Eight,
        SuperblockSize::Block64x64,
    ))
    .unwrap();
    let part = seq.partition;
    assert!(!part.enable_sdp && !part.enable_ext_partitions);
    let intra = seq.intra;
    assert!(!intra.enable_cfl_intra && !intra.enable_mrls && !intra.enable_dip);
    let tq = seq.transform_quant_entropy;
    assert!(!tq.enable_tcq && !tq.enable_parity_hiding && !tq.enable_fsc);
    let filter = seq.filter;
    assert!(!filter.enable_cdef && !filter.enable_restoration && !filter.enable_ccso);
    assert_eq!(seq.film_grain_params_present, Some(false));
}

#[test]
fn rejects_out_of_range_inputs() {
    assert!(matches!(
        build_encoder_sequence_header(&params(
            0,
            8,
            BitDepthIdc::Eight,
            SuperblockSize::Block64x64
        )),
        Err(EncoderHeaderError::InvalidDimension { value: 0 })
    ));
    let mut bvp = params(8, 8, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    bvp.tools.max_bvp_drl_bits_minus_1 = 3;
    assert!(build_encoder_sequence_header(&bvp).is_err());
    let seq = build_encoder_sequence_header(&params(
        8,
        8,
        BitDepthIdc::Eight,
        SuperblockSize::Block64x64,
    ))
    .unwrap();
    let view = seq.clone();
    assert!(matches!(
        build_key_frame_header(
            &view,
            0,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default()
        ),
        Err(EncoderHeaderError::InvalidTxParams { .. })
    ));
    assert!(matches!(
        build_key_frame_header(
            &view,
            0,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                delta_q_res: Some(1),
                tx_mode: TxMode::Only4x4,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default()
        ),
        Err(EncoderHeaderError::DeltaQWithoutBaseQIdx)
    ));
    assert!(matches!(
        build_key_frame_header(
            &view,
            256,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default()
        ),
        Err(EncoderHeaderError::InvalidBaseQIdx { .. })
    ));
    for tx in [
        KeyFrameTxParams {
            tx_mode: TxMode::Only4x4,
            reduced_tx_set: 0,
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            tx_mode: TxMode::Select,
            reduced_tx_set: 4,
            ..KeyFrameTxParams::default()
        },
    ] {
        assert!(matches!(
            build_key_frame_header(
                &view,
                60,
                0,
                &FrameFilterParams::default(),
                tx,
                &FrameTiles::default()
            ),
            Err(EncoderHeaderError::InvalidTxParams { .. })
        ));
    }
    for bad in [
        QmSetLevels {
            qm_y: 16,
            qm_u: 0,
            qm_v: 0,
        },
        QmSetLevels {
            qm_y: 10,
            qm_u: 16,
            qm_v: 10,
        },
        QmSetLevels {
            qm_y: 10,
            qm_u: 10,
            qm_v: 16,
        },
    ] {
        let qm = KeyFrameTxParams {
            qm_levels: Some(bad),
            ..KeyFrameTxParams::default()
        };
        assert!(
            build_key_frame_header(
                &view,
                60,
                0,
                &FrameFilterParams::default(),
                qm,
                &FrameTiles::default()
            )
            .is_err()
        );
    }
    for (separate_uv, chroma, input, expected) in [
        (
            true,
            ChromaFormatIdc::Yuv420,
            QmSetLevels {
                qm_y: 14,
                qm_u: 11,
                qm_v: 9,
            },
            QmSetLevels {
                qm_y: 14,
                qm_u: 11,
                qm_v: 9,
            },
        ),
        (
            false,
            ChromaFormatIdc::Yuv420,
            QmSetLevels {
                qm_y: 14,
                qm_u: 11,
                qm_v: 9,
            },
            QmSetLevels {
                qm_y: 14,
                qm_u: 11,
                qm_v: 11,
            },
        ),
        (
            true,
            ChromaFormatIdc::Monochrome,
            QmSetLevels {
                qm_y: 13,
                qm_u: 11,
                qm_v: 9,
            },
            QmSetLevels {
                qm_y: 13,
                qm_u: 0,
                qm_v: 0,
            },
        ),
    ] {
        let mut p = params(200, 136, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.chroma = chroma;
        p.tools.plane_delta_q = if separate_uv { [0, 1, 0] } else { [0; 3] };
        let qm_seq = build_encoder_sequence_header(&p).unwrap();
        let tx = KeyFrameTxParams {
            qm_levels: Some(input),
            ..KeyFrameTxParams::default()
        };
        let core = build_key_frame_header(
            &qm_seq,
            80,
            0,
            &FrameFilterParams::default(),
            tx,
            &FrameTiles::default(),
        )
        .unwrap();
        assert_eq!(core.setup_qm_params.unwrap().levels[0], expected);
        assert_eq!(reparse_core(&core, &qm_seq), core);
    }
}

#[test]
fn temporal_unit_carries_delimiter_sequence_and_frame() {
    let seq = build_encoder_sequence_header(&params(
        17,
        9,
        BitDepthIdc::Eight,
        SuperblockSize::Block64x64,
    ))
    .unwrap();
    let view = seq.clone();
    let core = build_key_frame_header(
        &view,
        60,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let tile = [0x12, 0x34, 0x56];
    for (with_seq, expected) in [
        (
            true,
            vec![
                ObuType::TemporalDelimiter,
                ObuType::SequenceHeader,
                ObuType::ClosedLoopKey,
            ],
        ),
        (
            false,
            vec![ObuType::TemporalDelimiter, ObuType::ClosedLoopKey],
        ),
    ] {
        let unit = encode_key_frame_temporal_unit(
            &seq,
            &core,
            with_seq,
            (&[&tile], 1),
            (&[], &[]),
            ExtendedLayerId::BASE,
        )
        .unwrap();
        let parsed = parse_annex_b_obus_partial(&unit);
        assert!(parsed.error.is_none());
        let types: Vec<_> = parsed.obus.iter().map(|o| o.header.obu_type).collect();
        assert_eq!(types, expected);
        let frame = parsed.obus.last().unwrap();
        assert!(frame.payload.ends_with(&tile));
    }
    assert!(
        encode_key_frame_temporal_unit(
            &seq,
            &core,
            true,
            (&[&[]], 1),
            (&[], &[]),
            ExtendedLayerId::BASE,
        )
        .is_err()
    );
}

/// A 200x136 frame with 64x64 superblocks has 4 superblock columns and 3 rows,
/// so the last layout is capped at 4x3 tiles.
#[test]
fn uniform_tiles_round_trip_through_header_and_tile_group() {
    let seq = build_encoder_sequence_header(&params(
        200,
        136,
        BitDepthIdc::Eight,
        SuperblockSize::Block64x64,
    ))
    .unwrap();
    let view = seq.clone();
    for (cols_log2, rows_log2, cols, rows) in [
        (0, 0, 1, 1),
        (1, 0, 2, 1),
        (0, 1, 1, 2),
        (1, 1, 2, 2),
        (2, 1, 4, 2),
        (6, 6, 4, 3),
    ] {
        let tiles = FrameTiles {
            cols_log2,
            rows_log2,
            size_bytes: 2,
            middle_cdf_update_tile: false,
            cdf_update_tile_id: None,
            reuse_tile_info: true,
            explicit: None,
        };
        let key = |tiles| {
            build_key_frame_header(
                &view,
                60,
                0,
                &FrameFilterParams::default(),
                KeyFrameTxParams::default(),
                &tiles,
            )
            .unwrap()
        };
        let core = key(tiles);
        let info = core.tile_info.as_ref().unwrap();
        assert_eq!((info.tile_cols, info.tile_rows), (cols, rows));
        assert_eq!(info.context_update_tile_id, 0);
        let middle = key(FrameTiles {
            middle_cdf_update_tile: true,
            ..tiles
        });
        let middle_info = middle.tile_info.as_ref().unwrap();
        assert_eq!(middle_info.context_update_tile_id, cols * rows / 2);
        assert_eq!(reparse_core(&middle, &view), middle);
        let multi = cols * rows > 1;
        assert_eq!(info.tile_size_bytes, multi.then_some(2));
        assert_eq!(reparse_core(&core, &view), core);

        let data: Vec<Vec<u8>> = (0..cols * rows)
            .map(|tile| vec![tile as u8 + 1; 3 + 70 * tile as usize])
            .collect();
        let slices: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
        let unit = encode_key_frame_temporal_unit(
            &seq,
            &core,
            false,
            (&slices, 1),
            (&[], &[]),
            ExtendedLayerId::BASE,
        )
        .unwrap();
        let parsed = parse_annex_b_obus_partial(&unit);
        assert!(parsed.error.is_none());
        let payload = parsed.obus.last().unwrap().payload;
        let mut reader = BitReader::new(payload, ByteOffset::new(0));
        assert_eq!(reader.read_bit().unwrap(), 1, "is_first_tile_group");
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)).unwrap();
        let mut header = init_core_from_prefix(&prefix, ObuType::ClosedLoopKey, true);
        parse_core_body(&mut reader, &mut header, &view, None, None).unwrap();
        assert_eq!(header.tile_info, core.tile_info);
        let layout = splot_core::headers::tile_group::TileGroupLayout::new(
            cols,
            rows,
            info.tile_cols_log2,
            info.tile_rows_log2,
        );
        let structure = splot_core::headers::tile_group::parse_tile_group_structure(
            &mut reader,
            layout,
            payload.len() as u64,
        )
        .unwrap();
        assert_eq!((structure.tg_start, structure.tg_end), (0, cols * rows - 1));
        let start = structure.header_bytes.unwrap() as usize;
        let framing = splot_core::headers::tile_group::parse_tile_group_framing(
            &payload[start..],
            0,
            cols * rows - 1,
            info.tile_size_bytes.unwrap_or(1),
            false,
        );
        assert!(framing.defect.is_none());
        let sizes: Vec<u64> = framing.tiles.iter().map(|tile| tile.tile_size).collect();
        let expected: Vec<u64> = data.iter().map(|tile| tile.len() as u64).collect();
        assert_eq!(sizes, expected);
        assert_eq!(
            framing,
            splot_core::headers::tile_group::TileGroupFraming::tiles(
                &expected,
                2.min(1 + u32::from(multi))
            )
        );
    }
}

/// Explicit starts code `uniform_tile_spacing_flag = 0` and read back as the
/// same tile edges: 64x64 superblocks, and the 128x128 superblocks of a key
/// frame of a 256x256 sequence, which codes each start doubled. Starts outside
/// the frame, unordered starts, a uniform log2 beside starts and a header cut
/// before its end are refused.
#[test]
fn explicit_tiles_round_trip_and_bad_starts_are_refused() {
    let starts = |values: &[u32]| TileStarts::from_iter_checked(values.iter().copied()).unwrap();
    for (sb_size, (width, height), [cols, rows], mi_cols) in [
        (
            SuperblockSize::Block64x64,
            (200, 136),
            [starts(&[0, 1]), starts(&[0, 2])],
            vec![0, 16, 50],
        ),
        (
            SuperblockSize::Block256x256,
            (520, 300),
            [starts(&[0, 1, 2]), starts(&[0, 1])],
            vec![0, 64, 128, 130],
        ),
    ] {
        let seq =
            build_encoder_sequence_header(&params(width, height, BitDepthIdc::Eight, sb_size))
                .unwrap();
        let view = seq.clone();
        let key = |tiles| {
            build_key_frame_header(
                &view,
                60,
                0,
                &FrameFilterParams::default(),
                KeyFrameTxParams::default(),
                &tiles,
            )
        };
        let tiles = FrameTiles {
            explicit: Some([cols, rows]),
            middle_cdf_update_tile: true,
            ..FrameTiles::default()
        };
        assert!(tiles.check(&view).is_ok());
        let core = key(tiles).unwrap();
        let info = core.tile_info.as_ref().unwrap();
        assert!(!info.tile_params.unwrap().uniform_spacing);
        assert_eq!(info.mi_col_starts[..], mi_cols[..]);
        assert_eq!(info.tile_rows as usize, rows.len());
        assert_eq!(
            info.context_update_tile_id,
            info.tile_cols * info.tile_rows / 2
        );
        assert_eq!(reparse_core(&core, &view), core);

        let bytes = key_frame_header_bits(
            &view,
            (60, tiles),
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            true,
        )
        .unwrap();
        let cut = &bytes[..bytes.len() / 2];
        let mut reader = BitReader::new(cut, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)).unwrap();
        let mut header = init_core_from_prefix(&prefix, ObuType::ClosedLoopKey, true);
        assert!(parse_core_body(&mut reader, &mut header, &view, None, None).is_err());

        let bad_cols = |values: &[u32]| FrameTiles {
            explicit: Some([starts(values), rows]),
            ..tiles
        };
        for bad in [
            bad_cols(&[0, 9]),
            bad_cols(&[0, 1, 1]),
            bad_cols(&[1]),
            FrameTiles {
                cols_log2: 1,
                ..tiles
            },
        ] {
            assert!(bad.check(&view).is_err(), "{bad:?}");
            assert!(key(bad).is_err(), "{bad:?}");
        }
    }
}

/// `df_par_bits_extra` widens `df_par_bits_minus_2` (§ 5.4.10): a key frame
/// codes the widest luma `DfDeltaQ` pair of `f(5)` and parses it back; `3`
/// does not fit `f(2)`; a cut sequence header does not parse.
#[test]
fn wide_deblocking_offsets_parse_back() {
    let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.df_par_bits_extra = 2;
    let seq = build_encoder_sequence_header(&p).unwrap();
    assert_eq!(seq.filter.df_par_bits_minus_2, 3);
    assert_eq!(reparse_sequence(&seq), seq);
    let view = seq.clone();
    let filters = FrameFilterParams {
        deblocking: [true, true, false, false],
        deblocking_delta_q: [-16, 15, 0, 0],
        ..FrameFilterParams::default()
    };
    let core = build_key_frame_header(
        &view,
        90,
        0,
        &filters,
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let deblocking = core.deblocking_filter_params.unwrap();
    assert_eq!(deblocking.df_delta_q[..2], [-16, 15]);
    assert_eq!(reparse_core(&core, &view), core);
    p.tools.df_par_bits_extra = 3;
    assert!(build_encoder_sequence_header(&p).is_err());
    p.tools.df_par_bits_extra = 2;
    let bytes = sequence_header_bits(&p).unwrap();
    let cut = &bytes[..bytes.len() - 2];
    assert!(parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0))).is_err());
}

/// `num_ref_frames` codes `explicit_num_ref_frames` and
/// `num_ref_frames_minus_1` (§ 5.4.6): the parsed sequence has 1, 3 or 16
/// slots, and inter headers code `refresh_frame_flags` in `NumRefFrames` bits
/// and `frame_to_refresh` in `CeilLog2(NumRefFrames)` bits. 0 and 17 slots are
/// rejected, and a cut sequence header does not parse.
#[test]
fn explicit_slot_counts_reach_the_parsed_sequence() {
    let stream = |num_ref_frames, short_refresh| EncoderStreamParams {
        tools: EncoderToolFlags {
            num_ref_frames,
            short_refresh,
            ..EncoderToolFlags::default()
        },
        ..params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64)
    };
    for slots in [1, 3, 16] {
        for short in [false, true] {
            let seq = build_encoder_sequence_header(&stream(Some(slots), short)).unwrap();
            assert_eq!(seq.inter.num_ref_frames, slots);
            let view = seq.clone();
            assert_eq!(view.inter.num_ref_frames, slots);
            let bytes = sequence_header_bits(&stream(Some(slots), short)).unwrap();
            let cut = &bytes[..bytes.len() - 1];
            let parsed = parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0)));
            assert!(parsed.map_or(true, |header| !header.is_fully_parsed()));
        }
    }
    for slots in [0, 17] {
        assert!(build_encoder_sequence_header(&stream(Some(slots), false)).is_err());
    }
}

/// `long_term_frame_id_bits` reaches the parsed sequence (§ 5.4.6) and a key
/// frame codes `long_term_id_plus_1` in that many bits (§ 5.18.2): `LongTermId`
/// is `long_term_id_plus_1 - 1` (`-1` for none). An id that does not fit and
/// 8 bits are rejected, and a cut sequence header does not parse.
#[test]
fn key_frames_code_their_long_term_ids() {
    let stream = |bits| EncoderStreamParams {
        tools: EncoderToolFlags {
            long_term_frame_id_bits: bits,
            ..EncoderToolFlags::default()
        },
        ..params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64)
    };
    for bits in [1, 3, 7] {
        let seq = build_encoder_sequence_header(&stream(bits)).unwrap();
        assert_eq!(seq.inter.long_term_frame_id_bits, bits);
        let view = seq.clone();
        let key = |long_term_id_plus_1| {
            let tx = KeyFrameTxParams {
                long_term_id_plus_1,
                ..KeyFrameTxParams::default()
            };
            build_key_frame_header(
                &view,
                60,
                0,
                &FrameFilterParams::default(),
                tx,
                &FrameTiles::default(),
            )
        };
        for plus_1 in [0, 1, (1 << bits) - 1] {
            let id = key(plus_1).unwrap().long_term_id;
            assert_eq!(id, Some(plus_1 as i32 - 1), "{bits} {plus_1}");
        }
        assert!(key(1 << bits).is_err());
        let bytes = sequence_header_bits(&stream(bits)).unwrap();
        let cut = &bytes[..bytes.len() - 1];
        let parsed = parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0)));
        assert!(parsed.map_or(true, |header| !header.is_fully_parsed()));
    }
    assert!(build_encoder_sequence_header(&stream(8)).is_err());
}

#[test]
fn plane_delta_q_reaches_the_parsed_headers() {
    let stream = |chroma, plane_delta_q| EncoderStreamParams {
        chroma,
        tools: EncoderToolFlags {
            plane_delta_q,
            ..EncoderToolFlags::default()
        },
        ..params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64)
    };
    let key = |view: &SequenceHeader, plane_delta_q| {
        let tx = KeyFrameTxParams {
            plane_delta_q,
            ..KeyFrameTxParams::default()
        };
        let filters = FrameFilterParams::default();
        build_key_frame_header(view, 90, 0, &filters, tx, &FrameTiles::default())
    };
    let chromas = [
        ChromaFormatIdc::Yuv420,
        ChromaFormatIdc::Yuv444,
        ChromaFormatIdc::Monochrome,
    ];
    for chroma in chromas {
        let mono = chroma == ChromaFormatIdc::Monochrome;
        for d in [[-5, 0, 0], [0, 7, 7], [0, 0, -9], [-64, 63, -2], [3, 4, 4]] {
            let seq = build_encoder_sequence_header(&stream(chroma, d)).unwrap();
            assert_eq!(reparse_sequence(&seq), seq);
            let view = seq.clone();
            let quant = &view.transform_quant_entropy;
            assert_eq!(quant.y_dc_delta_q_enabled, d[0] != 0);
            assert_eq!(quant.uv_ac_delta_q_enabled, !mono && d[1..] != [0, 0]);
            assert_eq!(quant.separate_uv_delta_q, !mono && d[1] != d[2]);
            let core = key(&view, d).unwrap();
            assert_eq!(reparse_core(&core, &view), core);
            let q = core.quantization_params.unwrap();
            let [y, u, v] = d.map(i32::from);
            let [u, v] = if mono { [0, 0] } else { [u, v] };
            let got = [
                q.delta_q_y_dc,
                q.delta_q_u_dc,
                q.delta_q_u_ac,
                q.delta_q_v_dc,
            ];
            assert_eq!((got, q.delta_q_v_ac), ([y, u, u, v], v), "{chroma:?} {d:?}");
            let bytes = key_frame_header_bits(
                &view,
                (90, FrameTiles::default()),
                0,
                &FrameFilterParams::default(),
                KeyFrameTxParams {
                    plane_delta_q: d,
                    ..KeyFrameTxParams::default()
                },
                true,
            )
            .unwrap();
            for len in 0..core.consumed_bits.div_ceil(8) as usize {
                let mut cut = BitReader::new(&bytes[..len], ByteOffset::new(0));
                let parsed =
                    parse_frame_header_prefix(&mut cut, ObuType::ClosedLoopKey, Some(true))
                        .and_then(|prefix| {
                            let mut core =
                                init_core_from_prefix(&prefix, ObuType::ClosedLoopKey, true);
                            parse_core_body(&mut cut, &mut core, &view, None, None)?;
                            Ok(core.status)
                        });
                let complete = FrameHeaderParseStatus::IntraHeaderComplete;
                assert!(parsed != Ok(complete), "{d:?} cut at {len}");
            }
        }
        let off = build_encoder_sequence_header(&stream(chroma, [0; 3])).unwrap();
        assert!(key(&off, [-1, 0, 0]).is_err());
        let y_only = build_encoder_sequence_header(&stream(chroma, [2, 0, 0])).unwrap();
        let y_only = y_only.clone();
        assert_ne!(key(&y_only, [2, 1, 1]).is_err(), mono);
        assert!(key(&y_only, [64, 0, 0]).is_err());
    }
}

/// `base_q_idx = 0` with `ONLY_4X4` parses back as `CodedLossless` without
/// TCQ or parity hiding (§ 5.18.2, § 5.18.8.1); a lossless frame refuses a
/// segmentation and quantizer matrices.
#[test]
fn lossless_key_frame_parses_as_coded_lossless() {
    for bit_depth in [BitDepthIdc::Eight, BitDepthIdc::Ten] {
        let mut p = params(96, 64, bit_depth, SuperblockSize::Block64x64);
        p.tools.cdef = true;
        p.tools.loop_restoration = true;
        p.tools.ccso = true;
        let seq = build_encoder_sequence_header(&p).unwrap();
        let view = seq.clone();
        let lossless = KeyFrameTxParams {
            tx_mode: TxMode::Only4x4,
            ..KeyFrameTxParams::default()
        };
        let build = |tx| {
            build_key_frame_header(
                &view,
                0,
                0,
                &FrameFilterParams::default(),
                tx,
                &FrameTiles::default(),
            )
        };
        let core = reparse_core(&build(lossless).unwrap(), &view);
        let info = core.lossless_info.unwrap();
        assert!(info.coded_lossless && !info.allow_tcq && !info.allow_parity_hiding);
        assert_eq!(
            core.intra_tail.map(|tail| tail.tx_mode),
            Some(TxMode::Only4x4)
        );
        for (tx, what) in [
            (
                KeyFrameTxParams {
                    qm_levels: Some(QmSetLevels {
                        qm_y: 4,
                        qm_u: 4,
                        qm_v: 4,
                    }),
                    ..lossless
                },
                "quantizer matrices",
            ),
            (
                KeyFrameTxParams {
                    segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
                    ..lossless
                },
                "segmentation",
            ),
            (
                KeyFrameTxParams {
                    plane_delta_q: [0, -2, 0],
                    ..lossless
                },
                "plane quantizer deltas",
            ),
        ] {
            assert!(
                matches!(build(tx), Err(EncoderHeaderError::LosslessWith { what: w }) if w == what)
            );
        }
    }
}

/// A cropping window codes `seq_cropping_window_present_flag` and its four
/// offsets (§ 5.4.1); a window that leaves no visible sample, an offset past
/// the frame or a 4:2:0 left offset inside a chroma sample (§ 6.17.4.4) is
/// refused; a header cut inside the offsets does not parse.
#[test]
fn cropping_window_reaches_the_parsed_header() {
    let mut p = params(64, 36, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    let window = CroppingWindow {
        left: 2,
        right: 61,
        top: 0,
        bottom: 35,
    };
    p.tools.crop = Some(window);
    let seq = build_encoder_sequence_header(&p).unwrap();
    assert!(seq.general.seq_cropping_window_present_flag);
    assert_eq!(seq.general.cropping_window, window);
    assert_eq!(reparse_sequence(&seq), seq);
    let bytes = sequence_header_bits(&p).unwrap();
    let cut = &bytes[..6];
    assert!(parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0))).is_err());
    for bad in [
        CroppingWindow {
            left: 2,
            right: 62,
            ..window
        },
        CroppingWindow {
            bottom: 36,
            top: 0,
            ..window
        },
        CroppingWindow {
            top: 18,
            bottom: 18,
            ..window
        },
        CroppingWindow { left: 1, ..window },
    ] {
        p.tools.crop = Some(bad);
        assert!(matches!(
            build_encoder_sequence_header(&p),
            Err(EncoderHeaderError::InvalidCroppingWindow { .. })
        ));
    }
    p.tools.crop = None;
    let plain = build_encoder_sequence_header(&p).unwrap();
    assert!(!plain.general.seq_cropping_window_present_flag);
}

/// `max_tlayer_id` reaches the parsed sequence with
/// `tlayer_dependency_present_flag = 0` and the default `TLayerDependencyMap`
/// (§ 5.4.1); 4 does not fit `f(2)`; a cut sequence header does not parse.
#[test]
fn max_tlayer_id_reaches_the_parsed_sequence() {
    use splot_core::headers::sequence::TLayerDependencyMap;
    use splot_core::types::EmbeddedLayerId;
    let stream = |max_tlayer_id| EncoderStreamParams {
        tools: EncoderToolFlags {
            max_tlayer_id: TemporalLayerId::from_bits(max_tlayer_id),
            ..EncoderToolFlags::default()
        },
        ..params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64)
    };
    for max in 0..=3 {
        let seq = build_encoder_sequence_header(&stream(max)).unwrap();
        let max_id = TemporalLayerId::from_bits(max);
        assert_eq!(seq.general.max_tlayer_id, max_id);
        assert!(!seq.general.tlayer_dependency_present_flag);
        let default = TLayerDependencyMap::default_for(max_id, EmbeddedLayerId::BASE);
        assert_eq!(seq.general.tlayer_dependency_map, default);
        assert_eq!(seq.clone().general.tlayer_dependency_map, default);
        let bytes = sequence_header_bits(&stream(max)).unwrap();
        let cut = &bytes[..bytes.len() - 1];
        let parsed = parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0)));
        assert!(parsed.map_or(true, |header| !header.is_fully_parsed()));
    }
    assert!(build_encoder_sequence_header(&stream(4)).is_err());
}

/// Annex A.2 Table A.1: the chroma formats each profile allows.
fn table_a1_allows(profile: u8, chroma: ChromaFormatIdc) -> bool {
    use ChromaFormatIdc::{Monochrome, Yuv420, Yuv422, Yuv444};
    match profile {
        0..=2 => matches!(chroma, Monochrome | Yuv420),
        3 => matches!(chroma, Monochrome | Yuv420 | Yuv422),
        4 => matches!(chroma, Monochrome | Yuv420 | Yuv444),
        31 => true,
        _ => false,
    }
}

#[test]
fn requested_profile_reaches_the_parsed_header_or_is_refused() {
    use ChromaFormatIdc::{Monochrome, Yuv420, Yuv422, Yuv444};
    let mut p = params(64, 64, BitDepthIdc::Ten, SuperblockSize::Block64x64);
    for (chroma, lowest) in [(Monochrome, 0), (Yuv420, 0), (Yuv422, 3), (Yuv444, 4)] {
        p.chroma = chroma;
        p.tools.profile = None;
        let seq = build_encoder_sequence_header(&p).unwrap();
        assert_eq!(seq.general.seq_profile_idc.get(), lowest, "{chroma:?}");
        for value in 0..=31 {
            p.tools.profile = Some(ProfileIdc::from_bits(value));
            let built = build_encoder_sequence_header(&p);
            if table_a1_allows(value, chroma) {
                let seq = built.unwrap();
                assert_eq!(seq.general.seq_profile_idc.get(), value);
                assert_eq!(seq.general.chroma_format_idc, chroma);
                assert_eq!(reparse_sequence(&seq), seq);
            } else {
                assert!(
                    matches!(built, Err(EncoderHeaderError::InvalidProfile { profile, .. }) if profile.get() == value),
                    "{value} {chroma:?}"
                );
            }
        }
    }
    p.chroma = Yuv420;
    p.tools.profile = Some(ProfileIdc::Configurable);
    let bytes = sequence_header_bits(&p).unwrap();
    assert!(parse_sequence_header(&mut BitReader::new(&bytes[..1], ByteOffset::new(0))).is_err());
}

#[test]
fn requested_level_and_tier_reach_the_parsed_header_or_are_refused() {
    let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    let default_bytes = sequence_header_bits(&p).unwrap();
    p.tools.level = Some(LevelIdx::from_bits(31));
    assert_eq!(sequence_header_bits(&p).unwrap(), default_bytes);
    let mut header_bits = Vec::new();
    for (level, tier) in [
        (0, Tier::Main),
        (3, Tier::Main),
        (4, Tier::Main),
        (4, Tier::High),
        (21, Tier::High),
        (31, Tier::High),
    ] {
        p.tools.level = Some(LevelIdx::from_bits(level));
        p.tools.tier = tier;
        let seq = build_encoder_sequence_header(&p).unwrap();
        assert_eq!(seq.general.seq_level_idx.get(), level);
        assert_eq!(seq.general.seq_tier, tier);
        assert_eq!(reparse_sequence(&seq), seq);
        let bytes = sequence_header_bits(&p).unwrap();
        assert!(
            parse_sequence_header(&mut BitReader::new(&bytes[..1], ByteOffset::new(0))).is_err()
        );
        header_bits.push(bytes);
    }
    assert_ne!(header_bits[2], header_bits[3]);
    for (level, tier) in [
        (22, Tier::Main),
        (30, Tier::Main),
        (32, Tier::Main),
        (3, Tier::High),
        (0, Tier::High),
    ] {
        p.tools.level = Some(LevelIdx::from_bits(level));
        p.tools.tier = tier;
        assert!(
            matches!(build_encoder_sequence_header(&p), Err(EncoderHeaderError::InvalidLevel { level: l, .. }) if l.get() == level),
            "{level} {tier:?}"
        );
    }
}

/// The initial display delay and the decoder model (§ 5.4.1, § 5.4.13) reach
/// the parsed header; a header cut inside `num_units_in_decoding_tick` does
/// not parse; `seq_decoder_model_info()` without a decoding tick, a zero
/// tick and any of them in a single-picture header are refused.
#[test]
fn decoder_model_reaches_the_parsed_header_or_is_refused() {
    let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    let plain = sequence_header_bits(&p).unwrap();
    let info = SequenceDecoderModelInfo {
        decoder_buffer_delay: 45_000,
        encoder_buffer_delay: 45_000,
        low_delay_mode_flag: false,
    };
    p.tools.initial_display_delay_minus_1 = Some(3);
    p.tools.num_units_in_decoding_tick = Some(1001);
    p.tools.decoder_model_info = Some(info);
    let seq = build_encoder_sequence_header(&p).unwrap();
    let general = &seq.general;
    assert_eq!(general.seq_initial_display_delay_minus_1, Some(3));
    assert!(general.decoder_model_info_present_flag);
    assert_eq!(general.num_units_in_decoding_tick, Some(1001));
    assert!(general.seq_decoder_model_info_present_flag);
    assert_eq!(general.decoder_model_info, Some(info));
    assert_eq!(reparse_sequence(&seq), seq);
    let bytes = sequence_header_bits(&p).unwrap();
    assert!(bytes.len() > plain.len());
    let cut = &bytes[..plain.len() - 1];
    assert!(parse_sequence_header(&mut BitReader::new(cut, ByteOffset::new(0))).is_err());

    p.tools.decoder_model_info = None;
    let seq = build_encoder_sequence_header(&p).unwrap();
    assert!(seq.general.decoder_model_info_present_flag);
    assert!(!seq.general.seq_decoder_model_info_present_flag);
    p.tools.num_units_in_decoding_tick = None;
    p.tools.decoder_model_info = Some(info);
    let refused = |p: &EncoderStreamParams| {
        matches!(
            build_encoder_sequence_header(p),
            Err(EncoderHeaderError::Write(
                WriteError::NonCanonicalSequenceValue {
                    what: "decoder_model_info_present_flag"
                }
            ))
        )
    };
    assert!(refused(&p));
    p.tools.num_units_in_decoding_tick = Some(0);
    assert!(refused(&p));
    p.tools.num_units_in_decoding_tick = None;
    p.tools.decoder_model_info = None;
    p.tools.single_picture = true;
    assert!(refused(&p));
    p.tools.initial_display_delay_minus_1 = None;
    p.tools.num_units_in_decoding_tick = Some(1);
    assert!(refused(&p));
}

/// Positive, negative and EOF coverage for `seq_lcr_id`, local LCR, local OPS,
/// and the pre-sequence OBU slot of [`encode_key_frame_temporal_unit`]
/// (§ 5.4.1, § 5.8.2, § 5.10, § 5.11, § 7.3.6).
#[test]
fn local_lcr_and_ops_round_trip_negative_and_eof() {
    use crate::headers::{encode_local_lcr_obu, encode_local_ops_obu};
    use splot_core::headers::layer_config_record::{
        LayerConfigurationRecord, parse_layer_config_record,
    };
    use splot_core::headers::operating_point_set::{OpsMlayerSource, parse_operating_point_set};
    use splot_core::obu::finish_obu_payload;

    for (chroma, profile, level, tier, max_tlayer) in [
        (
            ChromaFormatIdc::Yuv420,
            None,
            None,
            Tier::Main,
            TemporalLayerId::BASE,
        ),
        (
            ChromaFormatIdc::Yuv444,
            Some(ProfileIdc::from_bits(4)),
            Some(LevelIdx::from_bits(8)),
            Tier::High,
            TemporalLayerId::from_bits(2),
        ),
        (
            ChromaFormatIdc::Yuv420,
            Some(ProfileIdc::from_bits(0)),
            Some(LevelIdx::from_bits(4)),
            Tier::Main,
            TemporalLayerId::from_bits(3),
        ),
    ] {
        let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.chroma = chroma;
        p.tools.profile = profile;
        p.tools.level = level;
        p.tools.tier = tier;
        p.tools.max_tlayer_id = max_tlayer;
        p.tools.seq_lcr_id = LcrId::from_bits(1);
        let seq = build_encoder_sequence_header(&p).unwrap();
        assert_eq!(seq.general.seq_lcr_id, LcrId::from_bits(1));
        assert_eq!(reparse_sequence(&seq), seq);

        let lcr_bytes = encode_local_lcr_obu(&seq, ExtendedLayerId::BASE).unwrap();
        let parsed_lcr = parse_annex_b_obus_partial(&lcr_bytes);
        assert!(parsed_lcr.error.is_none());
        assert_eq!(parsed_lcr.obus.len(), 1);
        let lcr_obu = &parsed_lcr.obus[0];
        assert_eq!(lcr_obu.header.obu_type, ObuType::LayerConfigurationRecord);
        assert!(!lcr_obu.header.has_header_extension);
        assert_eq!(lcr_obu.header.temporal_layer_id, TemporalLayerId::BASE);
        assert_eq!(lcr_obu.header.embedded_layer_id, EmbeddedLayerId::BASE);
        assert_eq!(lcr_obu.header.extended_layer_id.get(), 0);
        let mut reader = BitReader::new(lcr_obu.payload, lcr_obu.payload_offset());
        let lcr = parse_layer_config_record(&mut reader, lcr_obu.header.extended_layer_id).unwrap();
        finish_obu_payload(&mut reader, lcr_obu.payload, true).unwrap();
        assert!(!lcr.has_nonzero_reserved_bits());
        let LayerConfigurationRecord::Local(local) = lcr else {
            panic!("expected local LCR");
        };
        assert_eq!(local.global_id, 0);
        assert_eq!(local.local_id, 1);
        assert!(local.profile_tier_level_info_present);
        assert!(!local.local_atlas_id_present);
        let ptl = local.seq_ptl_info.unwrap();
        assert_eq!(ptl.seq_profile_idc, seq.general.seq_profile_idc);
        assert_eq!(ptl.max_level_idx, seq.general.seq_level_idx.get());
        assert_eq!(ptl.tier_flag, seq.general.seq_tier == Tier::High);
        assert_eq!(ptl.max_mlayer_count, 1);
        assert!(local.xlayer_info.rep_info.is_none());
        assert!(local.xlayer_info.purpose_id.is_none());
        assert!(local.xlayer_info.color_info.is_none());
        assert!(local.xlayer_info.embedded_layer_info.is_none());

        for cut in 0..lcr_obu.payload.len() {
            let mut r = BitReader::new(&lcr_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_layer_config_record(&mut r, lcr_obu.header.extended_layer_id)
                .and_then(|_| finish_obu_payload(&mut r, &lcr_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated LCR at {cut} bytes must fail");
        }

        let ops_bytes = encode_local_ops_obu(&seq, ExtendedLayerId::BASE).unwrap();
        let parsed_ops = parse_annex_b_obus_partial(&ops_bytes);
        assert!(parsed_ops.error.is_none());
        assert_eq!(parsed_ops.obus.len(), 1);
        let ops_obu = &parsed_ops.obus[0];
        assert_eq!(ops_obu.header.obu_type, ObuType::OperatingPointSet);
        assert!(!ops_obu.header.has_header_extension);
        assert_eq!(ops_obu.header.temporal_layer_id, TemporalLayerId::BASE);
        assert_eq!(ops_obu.header.embedded_layer_id, EmbeddedLayerId::BASE);
        assert_eq!(ops_obu.header.extended_layer_id.get(), 0);
        let mut reader = BitReader::new(ops_obu.payload, ops_obu.payload_offset());
        let ops = parse_operating_point_set(&mut reader, ops_obu.header.extended_layer_id).unwrap();
        finish_obu_payload(&mut reader, ops_obu.payload, true).unwrap();
        assert!(!ops.has_nonzero_local_reserved_bits());
        assert!(ops.reset_flag);
        assert_eq!(ops.ops_id, 0);
        assert_eq!(ops.ops_cnt, max_tlayer.get() + 1);
        assert!(!ops.intent_present);
        assert!(ops.ptl_present);
        assert!(!ops.color_info_present);
        assert_eq!(ops.payloads.len(), usize::from(max_tlayer.get() + 1));
        for (i, payload) in ops.payloads.iter().enumerate() {
            assert_eq!(payload.index, i as u8);
            assert!(!payload.has_size_mismatch());
            assert!(payload.decoder_model_info.is_none());
            assert!(payload.initial_display_delay_minus_1.is_none());
            assert_eq!(payload.xlayer_entries.len(), 1);
            let entry = &payload.xlayer_entries[0];
            let entry_ptl = entry.ptl_info.as_ref().unwrap();
            assert_eq!(entry_ptl.seq_profile_idc, seq.general.seq_profile_idc);
            assert_eq!(entry_ptl.level_idx, seq.general.seq_level_idx.get());
            assert_eq!(entry_ptl.tier_flag, seq.general.seq_tier == Tier::High);
            assert_eq!(entry_ptl.mlayer_count, 1);
            let OpsMlayerSource::Explicit(mlayer) = &entry.mlayer else {
                panic!("expected explicit mlayer info");
            };
            assert_eq!(mlayer.mlayer_map, 1);
            assert_eq!(mlayer.tlayer_maps, vec![(0, (1u8 << (i + 1)) - 1)]);
        }

        for cut in 0..ops_obu.payload.len() {
            let mut r = BitReader::new(&ops_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_operating_point_set(&mut r, ops_obu.header.extended_layer_id)
                .and_then(|_| finish_obu_payload(&mut r, &ops_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated OPS at {cut} bytes must fail");
        }

        let view = seq.clone();
        let core = build_key_frame_header(
            &view,
            60,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        let pre_seq = [lcr_bytes, ops_bytes].concat();
        let unit = encode_key_frame_temporal_unit(
            &seq,
            &core,
            true,
            (&[&[0x11, 0x22]], 1),
            (&pre_seq, &[]),
            ExtendedLayerId::BASE,
        )
        .unwrap();
        let types: Vec<_> = parse_annex_b_obus_partial(&unit)
            .obus
            .iter()
            .map(|o| o.header.obu_type)
            .collect();
        assert_eq!(
            types,
            [
                ObuType::TemporalDelimiter,
                ObuType::LayerConfigurationRecord,
                ObuType::OperatingPointSet,
                ObuType::SequenceHeader,
                ObuType::ClosedLoopKey,
            ]
        );
    }

    let mut bad = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    let seq_no_lcr = build_encoder_sequence_header(&bad).unwrap();
    assert!(encode_local_lcr_obu(&seq_no_lcr, ExtendedLayerId::BASE).is_err());

    bad.tools.seq_lcr_id = LcrId::from_bits(8);
    assert!(build_encoder_sequence_header(&bad).is_err());

    bad.tools.seq_lcr_id = LcrId::from_bits(1);
    bad.tools.single_picture = true;
    assert!(build_encoder_sequence_header(&bad).is_err());

    bad.tools.seq_lcr_id = LcrId::from_bits(0);
    let seq_single = build_encoder_sequence_header(&bad).unwrap();
    assert!(encode_local_lcr_obu(&seq_single, ExtendedLayerId::BASE).is_err());
    assert!(encode_local_ops_obu(&seq_single, ExtendedLayerId::BASE).is_err());
}

/// Positive, negative and EOF coverage for `max_mlayer_id = 1` in the sequence
/// header, CLK explicit `refresh_frame_flags`, local LCR
/// `lcr_embedded_layer_info` (§ 5.8.8), and local OPS embedded-layer operating
/// points (§ 5.10, § 5.11).
#[test]
fn embedded_layers_sequence_clk_lcr_ops_round_trip_negative_and_eof() {
    use crate::headers::{encode_local_lcr_obu, encode_local_ops_obu};
    use splot_core::headers::layer_config_record::{
        LayerConfigurationRecord, parse_layer_config_record,
    };
    use splot_core::headers::operating_point_set::{OpsMlayerSource, parse_operating_point_set};
    use splot_core::obu::finish_obu_payload;

    for (chroma, expected_profile, short_refresh) in [
        (ChromaFormatIdc::Yuv420, ProfileIdc::Main420Ip1, false),
        (ChromaFormatIdc::Yuv420, ProfileIdc::Main420Ip1, true),
        (ChromaFormatIdc::Yuv422, ProfileIdc::Main422Ip1, false),
        (ChromaFormatIdc::Yuv444, ProfileIdc::Main444Ip1, false),
    ] {
        let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.chroma = chroma;
        p.tools.max_mlayer_id = EmbeddedLayerId::from_bits(1);
        p.tools.seq_lcr_id = LcrId::from_bits(1);
        p.tools.short_refresh = short_refresh;
        let seq = build_encoder_sequence_header(&p).unwrap();
        assert_eq!(seq.general.seq_profile_idc, expected_profile);
        assert_eq!(seq.general.max_mlayer_id, EmbeddedLayerId::from_bits(1));
        assert_eq!(seq.general.seq_max_mlayer_count.get(), 2);
        assert!(!seq.general.mlayer_dependency_present_flag);
        assert!(
            seq.general
                .mlayer_dependency_map
                .depends_on(EmbeddedLayerId::from_bits(1), EmbeddedLayerId::from_bits(0),)
        );
        assert!(
            !seq.general
                .mlayer_dependency_map
                .depends_on(EmbeddedLayerId::from_bits(0), EmbeddedLayerId::from_bits(1),)
        );
        assert_eq!(reparse_sequence(&seq), seq);

        let seq_bytes = sequence_header_bits(&p).unwrap();
        assert!(
            parse_sequence_header(&mut BitReader::new(
                &seq_bytes[..seq_bytes.len() - 1],
                ByteOffset::new(0)
            ))
            .is_err()
        );

        let view = seq.clone();
        let core = build_key_frame_header(
            &view,
            60,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        assert_eq!(core.refresh_frame_flags, Some(1));

        let lcr_bytes = encode_local_lcr_obu(&seq, ExtendedLayerId::BASE).unwrap();
        let lcr_obu = &parse_annex_b_obus_partial(&lcr_bytes).obus[0];
        let mut r = BitReader::new(lcr_obu.payload, lcr_obu.payload_offset());
        let LayerConfigurationRecord::Local(local) =
            parse_layer_config_record(&mut r, lcr_obu.header.extended_layer_id).unwrap()
        else {
            panic!("expected local LCR");
        };
        finish_obu_payload(&mut r, lcr_obu.payload, true).unwrap();
        assert_eq!(local.seq_ptl_info.unwrap().max_mlayer_count, 2);
        let embedded = local.xlayer_info.embedded_layer_info.unwrap();
        assert_eq!(embedded.mlayer_map, 0b11);
        assert_eq!(embedded.layers.len(), 2);
        assert_eq!(embedded.layers[0].mlayer_index, 0);
        assert_eq!(embedded.layers[0].tlayer_map, 0b1);
        assert_eq!(embedded.layers[0].dependent_layer_map, None);
        assert!(embedded.layers[0].same_sh_max_resolution_flag);
        assert_eq!(embedded.layers[1].mlayer_index, 1);
        assert_eq!(embedded.layers[1].tlayer_map, 0b1);
        assert_eq!(embedded.layers[1].dependent_layer_map, Some(1));
        assert!(embedded.layers[1].same_sh_max_resolution_flag);

        for cut in 0..lcr_obu.payload.len() {
            let mut r = BitReader::new(&lcr_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_layer_config_record(&mut r, lcr_obu.header.extended_layer_id)
                .and_then(|_| finish_obu_payload(&mut r, &lcr_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated embedded LCR at {cut} bytes must fail");
        }

        let ops_bytes = encode_local_ops_obu(&seq, ExtendedLayerId::BASE).unwrap();
        let ops_obu = &parse_annex_b_obus_partial(&ops_bytes).obus[0];
        let mut r = BitReader::new(ops_obu.payload, ops_obu.payload_offset());
        let ops = parse_operating_point_set(&mut r, ops_obu.header.extended_layer_id).unwrap();
        finish_obu_payload(&mut r, ops_obu.payload, true).unwrap();
        assert_eq!(ops.ops_cnt, 2);
        assert!(!ops.payloads[0].has_size_mismatch());
        assert!(!ops.payloads[1].has_size_mismatch());
        assert_eq!(
            ops.payloads[0].xlayer_entries[0]
                .ptl_info
                .as_ref()
                .unwrap()
                .mlayer_count,
            1
        );
        assert_eq!(
            ops.payloads[1].xlayer_entries[0]
                .ptl_info
                .as_ref()
                .unwrap()
                .mlayer_count,
            2
        );
        let OpsMlayerSource::Explicit(op0) = &ops.payloads[0].xlayer_entries[0].mlayer else {
            panic!("expected explicit mlayer info");
        };
        assert_eq!(op0.mlayer_map, 0b01);
        assert_eq!(op0.tlayer_maps, vec![(0, 0b1)]);
        let OpsMlayerSource::Explicit(op1) = &ops.payloads[1].xlayer_entries[0].mlayer else {
            panic!("expected explicit mlayer info");
        };
        assert_eq!(op1.mlayer_map, 0b11);
        assert_eq!(op1.tlayer_maps, vec![(0, 0b1), (1, 0b1)]);

        for cut in 0..ops_obu.payload.len() {
            let mut r = BitReader::new(&ops_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_operating_point_set(&mut r, ops_obu.header.extended_layer_id)
                .and_then(|_| finish_obu_payload(&mut r, &ops_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated embedded OPS at {cut} bytes must fail");
        }
    }

    let mut bad = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    bad.tools.max_mlayer_id = EmbeddedLayerId::from_bits(1);
    bad.tools.profile = Some(ProfileIdc::Main420Ip0);
    assert!(build_encoder_sequence_header(&bad).is_err());

    bad.tools.profile = Some(ProfileIdc::Main420Ip1);
    bad.tools.single_picture = true;
    assert!(build_encoder_sequence_header(&bad).is_err());

    bad.tools.single_picture = false;
    bad.tools.max_tlayer_id = TemporalLayerId::from_bits(3);
    let seq_too_many_ops = build_encoder_sequence_header(&bad).unwrap();
    assert!(encode_local_ops_obu(&seq_too_many_ops, ExtendedLayerId::BASE).is_err());

    for chroma in [ChromaFormatIdc::Yuv422, ChromaFormatIdc::Yuv444] {
        let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.chroma = chroma;
        p.tools.max_mlayer_id = EmbeddedLayerId::from_bits(2);
        let seq = build_encoder_sequence_header(&p).unwrap();
        assert_eq!(seq.general.seq_profile_idc, ProfileIdc::Configurable);
    }
}

/// Positive, negative and EOF coverage for non-zero extended-layer headers,
/// local LCR/OPS on non-zero `obu_xlayer_id`, and global `SINGLE_ATLAS`
/// `OBU_ATLAS_SEGMENT` (§ 5.2.2, § 5.8.2, § 5.9, § 5.10, § 7.3.6, § 7.3.7).
#[test]
fn extended_layer_and_single_atlas_round_trip_negative_and_eof() {
    use crate::headers::{encode_local_lcr_obu, encode_local_ops_obu, encode_single_atlas_obu};
    use splot_core::headers::atlas_segment::{
        AtlasModeInfo, AtlasSegmentMode, parse_scoped_atlas_segment,
    };
    use splot_core::headers::layer_config_record::{
        LayerConfigurationRecord, parse_layer_config_record,
    };
    use splot_core::headers::operating_point_set::parse_operating_point_set;
    use splot_core::obu::finish_obu_payload;
    use splot_core::types::GLOBAL_XLAYER_ID;

    let mut p = params(192, 128, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.seq_lcr_id = LcrId::from_bits(1);
    p.tools.max_mlayer_id = EmbeddedLayerId::from_bits(1);
    let seq = build_encoder_sequence_header(&p).unwrap();
    let view = seq.clone();
    let core = build_key_frame_header(
        &view,
        60,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();

    for xid in [3u8, 7, 30] {
        let xlayer = ExtendedLayerId::from_bits(xid);
        let lcr_bytes = encode_local_lcr_obu(&seq, xlayer).unwrap();
        let parsed_lcr = parse_annex_b_obus_partial(&lcr_bytes);
        assert!(parsed_lcr.error.is_none());
        let lcr_obu = &parsed_lcr.obus[0];
        assert!(lcr_obu.header.has_header_extension);
        assert_eq!(lcr_obu.header.header_size_bytes, 2);
        assert_eq!(lcr_obu.header.extended_layer_id, xlayer);
        assert_eq!(lcr_obu.header.embedded_layer_id, EmbeddedLayerId::BASE);
        assert_eq!(lcr_obu.header.temporal_layer_id, TemporalLayerId::BASE);
        let mut r = BitReader::new(lcr_obu.payload, lcr_obu.payload_offset());
        let LayerConfigurationRecord::Local(local) =
            parse_layer_config_record(&mut r, xlayer).unwrap()
        else {
            panic!("expected local LCR");
        };
        finish_obu_payload(&mut r, lcr_obu.payload, true).unwrap();
        assert_eq!(local.xlayer_id, xid);
        assert_eq!(local.seq_ptl_info.unwrap().xlayer_id, xid);

        for cut in 0..lcr_obu.payload.len() {
            let mut r = BitReader::new(&lcr_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_layer_config_record(&mut r, xlayer)
                .and_then(|_| finish_obu_payload(&mut r, &lcr_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated xlayer {xid} LCR at {cut} must fail");
        }

        let ops_bytes = encode_local_ops_obu(&seq, xlayer).unwrap();
        let parsed_ops = parse_annex_b_obus_partial(&ops_bytes);
        assert!(parsed_ops.error.is_none());
        let ops_obu = &parsed_ops.obus[0];
        assert!(ops_obu.header.has_header_extension);
        assert_eq!(ops_obu.header.header_size_bytes, 2);
        assert_eq!(ops_obu.header.extended_layer_id, xlayer);
        let mut r = BitReader::new(ops_obu.payload, ops_obu.payload_offset());
        let ops = parse_operating_point_set(&mut r, xlayer).unwrap();
        finish_obu_payload(&mut r, ops_obu.payload, true).unwrap();
        assert_eq!(ops.xlayer_id, xlayer);
        for payload in &ops.payloads {
            assert_eq!(payload.xlayer_entries[0].xlayer_id, xlayer);
            assert_eq!(
                payload.xlayer_entries[0]
                    .ptl_info
                    .as_ref()
                    .unwrap()
                    .target_xlayer_id,
                xlayer
            );
        }

        for cut in 0..ops_obu.payload.len() {
            let mut r = BitReader::new(&ops_obu.payload[..cut], ByteOffset::new(0));
            let ok = parse_operating_point_set(&mut r, xlayer)
                .and_then(|_| finish_obu_payload(&mut r, &ops_obu.payload[..cut], true))
                .is_ok();
            assert!(!ok, "truncated xlayer {xid} OPS at {cut} must fail");
        }

        let pre_seq = [lcr_bytes, ops_bytes].concat();
        let unit = encode_key_frame_temporal_unit(
            &seq,
            &core,
            true,
            (&[&[0x11, 0x22]], 1),
            (&pre_seq, &[]),
            xlayer,
        )
        .unwrap();
        let parsed = parse_annex_b_obus_partial(&unit);
        assert!(parsed.error.is_none());
        assert_eq!(parsed.obus.len(), 5);
        assert_eq!(parsed.obus[0].header.obu_type, ObuType::TemporalDelimiter);
        assert!(!parsed.obus[0].header.has_header_extension);
        assert_eq!(parsed.obus[0].header.extended_layer_id, GLOBAL_XLAYER_ID);
        for obu in &parsed.obus[1..] {
            assert!(obu.header.has_header_extension);
            assert_eq!(obu.header.header_size_bytes, 2);
            assert_eq!(obu.header.extended_layer_id, xlayer);
        }
    }

    assert!(encode_local_lcr_obu(&seq, GLOBAL_XLAYER_ID).is_err());
    assert!(encode_local_lcr_obu(&seq, ExtendedLayerId::from_bits(32)).is_err());
    assert!(encode_local_ops_obu(&seq, GLOBAL_XLAYER_ID).is_err());
    assert!(encode_local_ops_obu(&seq, ExtendedLayerId::from_bits(32)).is_err());
    assert!(
        encode_key_frame_temporal_unit(
            &seq,
            &core,
            true,
            (&[&[0x11]], 1),
            (&[], &[]),
            GLOBAL_XLAYER_ID,
        )
        .is_err()
    );

    let atlas_bytes = encode_single_atlas_obu(&seq).unwrap();
    let parsed_atlas = parse_annex_b_obus_partial(&atlas_bytes);
    assert!(parsed_atlas.error.is_none());
    assert_eq!(parsed_atlas.obus.len(), 1);
    let atlas_obu = &parsed_atlas.obus[0];
    assert_eq!(atlas_obu.header.obu_type, ObuType::AtlasSegment);
    assert!(atlas_obu.header.has_header_extension);
    assert_eq!(atlas_obu.header.header_size_bytes, 2);
    assert_eq!(atlas_obu.header.extended_layer_id, GLOBAL_XLAYER_ID);
    assert_eq!(atlas_obu.header.embedded_layer_id, EmbeddedLayerId::BASE);
    assert_eq!(atlas_obu.header.temporal_layer_id, TemporalLayerId::BASE);
    let mut r = BitReader::new(atlas_obu.payload, atlas_obu.payload_offset());
    let atlas = parse_scoped_atlas_segment(&mut r, atlas_obu.header.extended_layer_id).unwrap();
    finish_obu_payload(&mut r, atlas_obu.payload, true).unwrap();
    assert_eq!(atlas.atlas_segment_id, 0);
    assert_eq!(atlas.mode, AtlasSegmentMode::Single);
    assert_eq!(atlas.num_segments, 1);
    let AtlasModeInfo::Single(single) = atlas.mode_info else {
        panic!("expected SINGLE_ATLAS mode info");
    };
    assert_eq!(single.nominal_width_minus_1, 191);
    assert_eq!(single.nominal_height_minus_1, 127);
    assert!(!atlas.label.signaled_atlas_segment_ids);
    assert_eq!(atlas.label.segment_ids, vec![0]);

    for cut in 0..atlas_obu.payload.len() {
        let mut r = BitReader::new(&atlas_obu.payload[..cut], ByteOffset::new(0));
        let ok = parse_scoped_atlas_segment(&mut r, GLOBAL_XLAYER_ID)
            .and_then(|_| finish_obu_payload(&mut r, &atlas_obu.payload[..cut], true))
            .is_ok();
        assert!(!ok, "truncated single atlas at {cut} must fail");
    }

    let lcr0 = encode_local_lcr_obu(&seq, ExtendedLayerId::BASE).unwrap();
    let pre_seq = [atlas_bytes, lcr0].concat();
    let unit = encode_key_frame_temporal_unit(
        &seq,
        &core,
        true,
        (&[&[0x11, 0x22]], 1),
        (&pre_seq, &[]),
        ExtendedLayerId::BASE,
    )
    .unwrap();
    let parsed = parse_annex_b_obus_partial(&unit);
    assert!(parsed.error.is_none());
    let summary: Vec<_> = parsed
        .obus
        .iter()
        .map(|o| (o.header.obu_type, o.header.extended_layer_id.get()))
        .collect();
    assert_eq!(
        summary,
        [
            (ObuType::TemporalDelimiter, 31),
            (ObuType::AtlasSegment, 31),
            (ObuType::LayerConfigurationRecord, 0),
            (ObuType::SequenceHeader, 0),
            (ObuType::ClosedLoopKey, 0),
        ]
    );

    let mut sp = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    sp.tools.single_picture = true;
    let seq_single = build_encoder_sequence_header(&sp).unwrap();
    assert!(encode_single_atlas_obu(&seq_single).is_err());
}

/// `order_hint_bits` codes `1..=16` (§ 5.4.6), rejects `0` and `17`, carries
/// wide `OrderHint`s in key headers, and fails on truncated header bytes.
#[test]
fn order_hint_bits_and_hidden_key_header_round_trip_and_reject_invalid() {
    for bits in [1u8, 8, 9, 12, 16] {
        let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.tools.order_hint_bits = Some(bits);
        let seq = build_encoder_sequence_header(&p).unwrap();
        let view = seq.clone();
        assert_eq!(view.inter.order_hint_bits, bits);
        let max_hint = (1u32 << bits) - 1;
        let core = build_key_frame_header(
            &view,
            60,
            max_hint,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        assert_eq!(core.order_hint_lsb, Some(max_hint));
        assert_eq!(core.display_order_hint(), Some(max_hint));
    }
    for invalid in [0u8, 17, 255] {
        let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
        p.tools.order_hint_bits = Some(invalid);
        assert!(build_encoder_sequence_header(&p).is_err(), "{invalid}");
    }

    let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.order_hint_bits = Some(16);
    p.tools.film_grain = true;
    let seq = build_encoder_sequence_header(&p).unwrap();
    let view = seq.clone();
    let hidden = build_hidden_key_frame_header(
        &view,
        60,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    assert_eq!(hidden.immediate_output_frame, Some(false));
    assert_eq!(hidden.implicit_output_frame, Some(false));
    assert_eq!(hidden.display_order_hint(), Some(0));

    let bytes = key_frame_header_bits(
        &view,
        (60, FrameTiles::default()),
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        false,
    )
    .unwrap();
    for cut in 0..bytes.len() {
        let mut r = BitReader::new(&bytes[..cut], ByteOffset::new(0));
        let parsed = parse_frame_header_prefix(&mut r, ObuType::ClosedLoopKey, Some(true))
            .and_then(|prefix| {
                let mut core = init_core_from_prefix(&prefix, ObuType::ClosedLoopKey, true);
                parse_core_body(&mut r, &mut core, &view, None, None)?;
                Ok(core)
            });
        assert!(
            parsed.as_ref().is_err_and(|_| true)
                || parsed
                    .as_ref()
                    .is_ok_and(|c| c.status != FrameHeaderParseStatus::IntraHeaderComplete),
            "truncated hidden key header at {cut} bytes must not parse complete"
        );
    }

    let tx_with_grain = KeyFrameTxParams {
        film_grain: Some(FrameFilmGrain::new(0, 7)),
        ..KeyFrameTxParams::default()
    };
    assert!(
        build_hidden_key_frame_header(
            &view,
            60,
            0,
            &FrameFilterParams::default(),
            tx_with_grain,
            &FrameTiles::default(),
        )
        .is_err()
    );

    let mut still = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    still.tools.single_picture = true;
    let still_seq = build_encoder_sequence_header(&still).unwrap();
    let still_view = still_seq.clone();
    assert!(
        build_hidden_key_frame_header(
            &still_view,
            60,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .is_err()
    );
}

/// `OBU_FILM_GRAIN` slot updates (`0..=7`) across temporal layers `0..=3` and
/// `fgm_id` (`0..=7`) in key, inter, intra-only and SEF headers round-trip,
/// out-of-range slots/ids (`>= 8`) are rejected, and truncated payloads fail
/// parsing cleanly.
#[test]
fn film_grain_slots_and_fgm_ids_round_trip() {
    use crate::headers::{
        InterFrameParams, ObuLayerScope, build_inter_frame_header, build_intra_only_frame_header,
        encode_film_grain_slot_obu, encode_show_existing_frame_obu,
    };
    use splot_core::headers::film_grain::{
        FilmGrainModel, FilmGrainScalingPoint, parse_film_grain,
    };
    use splot_core::headers::frame::{FrameHeaderParseInput, parse_frame_header_core};

    let mut p = params(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    p.tools.film_grain = true;
    let seq = build_encoder_sequence_header(&p).unwrap();
    let view = seq.clone();

    let model = FilmGrainModel {
        num_y_points: 2,
        point_y: vec![
            FilmGrainScalingPoint::new(16, 32),
            FilmGrainScalingPoint::new(240, 48),
        ],
        ..FilmGrainModel::default()
    };
    for slot in 0..8u8 {
        let tlayer = TemporalLayerId::from_bits(slot % 4);
        let obu = encode_film_grain_slot_obu(
            ChromaFormatIdc::Yuv420,
            slot,
            ObuLayerScope {
                tlayer,
                ..ObuLayerScope::default()
            },
            &model,
        )
        .unwrap();
        let parsed = parse_annex_b_obus_partial(&obu);
        assert!(parsed.error.is_none());
        assert_eq!(parsed.obus[0].header.temporal_layer_id, tlayer);
        let fg = parse_film_grain(&mut BitReader::new(
            parsed.obus[0].payload,
            ByteOffset::new(0),
        ))
        .unwrap();
        assert_eq!(
            (fg.update_flags, fg.models[0].slot, &fg.models[0].model),
            (1u8 << slot, slot, &model)
        );
        assert!(
            parse_film_grain(&mut BitReader::new(
                &parsed.obus[0].payload[..parsed.obus[0].payload.len() - 1],
                ByteOffset::new(0),
            ))
            .is_err()
        );

        let seed = 0x2000u16 + u16::from(slot);
        let fg_cfg = FrameFilmGrain::new(slot, seed);
        let key_core = build_key_frame_header(
            &view,
            90,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                film_grain: Some(fg_cfg),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let kg = key_core.film_grain.unwrap();
        assert_eq!(
            (kg.apply_grain, kg.fgm_id, kg.grain_seed),
            (true, Some(slot), Some(seed))
        );

        let sef =
            encode_show_existing_frame_obu(&view, 2, None, Some(fg_cfg), (false, false, tlayer))
                .unwrap();
        let parsed_sef = parse_annex_b_obus_partial(&sef);
        assert!(parsed_sef.error.is_none());
        assert_eq!(parsed_sef.obus[0].header.temporal_layer_id, tlayer);
        let sef_core = parse_frame_header_core(
            &mut BitReader::new(parsed_sef.obus[0].payload, ByteOffset::new(0)),
            &FrameHeaderParseInput {
                obu_type: ObuType::RegularSef,
                obu_mlayer_id: EmbeddedLayerId::BASE,
                obu_tlayer_id: tlayer,
                first_picture_in_tu: true,
                active_sequence: Some(&seq),
                mfh_record: None,
                reference_state: None,
            },
        )
        .unwrap();
        let sg = sef_core.film_grain.unwrap();
        assert_eq!(
            (sg.apply_grain, sg.fgm_id, sg.grain_seed),
            (true, Some(slot), Some(seed))
        );
    }

    assert!(
        encode_film_grain_slot_obu(ChromaFormatIdc::Yuv420, 8, ObuLayerScope::default(), &model)
            .is_err()
    );
    let bad_fg = FrameFilmGrain::new(8, 0x1234);
    assert!(
        build_key_frame_header(
            &view,
            90,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                film_grain: Some(bad_fg),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .is_err()
    );
    assert!(
        encode_show_existing_frame_obu(
            &view,
            2,
            None,
            Some(bad_fg),
            (false, false, TemporalLayerId::BASE),
        )
        .is_err()
    );

    let mut refs = splot_core::headers::frame::ReferenceHeaderState::empty(8);
    let mut facts = splot_core::headers::frame::RefSlotFacts::minimal(64, 64, 0);
    facts.base_q_idx = 60;
    refs.slots[0] = splot_core::headers::frame::RefSlotState::Valid(facts);
    let inter_params = InterFrameParams {
        base_q_idx: 90,
        order_hint: 1,
        refresh_frame_flags: 2,
        show_frame: true,
        primary_slot: Some(0),
        tx: KeyFrameTxParams {
            film_grain: Some(FrameFilmGrain::new(7, 0x7777)),
            ..KeyFrameTxParams::default()
        },
        ..InterFrameParams::default()
    };
    let inter = build_inter_frame_header(&view, &refs, &inter_params).unwrap();
    let ig = inter.core.film_grain.unwrap();
    assert_eq!(
        (ig.apply_grain, ig.fgm_id, ig.grain_seed),
        (true, Some(7), Some(0x7777))
    );
    let intra_only = build_intra_only_frame_header(&view, &refs, &inter_params).unwrap();
    let iog = intra_only.core.film_grain.unwrap();
    assert_eq!(
        (iog.apply_grain, iog.fgm_id, iog.grain_seed),
        (true, Some(7), Some(0x7777))
    );
}
