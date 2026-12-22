// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::hls_state::ops::{
    compute_decode_tlayer_masks, mlayer_closure_violation, tlayer_closure_violation,
};
use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};
fn ml(v: u8) -> EmbeddedLayerId {
    EmbeddedLayerId::from_bits(v)
}
fn tl(v: u8) -> TemporalLayerId {
    TemporalLayerId::from_bits(v)
}
fn valid_single_picture_prefix() -> Vec<u8> {
    bits_bytes(
        |b| tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0) },
    )
}
fn push_general_until_deps(b: &mut Bits, max_t: u32, max_m: u32) {
    tbits! { b; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0), f(0, 3), bit(0), f(max_t, 2), f(max_m, 3) }
    if max_m > 0 {
        b.f(max_m, u32::BITS - max_m.leading_zeros());
    }
    tbits! { b; bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("000") }
}
fn push_still_until_tile(b: &mut Bits, level: u32, seg_present: bool) {
    tbits! { b; uvlc(0), f(0, 5), bit(1), f(level, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("0000000"), bit(u8::from(seg_present)) }
    if seg_present {
        b.bit(0);
        for _ in 0..(8 * crate::segment::SEG_LVL_MAX) {
            b.bit(0);
        }
    }
    tbits! { b; raw("0000"), f(0, 2), raw("000100000000000001"), f(0, 5), raw("000000"), f(0, 2) }
}
fn still_bytes(extra: &str) -> Vec<u8> {
    bits_bytes(|b| {
        push_still_until_tile(b, 0, false);
        b.raw(extra);
    })
}
fn parse_gen_deps(max_t: u32, max_m: u32, extra: &str) -> SequenceHeaderGeneral {
    parse_bits(
        |b| {
            push_general_until_deps(b, max_t, max_m);
            b.raw(extra);
        },
        parse_sequence_header_general,
    )
    .unwrap()
}
fn tile_input(level: u8) -> TileParamsInput {
    TileParamsInput {
        frame_width: 128,
        frame_height: 8,
        uniform_sb_size: SuperblockSize::Block64x64,
        sb_size: SuperblockSize::Block64x64,
        is_bridge: false,
        seq_tier: Tier::Main,
        seq_level_idx: LevelIdx::from_bits(level),
    }
}
#[test]
fn profile_idc_round_trips_every_5_bit_value() {
    for v in 0u8..=31 {
        assert_eq!(ProfileIdc::from_bits(v).get(), v);
    }
}
#[test]
fn profile_idc_classifies_table_a1_values() {
    for (v, exp) in [
        (0, ProfileIdc::Main420Ip0),
        (1, ProfileIdc::Main420Ip1),
        (2, ProfileIdc::Main420Ip2),
        (3, ProfileIdc::Main422Ip1),
        (4, ProfileIdc::Main444Ip1),
        (31, ProfileIdc::Configurable),
    ] {
        assert_eq!(ProfileIdc::from_bits(v), exp);
    }
    for v in 5u8..=30 {
        let p = ProfileIdc::from_bits(v);
        assert_eq!(
            (p, p.is_reserved(), p.is_configurable()),
            (ProfileIdc::Reserved(v), true, false)
        );
    }
    assert!(ProfileIdc::from_bits(31).is_configurable() && !ProfileIdc::from_bits(0).is_reserved());
}
#[test]
fn profile_idc_ord_matches_raw_value_order() {
    let mut ids: Vec<_> = (0u8..=31).rev().map(ProfileIdc::from_bits).collect();
    ids.sort();
    assert_eq!(
        ids.iter().map(|p| p.get()).collect::<Vec<_>>(),
        (0u8..=31).collect::<Vec<_>>()
    );
}
#[test]
fn profile_idc_identity_is_canonical_under_misconstruction() {
    let cfg = ProfileIdc::Reserved(31);
    assert_eq!(
        (cfg, cfg.is_configurable(), cfg.is_reserved()),
        (ProfileIdc::Configurable, true, false)
    );
    assert_eq!(ProfileIdc::Reserved(0), ProfileIdc::Main420Ip0);
    assert!(ProfileIdc::Reserved(2) < ProfileIdc::Main422Ip1);
    assert_eq!(ProfileIdc::from_bits(0xE0), ProfileIdc::Main420Ip0);
}
#[test]
fn general_sequence_header_single_and_multi_picture_cases() {
    let h =
        parse_sequence_header_general(&mut reader_at_zero(&valid_single_picture_prefix())).unwrap();
    assert_eq!(
        (
            h.seq_header_id.get(),
            h.single_picture_header_flag,
            h.seq_tier,
            h.chroma_format_idc,
            h.bit_depth_idc.bit_depth(),
            h.seq_lcr_id.get(),
            h.still_picture
        ),
        (0, true, Tier::Main, ChromaFormatIdc::Yuv420, 10, 0, true),
    );
    assert_eq!(
        (
            h.max_tlayer_id.get(),
            h.max_mlayer_id.get(),
            h.seq_max_mlayer_count.get(),
            h.monotonic_output_order_flag,
            h.frame_width_bits.get(),
            h.frame_height_bits.get(),
            h.max_frame_width.get(),
            h.max_frame_height.get(),
            h.seq_cropping_window_present_flag,
            h.cropping_window
        ),
        (0, 0, 1, true, 4, 4, 16, 8, false, CroppingWindow::default()),
    );
    let h = parse_bits(
        |b| tbits! { b; uvlc(0), f(1, 5), bit(0), f(2, 5), uvlc(2), uvlc(1), f(5, 3), bit(0), f(2, 2), f(0, 3), bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("01"), f(2, 4), raw("00") },
        parse_sequence_header_general,
    ).unwrap();
    assert_eq!(
        (
            h.seq_header_id.get(),
            h.seq_profile_idc.get(),
            h.single_picture_header_flag,
            h.seq_level_idx.get(),
            h.seq_tier,
            h.chroma_format_idc,
            h.bit_depth_idc
        ),
        (
            0,
            1,
            false,
            2,
            Tier::Main,
            ChromaFormatIdc::Yuv444,
            BitDepthIdc::Eight
        ),
    );
    assert_eq!(
        (
            h.seq_lcr_id.get(),
            h.still_picture,
            h.max_tlayer_id.get(),
            h.max_mlayer_id.get(),
            h.seq_max_mlayer_count.get(),
            h.monotonic_output_order_flag
        ),
        (5, false, 2, 0, 1, false),
    );
    assert_eq!(
        (
            h.seq_cropping_window_present_flag,
            h.seq_initial_display_delay_minus_1,
            h.decoder_model_info_present_flag,
            h.num_units_in_decoding_tick,
            h.seq_decoder_model_info_present_flag
        ),
        (false, Some(2), false, None, false),
    );
    assert!(
        !h.mlayer_dependency_present_flag
            && !h.tlayer_dependency_present_flag
            && !h.multi_tlayer_dependency_map_present_flag
    );
}
#[test]
fn dependency_maps_default_fill_when_flags_absent() {
    let h = parse_gen_deps(2, 1, "00");
    assert!(
        !h.mlayer_dependency_present_flag
            && !h.tlayer_dependency_present_flag
            && !h.multi_tlayer_dependency_map_present_flag
    );
    let m = MLayerDependencyMap::default_for(ml(1));
    let t = TLayerDependencyMap::default_for(tl(2), ml(1));
    assert_eq!((h.mlayer_dependency_map, h.tlayer_dependency_map), (m, t));
    for max_m in 0..8 {
        let map = MLayerDependencyMap::default_for(ml(max_m));
        for max_t in 0..4 {
            let time = TLayerDependencyMap::default_for(tl(max_t), ml(max_m));
            for layer in 0..8 {
                for r in 0..8 {
                    let present = layer <= max_m && r <= layer;
                    assert_eq!(map.depends_on(ml(layer), ml(r)), present);
                }
                for c in 0..4 {
                    for r in 0..4 {
                        let allowed = layer <= max_m && c <= max_t && r <= c;
                        assert_eq!(time.depends_on(ml(layer), tl(c), tl(r)), allowed);
                    }
                }
            }
        }
    }
}
#[test]
fn mlayer_dependency_override_bit_order() {
    let h = parse_gen_deps(0, 2, "101110");
    assert!(h.mlayer_dependency_present_flag && !h.tlayer_dependency_present_flag);
    for (c, row) in [1, 1, 6].into_iter().enumerate() {
        for r in 0..3 {
            let flag = h.mlayer_dependency_map.depends_on(ml(c as u8), ml(r));
            assert_eq!(flag, row & (1 << r) != 0);
        }
    }
    assert!(h.tlayer_dependency_map.depends_on(ml(2), tl(0), tl(0)));
}
#[test]
fn mlayer_presence_map_closes_transitive_dependency() {
    for step in [1u8, 2, 3, 7] {
        let mut dep = MLayerDependencyMap::default_for(ml(0));
        for c in step..8 {
            dep.set(c, c - step, true);
        }
        assert!(dep.depends_on(ml(step), ml(0)));
        assert!(!dep.depends_on(ml(step), ml(step)));
        assert_eq!(mlayer_closure_violation(128, dep), Some((7, 7 - step)));
        let t = TLayerDependencyMap::default_for(tl(3), ml(7));
        let out = [0, 0, 0, 0, 0, 0, 0, 8];
        let got = compute_decode_tlayer_masks(out, ml(7), tl(3), dep, &t);
        let presence = dep.presence_map();
        for c in 0..8 {
            let below = c < 7 && c % step == 7 % step;
            assert_eq!(got[c as usize], if below { 15 } else { out[c as usize] });
            for r in 0..8 {
                let reachable = c >= r && r % step == c % step;
                assert_eq!(presence.is_present(ml(c), ml(r)), reachable);
            }
        }
    }
    let mut ci = MLayerDependencyMap::default_for(ml(3));
    ci.set(2, 1, false);
    ci.set(3, 0, false);
    let src = ci
        .presence_map()
        .content_interpretation_sources([true, true, false, false, false, false, false, false]);
    assert_eq!(
        &src[..4],
        &[Some(ml(0)), Some(ml(1)), Some(ml(0)), Some(ml(2))]
    );
}
#[test]
fn temporal_planes_are_inherited_or_signaled() {
    for (bits, multi, expected) in [("01010", false, [2, 130]), ("0111001", true, [1, 131])] {
        let h = parse_gen_deps(1, 1, bits);
        assert!(h.tlayer_dependency_present_flag);
        assert_eq!(h.multi_tlayer_dependency_map_present_flag, multi);
        let t = h.tlayer_dependency_map;
        for i in 0..3 {
            let target = u8::from(!multi || i == 0);
            for r in 0..=1 {
                let flag = t.depends_on(ml(i), tl(1), tl(r));
                assert_eq!(flag, i < 2 && r == target);
            }
        }
        let out = [0, 130, 0, 0, 0, 0, 0, 0];
        let mask = compute_decode_tlayer_masks(out, ml(1), tl(1), h.mlayer_dependency_map, &t);
        assert_eq!(mask[..2], expected);
        assert_eq!(
            tlayer_closure_violation(1, 130, &t),
            multi.then_some((1, 0))
        );
    }
}
#[test]
fn single_picture_header_collapses_maps() {
    let h =
        parse_sequence_header_general(&mut reader_at_zero(&valid_single_picture_prefix())).unwrap();
    assert!(
        !h.mlayer_dependency_present_flag
            && !h.tlayer_dependency_present_flag
            && !h.multi_tlayer_dependency_map_present_flag
    );
    let m = MLayerDependencyMap::default_for(ml(0));
    let t = TLayerDependencyMap::default_for(tl(0), ml(0));
    assert_eq!((h.mlayer_dependency_map, h.tlayer_dependency_map), (m, t));
}
#[test]
fn dependency_map_truncation_reports_eof() {
    let data = bits_bytes(|b| {
        push_general_until_deps(b, 3, 7);
        b.raw("011");
    });
    assert!(matches!(
        parse_sequence_header_general(&mut reader_at_zero(&data)),
        Err(Error::UnexpectedEof { .. })
    ));
    for len in 0..data.len() {
        assert!(parse_sequence_header_general(&mut reader_at_zero(&data[..len])).is_err());
    }
}
#[test]
fn general_header_rejects_seq_header_id_and_range_errors() {
    use SequenceHeaderErrorKind as K;
    let cases: [(Vec<u8>, K); 6] = [
        (
            bits_bytes(|b| b.uvlc(MAX_SEQ_NUM)),
            K::SeqHeaderIdOutOfRange,
        ),
        (
            bits_bytes(|b| tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(4) }),
            K::ChromaFormatOutOfRange,
        ),
        (
            bits_bytes(|b| tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(2) }),
            K::BitDepthOutOfRange,
        ),
        (
            bits_bytes(
                |b| tbits! { b; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0), f(0, 3), bit(0), f(0, 2), f(2, 3), f(3, 2) },
            ),
            K::SeqMaxMlayerCountOutOfRange,
        ),
        (
            bits_bytes(
                |b| tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(1), uvlc(16) },
            ),
            K::CropLeftOutOfRange,
        ),
        (
            bits_bytes(
                |b| tbits! { b; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("001"), f(0, 32) },
            ),
            K::TimingNumUnitsZero,
        ),
    ];
    for (data, exp) in cases {
        assert!(
            matches!(parse_sequence_header_general(&mut reader_at_zero(&data)), Err(Error::InvalidSequenceHeader { kind, .. }) if kind == exp)
        );
    }
    assert!(matches!(
        parse_sequence_header_general(&mut reader_at_zero(&[])),
        Err(Error::UnexpectedEof { .. })
    ));
}
#[test]
fn sequence_timing_rejects_zero_display_tick() {
    use SequenceHeaderErrorKind as K;
    assert!(matches!(
        parse_bits(|b| b.f(0, 32), parse_timing_info),
        Err(Error::InvalidSequenceHeader {
            kind: K::TimingDisplayTickZero,
            ..
        })
    ));
    assert!(matches!(
        parse_bits(|b| tbits! { b; f(1, 32), f(0, 32) }, parse_timing_info),
        Err(Error::InvalidSequenceHeader {
            kind: K::TimingTimeScaleZero,
            ..
        })
    ));
    let t = parse_bits(
        |b| tbits! { b; f(1000, 32), f(60000, 32), bit(1), uvlc(5) },
        parse_timing_info,
    )
    .unwrap();
    assert_eq!(
        (
            t.num_units_in_display_tick,
            t.time_scale,
            t.equal_picture_interval,
            t.num_ticks_per_picture_minus_1
        ),
        (1000, 60000, true, Some(5))
    );
}
#[test]
fn sequence_decoder_model_info_parses_delays() {
    let info = parse_bits(
        |b| tbits! { b; uvlc(7), uvlc(9), bit(1) },
        parse_sequence_decoder_model_info,
    )
    .unwrap();
    assert_eq!(
        (
            info.decoder_buffer_delay,
            info.encoder_buffer_delay,
            info.low_delay_mode_flag
        ),
        (7, 9, true)
    );
}
#[test]
fn sequence_child_configs_and_composite_cases() {
    let p1 = parse_bits(
        |b| b.raw("1111110"),
        |r| parse_sequence_partition_config(r, false, false),
    )
    .unwrap();
    assert_eq!(
        (
            p1.use_256x256_superblock,
            p1.use_128x128_superblock,
            p1.seq_sb_size(),
            p1.enable_extended_sdp,
            p1.enable_uneven_4way_partitions,
            p1.max_pb_aspect_ratio
        ),
        (true, false, SuperblockSize::Block256x256, true, true, 2)
    );
    let p2 = parse_bits(
        |b| b.raw("01000"),
        |r| parse_sequence_partition_config(r, false, false),
    )
    .unwrap();
    assert_eq!(
        (p2.seq_sb_size(), p2.max_pb_aspect_ratio),
        (SuperblockSize::Block128x128, 8)
    );
    let d_mono = bits_bytes(|b| b.raw("000000"));
    let mut reader = reader_at_zero(&d_mono);
    assert_eq!(
        (
            parse_sequence_intra_config(&mut reader, true)
                .unwrap()
                .cfl_ds_filter_index,
            reader.bit_offset().get()
        ),
        (0, 6)
    );
    let intra = parse_bits(
        |b| tbits! { b; raw("0001"), f(2, 2), raw("00") },
        |r| parse_sequence_intra_config(r, false),
    )
    .unwrap();
    assert_eq!(
        (intra.enable_cfl_intra, intra.cfl_ds_filter_index),
        (true, 2)
    );
    let inter = parse_bits(|b| b.raw("01000"), |r| parse_sequence_inter_config(r, true)).unwrap();
    assert_eq!(
        (
            inter.order_hint_bits,
            inter.num_ref_frames,
            inter.drl_reorder
        ),
        (0, 2, DrlReorder::Disabled)
    );
    assert!(inter.seq_enabled_motion_modes.iter().all(|&m| !m));
    let scc = parse_sequence_scc_config(&mut reader_at_zero(&[]), true).unwrap();
    assert_eq!(
        (scc.seq_force_screen_content_tools, scc.seq_force_integer_mv),
        (2, 2)
    );
    let flt = parse_bits(
        |b| tbits! { b; raw("110110110"), f(2, 2) },
        |r| parse_sequence_filter_config(r, true, SuperblockSize::Block128x128),
    )
    .unwrap();
    assert_eq!(
        (
            flt.disable_loopfilters_across_tiles,
            flt.enable_cdef,
            flt.enable_restoration,
            flt.lr_pc_wiener_disabled,
            flt.lr_tools_uv_present,
            flt.lr_uv_wiener_nonsep_disabled,
            flt.lr_uv_pc_wiener_disabled,
            flt.cdef_on_skip_txfm,
            flt.df_par_bits_minus_2
        ),
        (
            true,
            true,
            true,
            true,
            true,
            true,
            true,
            CdefOnSkipTxfm::Adaptive,
            2
        )
    );
    let flt2 = parse_bits(
        |b| tbits! { b; raw("00000"), f(0, 2) },
        |r| parse_sequence_filter_config(r, true, SuperblockSize::Block64x64),
    )
    .unwrap();
    assert!(!flt2.enable_restoration && !flt2.lr_uv_pc_wiener_disabled);
    let flt3 = parse_bits(
        |b| tbits! { b; raw("00110000"), f(0, 2) },
        |r| parse_sequence_filter_config(r, false, SuperblockSize::Block64x64),
    )
    .unwrap();
    assert_eq!(
        (
            flt3.enable_gdf,
            flt3.gdf_unit_matches_sb_size,
            flt3.cdef_on_skip_txfm
        ),
        (true, true, CdefOnSkipTxfm::Adaptive)
    );
    let tq = parse_bits(
        |b| tbits! { b; raw("00000000001"), f(19, 5), bit(1) },
        |r| parse_sequence_transform_quant_entropy_config(r, false, true),
    )
    .unwrap();
    assert_eq!(
        (
            tq.equal_ac_dc_q,
            tq.base_uv_ac_delta_q,
            tq.base_uv_dc_delta_q,
            tq.uv_dc_delta_q_enabled
        ),
        (true, 19, 19, false)
    );
    let seg = parse_bits(
        |b| {
            b.raw("010");
            for _ in 0..(8 * crate::segment::SEG_LVL_MAX) {
                b.bit(0);
            }
        },
        parse_sequence_segment_config,
    )
    .unwrap();
    assert_eq!(
        (
            seg.max_segments,
            seg.seq_seg_info_present_flag,
            seg.seq_allow_seg_info_change,
            seg.segment_info.unwrap().num_segments
        ),
        (8, true, Some(false), 8)
    );
    let seg2 = parse_bits(|b| b.raw("10"), parse_sequence_segment_config).unwrap();
    assert_eq!(
        (
            seg2.max_segments,
            seg2.seq_seg_info_present_flag,
            seg2.segment_info
        ),
        (16, false, None)
    );
    let full = still_bytes("00");
    let hdr = parse_sequence_header(&mut reader_at_zero(&full)).unwrap();
    let (part, ic, sc) = (&hdr.partition, &hdr.inter, &hdr.screen_content);
    assert_eq!(
        (
            hdr.is_fully_parsed(),
            hdr.unimplemented_at,
            hdr.film_grain_params_present,
            part.seq_sb_size(),
            part.max_pb_aspect_ratio
        ),
        (true, None, Some(false), SuperblockSize::Block64x64, 8)
    );
    assert_eq!(
        (
            ic.drl_reorder,
            ic.num_ref_frames,
            ic.order_hint_bits,
            sc.seq_force_screen_content_tools,
            sc.seq_force_integer_mv
        ),
        (DrlReorder::Disabled, 2, 0, 2, 2)
    );
    assert!(hdr.tile.allow_tile_info_change.is_none());
    for len in 0..full.len() {
        let _ = parse_sequence_header(&mut reader_at_zero(&full[..len]));
    }
    let h_seg = parse_bits(
        |b| {
            push_still_until_tile(b, 0, true);
            b.raw("00");
        },
        parse_sequence_header,
    )
    .unwrap();
    assert_eq!(
        (
            h_seg.is_fully_parsed(),
            h_seg.film_grain_params_present,
            h_seg.segment.segment_info.unwrap().num_segments
        ),
        (true, Some(false), 8)
    );
    let tile_data = still_bytes("1010");
    let mut first = parse_sequence_header(&mut reader_at_zero(&tile_data)).unwrap();
    let t = &first.tile;
    let p = t.params.unwrap();
    assert_eq!(
        (
            first.is_fully_parsed(),
            t.seq_tile_info_present_flag,
            t.allow_tile_info_change,
            p.uniform_spacing,
            p.tile_cols,
            p.tile_rows,
            t.seq_sb_col_starts.as_ref(),
            t.seq_sb_row_starts.as_ref(),
            first.film_grain_params_present
        ),
        (
            true,
            true,
            Some(false),
            true,
            1,
            1,
            [0].as_slice(),
            [0].as_slice(),
            Some(false)
        )
    );
    first.tile.seq_sb_row_starts = std::sync::Arc::from([0, 1]);
    let second =
        parse_sequence_header_reusing(&mut reader_at_zero(&tile_data), Some(&first)).unwrap();
    let (a, b) = (&first.tile, &second.tile);
    assert!(std::sync::Arc::ptr_eq(
        &a.seq_sb_col_starts,
        &b.seq_sb_col_starts
    ));
    assert_eq!(
        (&*a.seq_sb_row_starts, &*b.seq_sb_row_starts),
        (&[0, 1][..], &[0][..])
    );
    let bounded = parse_bits(
        |b| {
            push_still_until_tile(b, 22, false);
            b.raw("10");
        },
        parse_sequence_header,
    )
    .unwrap();
    assert_eq!(
        (
            bounded.unimplemented_at,
            bounded.tile.params,
            bounded.film_grain_params_present
        ),
        (Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG"), None, None)
    );
}
#[test]
fn sequence_tile_config_records_non_uniform_start_arrays() {
    let tile = parse_bits(
        |b| b.raw("1100"),
        |r| parse_sequence_tile_config(r, tile_input(0)),
    )
    .unwrap();
    let p = tile.params.unwrap();
    assert_eq!(
        (
            tile.seq_tile_info_present_flag,
            tile.allow_tile_info_change,
            p.uniform_spacing,
            p.tile_cols,
            p.tile_rows,
            p.sb_cols,
            p.sb_rows
        ),
        (true, Some(true), false, 2, 1, 2, 1)
    );
    assert_eq!(
        (
            tile.seq_sb_col_starts.as_ref(),
            tile.seq_sb_row_starts.as_ref()
        ),
        ([0, 1].as_slice(), [0].as_slice())
    );
}
#[test]
fn sequence_tile_config_reserved_level_records_empty_start_arrays() {
    let tile = parse_bits(
        |b| b.raw("10"),
        |r| parse_sequence_tile_config(r, tile_input(22)),
    )
    .unwrap();
    assert_eq!(
        (
            tile.params,
            tile.seq_sb_col_starts.is_empty(),
            tile.seq_sb_row_starts.is_empty(),
            tile.unimplemented_at()
        ),
        (None, true, true, Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG"))
    );
}
#[test]
fn dispatch_sequence_header_trailing_and_extension_cases() {
    use crate::error::TrailingBitsErrorKind;
    use crate::obu::{ParsedObu, PayloadStatus, dispatch_obu_payload, read_obu_header_from_slice};
    let hdr = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
    assert!(
        matches!(dispatch_obu_payload(hdr, &still_bytes("0001"), ByteOffset::new(1)), Ok(PayloadStatus::Parsed(ParsedObu::SequenceHeader(ref h))) if h.is_fully_parsed())
    );
    assert!(matches!(
        dispatch_obu_payload(hdr, &still_bytes("0011"), ByteOffset::new(1)),
        Err(Error::InvalidObuExtension { .. })
    ));
    assert!(matches!(
        dispatch_obu_payload(hdr, &still_bytes("0000"), ByteOffset::new(1)),
        Err(Error::InvalidTrailingBits {
            kind: TrailingBitsErrorKind::MissingOneBit,
            ..
        })
    ));
    let bounded = bits_bytes(|b| {
        push_still_until_tile(b, 22, false);
        b.raw("10");
    });
    assert!(matches!(
        dispatch_obu_payload(hdr, &bounded, ByteOffset::new(1)),
        Ok(PayloadStatus::Unimplemented {
            feature: "AV2-5.4.2-SEQUENCE-TILE-CONFIG",
            ..
        })
    ));
}
