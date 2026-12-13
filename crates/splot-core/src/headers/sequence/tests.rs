// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[test]
fn profile_idc_round_trips_every_5_bit_value() {
    for value in 0u8..=31 {
        assert_eq!(ProfileIdc::from_bits(value).get(), value);
    }
}

#[test]
fn profile_idc_classifies_table_a1_values() {
    assert_eq!(ProfileIdc::from_bits(0), ProfileIdc::Main420Ip0);
    assert_eq!(ProfileIdc::from_bits(1), ProfileIdc::Main420Ip1);
    assert_eq!(ProfileIdc::from_bits(2), ProfileIdc::Main420Ip2);
    assert_eq!(ProfileIdc::from_bits(3), ProfileIdc::Main422Ip1);
    assert_eq!(ProfileIdc::from_bits(4), ProfileIdc::Main444Ip1);
    assert_eq!(ProfileIdc::from_bits(31), ProfileIdc::Configurable);
    for value in 5u8..=30 {
        assert_eq!(ProfileIdc::from_bits(value), ProfileIdc::Reserved(value));
        assert!(ProfileIdc::from_bits(value).is_reserved());
        assert!(!ProfileIdc::from_bits(value).is_configurable());
    }
    assert!(ProfileIdc::from_bits(31).is_configurable());
    assert!(!ProfileIdc::from_bits(0).is_reserved());
}

#[test]
fn profile_idc_ord_matches_raw_value_order() {
    let mut ids: Vec<ProfileIdc> = (0u8..=31).rev().map(ProfileIdc::from_bits).collect();
    ids.sort();
    let sorted: Vec<u8> = ids.iter().map(|p| p.get()).collect();
    assert_eq!(sorted, (0u8..=31).collect::<Vec<_>>());
}

#[test]
fn profile_idc_identity_is_canonical_under_misconstruction() {
    let configurable_via_reserved = ProfileIdc::Reserved(31);
    assert_eq!(configurable_via_reserved, ProfileIdc::Configurable);
    assert!(configurable_via_reserved.is_configurable());
    assert!(!configurable_via_reserved.is_reserved());
    assert_eq!(ProfileIdc::Reserved(0), ProfileIdc::Main420Ip0);
    assert!(ProfileIdc::Reserved(2) < ProfileIdc::Main422Ip1);
    assert_eq!(ProfileIdc::from_bits(0xE0), ProfileIdc::Main420Ip0);
}

use crate::test_bits::Bits;

fn valid_single_picture_prefix() -> Vec<u8> {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0) }
    crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0) }
    bits.into_bytes()
}

#[test]
fn parses_single_picture_general_sequence_header() {
    let data = valid_single_picture_prefix();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert_eq!(header.seq_header_id.get(), 0);
    assert!(header.single_picture_header_flag);
    assert_eq!(header.seq_tier, Tier::Main);
    assert_eq!(header.chroma_format_idc, ChromaFormatIdc::Yuv420);
    assert_eq!(header.bit_depth_idc.bit_depth(), 10);
    assert_eq!(header.seq_lcr_id.get(), 0);
    assert!(header.still_picture);
    assert_eq!(header.max_tlayer_id.get(), 0);
    assert_eq!(header.max_mlayer_id.get(), 0);
    assert_eq!(header.seq_max_mlayer_count.get(), 1);
    assert!(header.monotonic_output_order_flag);
    assert_eq!(header.frame_width_bits.get(), 4);
    assert_eq!(header.frame_height_bits.get(), 4);
    assert_eq!(header.max_frame_width.get(), 16);
    assert_eq!(header.max_frame_height.get(), 8);
    assert!(!header.seq_cropping_window_present_flag);
    assert_eq!(header.cropping_window, CroppingWindow::default());
}

#[test]
fn parses_non_single_picture_general_sequence_header() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(1, 5), bit(0), f(2, 5), uvlc(2), uvlc(1) }
    crate::test_bits::tbits! { bits; f(5, 3), bit(0), f(2, 2), f(0, 3), bit(0), f(3, 4) }
    crate::test_bits::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), raw("01"), f(2, 4), raw("00") }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert_eq!(header.seq_header_id.get(), 0);
    assert_eq!(header.seq_profile_idc.get(), 1);
    assert!(!header.single_picture_header_flag);
    assert_eq!(header.seq_level_idx.get(), 2);
    assert_eq!(header.seq_tier, Tier::Main);
    assert_eq!(header.chroma_format_idc, ChromaFormatIdc::Yuv444);
    assert_eq!(header.bit_depth_idc, BitDepthIdc::Eight);
    assert_eq!(header.seq_lcr_id.get(), 5);
    assert!(!header.still_picture);
    assert_eq!(header.max_tlayer_id.get(), 2);
    assert_eq!(header.max_mlayer_id.get(), 0);
    assert_eq!(header.seq_max_mlayer_count.get(), 1);
    assert!(!header.monotonic_output_order_flag);
    assert!(!header.seq_cropping_window_present_flag);
    assert_eq!(header.seq_initial_display_delay_minus_1, Some(2));
    assert!(!header.decoder_model_info_present_flag);
    assert_eq!(header.num_units_in_decoding_tick, None);
    assert!(!header.seq_decoder_model_info_present_flag);
    assert!(!header.mlayer_dependency_present_flag);
    assert!(!header.tlayer_dependency_present_flag);
    assert!(!header.multi_tlayer_dependency_map_present_flag);
}

fn push_general_header_until_dependency_maps(
    bits: &mut Bits,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) {
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0) }
    crate::test_bits::tbits! { bits; f(0, 3), bit(0), f(max_tlayer_id, 2), f(max_mlayer_id, 3) }
    if max_mlayer_id > 0 {
        let n = u32::BITS - max_mlayer_id.leading_zeros();
        bits.f(max_mlayer_id, n);
    }
    crate::test_bits::tbits! { bits; bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("000") }
}

fn mlayer(value: u8) -> EmbeddedLayerId {
    EmbeddedLayerId::from_bits(value)
}

fn tlayer(value: u8) -> TemporalLayerId {
    TemporalLayerId::from_bits(value)
}

#[test]
fn dependency_maps_default_fill_when_flags_absent() {
    let mut bits = Bits::default();
    push_general_header_until_dependency_maps(&mut bits, 2, 1);
    bits.raw("00");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert!(!header.mlayer_dependency_present_flag);
    assert!(!header.tlayer_dependency_present_flag);
    assert!(!header.multi_tlayer_dependency_map_present_flag);
    let m_map = header.mlayer_dependency_map;
    assert!(m_map.depends_on(mlayer(0), mlayer(0)));
    assert!(m_map.depends_on(mlayer(1), mlayer(0)));
    assert!(m_map.depends_on(mlayer(1), mlayer(1)));
    assert!(!m_map.depends_on(mlayer(0), mlayer(1))); // refLayer > currLayer
    assert!(!m_map.depends_on(mlayer(2), mlayer(0))); // currLayer 2 > max_mlayer_id 1
    assert!(!m_map.depends_on(mlayer(2), mlayer(2)));
    let t_map = header.tlayer_dependency_map;
    assert!(t_map.depends_on(mlayer(0), tlayer(2), tlayer(0)));
    assert!(t_map.depends_on(mlayer(1), tlayer(2), tlayer(0)));
    assert!(t_map.depends_on(mlayer(1), tlayer(2), tlayer(2)));
    assert!(!t_map.depends_on(mlayer(0), tlayer(1), tlayer(2))); // refTLayer > currTLayer
    for reference in 0..MAX_NUM_TLAYERS as u8 {
        assert!(!t_map.depends_on(mlayer(0), tlayer(3), tlayer(reference)));
    }
    assert!(!t_map.depends_on(mlayer(2), tlayer(1), tlayer(0))); // mLayer 2 > max_mlayer_id 1
}

#[test]
fn mlayer_dependency_override_bit_order() {
    let mut bits = Bits::default();
    push_general_header_until_dependency_maps(&mut bits, 0, 2);
    bits.raw("101110");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert!(header.mlayer_dependency_present_flag);
    assert!(!header.tlayer_dependency_present_flag);
    let m_map = header.mlayer_dependency_map;
    assert!(!m_map.depends_on(mlayer(1), mlayer(1))); // signaled diagonal zero
    assert!(m_map.depends_on(mlayer(1), mlayer(0)));
    assert!(m_map.depends_on(mlayer(2), mlayer(2)));
    assert!(m_map.depends_on(mlayer(2), mlayer(1)));
    assert!(!m_map.depends_on(mlayer(2), mlayer(0))); // proves descending order
    assert!(m_map.depends_on(mlayer(0), mlayer(0))); // row 0 keeps the default
    assert!(
        header
            .tlayer_dependency_map
            .depends_on(mlayer(2), tlayer(0), tlayer(0))
    );
}

#[test]
fn mlayer_presence_map_closes_transitive_dependency() {
    let mut dep = MLayerDependencyMap::default_for(mlayer(2));
    dep.set(1, 1, false); // signaled diagonal zero (irrelevant to presence — reflexive)
    dep.set(2, 0, false); // clear the DIRECT 2 -> 0 edge
    assert!(!dep.depends_on(mlayer(2), mlayer(0)));
    assert!(dep.depends_on(mlayer(2), mlayer(1)));
    assert!(dep.depends_on(mlayer(1), mlayer(0)));
    let presence = dep.presence_map();
    assert!(presence.is_present(mlayer(0), mlayer(0)));
    assert!(presence.is_present(mlayer(1), mlayer(1)));
    assert!(presence.is_present(mlayer(2), mlayer(2)));
    assert!(presence.is_present(mlayer(1), mlayer(0)));
    assert!(presence.is_present(mlayer(2), mlayer(1)));
    assert!(presence.is_present(mlayer(2), mlayer(0)));
    assert!(!presence.is_present(mlayer(0), mlayer(1)));
    assert!(!presence.is_present(mlayer(0), mlayer(2)));
    assert!(!presence.is_present(mlayer(1), mlayer(2)));
}

#[test]
fn content_interpretation_prefers_a_nearer_inherited_source() {
    let mut dependencies = MLayerDependencyMap::default_for(mlayer(3));
    dependencies.set(2, 1, false);
    dependencies.set(3, 0, false);
    let sources = dependencies
        .presence_map()
        .content_interpretation_sources([true, true, false, false, false, false, false, false]);
    assert_eq!(
        &sources[..4],
        &[
            Some(mlayer(0)),
            Some(mlayer(1)),
            Some(mlayer(0)),
            Some(mlayer(2))
        ]
    );
}

#[test]
fn tlayer_dependency_row0_replication() {
    let mut bits = Bits::default();
    push_general_header_until_dependency_maps(&mut bits, 1, 1);
    bits.raw("01010");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert!(header.tlayer_dependency_present_flag);
    assert!(!header.multi_tlayer_dependency_map_present_flag);
    let t_map = header.tlayer_dependency_map;
    assert!(t_map.depends_on(mlayer(0), tlayer(1), tlayer(1)));
    assert!(!t_map.depends_on(mlayer(0), tlayer(1), tlayer(0)));
    assert!(t_map.depends_on(mlayer(1), tlayer(1), tlayer(1)));
    assert!(!t_map.depends_on(mlayer(1), tlayer(1), tlayer(0)));
    assert!(!t_map.depends_on(mlayer(2), tlayer(1), tlayer(1)));
}

#[test]
fn tlayer_dependency_multi_rows_signaled() {
    let mut bits = Bits::default();
    push_general_header_until_dependency_maps(&mut bits, 1, 1);
    bits.raw("0111001");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert!(header.tlayer_dependency_present_flag);
    assert!(header.multi_tlayer_dependency_map_present_flag);
    let t_map = header.tlayer_dependency_map;
    assert!(t_map.depends_on(mlayer(0), tlayer(1), tlayer(1)));
    assert!(!t_map.depends_on(mlayer(0), tlayer(1), tlayer(0)));
    assert!(!t_map.depends_on(mlayer(1), tlayer(1), tlayer(1)));
    assert!(t_map.depends_on(mlayer(1), tlayer(1), tlayer(0)));
}

#[test]
fn single_picture_header_collapses_maps() {
    let data = valid_single_picture_prefix();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header_general(&mut reader).unwrap();
    assert!(!header.mlayer_dependency_present_flag);
    assert!(!header.tlayer_dependency_present_flag);
    assert!(!header.multi_tlayer_dependency_map_present_flag);
    let m_map = header.mlayer_dependency_map;
    assert!(m_map.depends_on(mlayer(0), mlayer(0)));
    assert!(!m_map.depends_on(mlayer(1), mlayer(0)));
    assert!(!m_map.depends_on(mlayer(1), mlayer(1)));
    let t_map = header.tlayer_dependency_map;
    assert!(t_map.depends_on(mlayer(0), tlayer(0), tlayer(0)));
    assert!(!t_map.depends_on(mlayer(0), tlayer(1), tlayer(0)));
    assert!(!t_map.depends_on(mlayer(1), tlayer(0), tlayer(0)));
}

#[test]
fn dependency_map_truncation_reports_eof() {
    let mut bits = Bits::default();
    push_general_header_until_dependency_maps(&mut bits, 3, 7);
    bits.raw("011");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::UnexpectedEof { .. })
    ));
    for len in 0..data.len() {
        let mut reader = BitReader::new(&data[..len], ByteOffset::new(0));
        assert!(parse_sequence_header_general(&mut reader).is_err());
    }
}

#[test]
fn rejects_seq_header_id_out_of_range() {
    let mut bits = Bits::default();
    bits.uvlc(MAX_SEQ_NUM);
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::SeqHeaderIdOutOfRange,
            ..
        })
    ));
}

#[test]
fn rejects_chroma_format_out_of_range() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(4) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::ChromaFormatOutOfRange,
            ..
        })
    ));
}

#[test]
fn rejects_bit_depth_out_of_range() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(2) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::BitDepthOutOfRange,
            ..
        })
    ));
}

#[test]
fn rejects_seq_max_mlayer_count_out_of_range() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0) }
    crate::test_bits::tbits! { bits; f(0, 3), bit(0), f(0, 2), f(2, 3), f(3, 2) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::SeqMaxMlayerCountOutOfRange,
            ..
        })
    ));
}

#[test]
fn rejects_crop_offset_out_of_range() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0) }
    crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(1), uvlc(16) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::CropLeftOutOfRange,
            ..
        })
    ));
}

#[test]
fn rejects_zero_num_units_in_decoding_tick() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0) }
    crate::test_bits::tbits! { bits; f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1), f(3, 4) }
    crate::test_bits::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), raw("001"), f(0, 32) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::TimingNumUnitsZero,
            ..
        })
    ));
}

#[test]
fn reports_eof() {
    let mut reader = BitReader::new(&[], ByteOffset::new(0));
    assert!(matches!(
        parse_sequence_header_general(&mut reader),
        Err(Error::UnexpectedEof { .. })
    ));
}

fn push_still_picture_header(bits: &mut Bits) {
    push_still_picture_header_until_tile(bits, 0, false);
    bits.raw("00");
}

#[test]
fn parses_full_still_picture_sequence_header() {
    let mut bits = Bits::default();
    push_still_picture_header(&mut bits);
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header(&mut reader).unwrap();
    assert!(header.is_fully_parsed());
    assert_eq!(header.unimplemented_at, None);
    assert_eq!(header.film_grain_params_present, Some(false));
    let partition = header.partition.unwrap();
    assert_eq!(partition.seq_sb_size(), SuperblockSize::Block64x64);
    assert_eq!(partition.max_pb_aspect_ratio, 8);
    let inter = header.inter.unwrap();
    assert_eq!(inter.drl_reorder, DrlReorder::Disabled);
    assert_eq!(inter.num_ref_frames, 2);
    assert_eq!(inter.order_hint_bits, 0);
    let scc = header.screen_content.unwrap();
    assert_eq!(scc.seq_force_screen_content_tools, 2);
    assert_eq!(scc.seq_force_integer_mv, 2);
    assert!(header.tile.unwrap().allow_tile_info_change.is_none());
}

#[test]
fn sequence_partition_config_reads_inferred_values() {
    let mut bits = Bits::default();
    bits.raw("1111110");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let partition = parse_sequence_partition_config(&mut reader, false, false).unwrap();
    assert!(partition.use_256x256_superblock);
    assert!(!partition.use_128x128_superblock);
    assert_eq!(partition.seq_sb_size(), SuperblockSize::Block256x256);
    assert!(partition.enable_extended_sdp);
    assert!(partition.enable_uneven_4way_partitions);
    assert_eq!(partition.max_pb_aspect_ratio, 2);
}

#[test]
fn sequence_partition_config_infers_128x128_superblock() {
    let mut bits = Bits::default();
    bits.raw("01000");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let partition = parse_sequence_partition_config(&mut reader, false, false).unwrap();
    assert_eq!(partition.seq_sb_size(), SuperblockSize::Block128x128);
    assert_eq!(partition.max_pb_aspect_ratio, 8);
}

#[test]
fn sequence_intra_config_infers_cfl_filter_for_monochrome() {
    let mut bits = Bits::default();
    for _ in 0..4 {
        bits.bit(0);
    }
    bits.raw("00");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let intra = parse_sequence_intra_config(&mut reader, true).unwrap();
    assert_eq!(intra.cfl_ds_filter_index, 0);
    assert_eq!(reader.bit_offset().get(), 6);
}

#[test]
fn sequence_intra_config_reads_cfl_filter_when_chroma_present() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; raw("0001"), f(2, 2), raw("00") }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let intra = parse_sequence_intra_config(&mut reader, false).unwrap();
    assert!(intra.enable_cfl_intra);
    assert_eq!(intra.cfl_ds_filter_index, 2);
}

#[test]
fn sequence_inter_config_still_picture_branch_has_no_order_hints() {
    let mut bits = Bits::default();
    bits.raw("01000");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let inter = parse_sequence_inter_config(&mut reader, true).unwrap();
    assert_eq!(inter.order_hint_bits, 0);
    assert_eq!(inter.num_ref_frames, 2);
    assert_eq!(inter.drl_reorder, DrlReorder::Disabled);
    assert!(inter.seq_enabled_motion_modes.iter().all(|&m| !m));
}

#[test]
fn sequence_scc_config_single_picture_uses_select_values() {
    let mut reader = BitReader::new(&[], ByteOffset::new(0));
    let scc = parse_sequence_scc_config(&mut reader, true).unwrap();
    assert_eq!(scc.seq_force_screen_content_tools, 2);
    assert_eq!(scc.seq_force_integer_mv, 2);
}

#[test]
fn sequence_filter_config_reads_tool_flags_without_filtering() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; raw("110110110"), f(2, 2) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let filter =
        parse_sequence_filter_config(&mut reader, true, SuperblockSize::Block128x128).unwrap();
    assert!(filter.disable_loopfilters_across_tiles);
    assert!(filter.enable_cdef);
    assert!(filter.enable_restoration);
    assert!(filter.lr_pc_wiener_disabled);
    assert!(filter.lr_tools_uv_present);
    assert!(filter.lr_uv_wiener_nonsep_disabled);
    assert!(filter.lr_uv_pc_wiener_disabled);
    assert_eq!(filter.cdef_on_skip_txfm, CdefOnSkipTxfm::Adaptive);
    assert_eq!(filter.df_par_bits_minus_2, 2);
}

#[test]
fn sequence_filter_config_infers_no_uv_pc_wiener_without_restoration() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; raw("00000"), f(0, 2) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let filter =
        parse_sequence_filter_config(&mut reader, true, SuperblockSize::Block64x64).unwrap();
    assert!(!filter.enable_restoration);
    assert!(!filter.lr_uv_pc_wiener_disabled);
}

#[test]
fn sequence_tq_config_mirrors_uv_dc_delta_when_equal() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; raw("00000000001"), f(19, 5), bit(1) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let tq = parse_sequence_transform_quant_entropy_config(&mut reader, false, true).unwrap();
    assert!(tq.equal_ac_dc_q);
    assert_eq!(tq.base_uv_ac_delta_q, 19);
    assert_eq!(tq.base_uv_dc_delta_q, 19);
    assert!(!tq.uv_dc_delta_q_enabled);
}

#[test]
fn sequence_filter_config_reads_gdf_unit_flag_for_64x64() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; raw("00110000"), f(0, 2) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let filter =
        parse_sequence_filter_config(&mut reader, false, SuperblockSize::Block64x64).unwrap();
    assert!(filter.enable_gdf);
    assert!(filter.gdf_unit_matches_sb_size);
    assert_eq!(filter.cdef_on_skip_txfm, CdefOnSkipTxfm::Adaptive);
}

#[test]
fn sequence_timing_rejects_zero_display_tick() {
    let mut bits = Bits::default();
    bits.f(0, 32);
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_timing_info(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::TimingDisplayTickZero,
            ..
        })
    ));
}

#[test]
fn sequence_timing_rejects_zero_time_scale() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; f(1, 32), f(0, 32) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    assert!(matches!(
        parse_timing_info(&mut reader),
        Err(Error::InvalidSequenceHeader {
            kind: SequenceHeaderErrorKind::TimingTimeScaleZero,
            ..
        })
    ));
}

#[test]
fn sequence_timing_parses_equal_picture_interval() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; f(1000, 32), f(60000, 32), bit(1), uvlc(5) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let timing = parse_timing_info(&mut reader).unwrap();
    assert_eq!(timing.num_units_in_display_tick, 1000);
    assert_eq!(timing.time_scale, 60000);
    assert!(timing.equal_picture_interval);
    assert_eq!(timing.num_ticks_per_picture_minus_1, Some(5));
}

#[test]
fn sequence_decoder_model_info_parses_delays() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(7), uvlc(9), bit(1) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let info = parse_sequence_decoder_model_info(&mut reader).unwrap();
    assert_eq!(info.decoder_buffer_delay, 7);
    assert_eq!(info.encoder_buffer_delay, 9);
    assert!(info.low_delay_mode_flag);
}

#[test]
fn sequence_segment_config_parses_seg_info() {
    let mut bits = Bits::default();
    bits.raw("010");
    for _ in 0..(8 * crate::segment::SEG_LVL_MAX) {
        bits.bit(0);
    }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let segment = parse_sequence_segment_config(&mut reader).unwrap();
    assert_eq!(segment.max_segments, 8);
    assert!(segment.seq_seg_info_present_flag);
    assert_eq!(segment.seq_allow_seg_info_change, Some(false));
    let info = segment
        .segment_info
        .expect("segment info is parsed when present");
    assert_eq!(info.num_segments, 8);
}

#[test]
fn sequence_segment_config_absent_has_no_segment_info() {
    let mut bits = Bits::default();
    bits.raw("10");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let segment = parse_sequence_segment_config(&mut reader).unwrap();
    assert_eq!(segment.max_segments, 16);
    assert!(!segment.seq_seg_info_present_flag);
    assert_eq!(segment.segment_info, None);
}

#[test]
fn sequence_header_composite_parses_segment_info() {
    let mut bits = Bits::default();
    push_still_picture_header_until_tile(&mut bits, 0, true);
    bits.raw("00");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header(&mut reader).unwrap();
    assert!(header.is_fully_parsed());
    assert_eq!(header.unimplemented_at, None);
    let segment = header.segment.unwrap();
    assert!(segment.seq_seg_info_present_flag);
    let info = segment.segment_info.expect("segment info present");
    assert_eq!(info.num_segments, 8);
    assert_eq!(header.film_grain_params_present, Some(false));
}

#[test]
fn sequence_header_composite_parses_tile_params() {
    let mut bits = Bits::default();
    push_still_picture_header_until_tile(&mut bits, 0, false);
    bits.raw("1010");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header(&mut reader).unwrap();
    assert!(header.is_fully_parsed());
    assert_eq!(header.unimplemented_at, None);
    let tile = header.tile.unwrap();
    assert!(tile.seq_tile_info_present_flag);
    assert_eq!(tile.allow_tile_info_change, Some(false));
    let params = tile.params.expect("tile params parsed for a valid level");
    assert!(params.uniform_spacing);
    assert_eq!(params.tile_cols, 1);
    assert_eq!(params.tile_rows, 1);
    assert_eq!(tile.seq_sb_col_starts.as_ref(), [0].as_slice());
    assert_eq!(tile.seq_sb_row_starts.as_ref(), [0].as_slice());
    assert_eq!(header.film_grain_params_present, Some(false));
}

#[test]
fn repeated_sequence_reuses_only_matching_tile_starts() {
    let mut bits = Bits::default();
    push_still_picture_header_until_tile(&mut bits, 0, false);
    bits.raw("1010");
    let data = bits.into_bytes();
    let reader = || BitReader::new(&data, ByteOffset::new(0));
    let mut first = parse_sequence_header(&mut reader()).unwrap();
    first.tile.as_mut().unwrap().seq_sb_row_starts = std::sync::Arc::from([0, 1]);
    let second = parse_sequence_header_reusing(&mut reader(), Some(&first)).unwrap();
    let (a, b) = (first.tile.unwrap(), second.tile.unwrap());
    assert!(std::sync::Arc::ptr_eq(
        &a.seq_sb_col_starts,
        &b.seq_sb_col_starts
    ));
    assert_eq!(&*a.seq_sb_row_starts, &[0, 1]);
    assert_eq!(&*b.seq_sb_row_starts, &[0]);
}

#[test]
fn sequence_tile_config_records_non_uniform_start_arrays() {
    let input = TileParamsInput {
        frame_width: 128,
        frame_height: 8,
        uniform_sb_size: SuperblockSize::Block64x64,
        sb_size: SuperblockSize::Block64x64,
        is_bridge: false,
        seq_tier: Tier::Main,
        seq_level_idx: LevelIdx::from_bits(0),
    };
    let mut bits = Bits::default();
    bits.raw("1100");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let tile = parse_sequence_tile_config(&mut reader, input).unwrap();
    assert!(tile.seq_tile_info_present_flag);
    assert_eq!(tile.allow_tile_info_change, Some(true));
    let params = tile.params.expect("non-reserved level parses tile params");
    assert!(!params.uniform_spacing);
    assert_eq!(params.tile_cols, 2);
    assert_eq!(params.tile_rows, 1);
    assert_eq!(params.sb_cols, 2);
    assert_eq!(params.sb_rows, 1);
    assert_eq!(tile.seq_sb_col_starts.as_ref(), [0, 1].as_slice());
    assert_eq!(tile.seq_sb_row_starts.as_ref(), [0].as_slice());
}

#[test]
fn sequence_tile_config_reserved_level_records_empty_start_arrays() {
    let input = TileParamsInput {
        frame_width: 128,
        frame_height: 8,
        uniform_sb_size: SuperblockSize::Block64x64,
        sb_size: SuperblockSize::Block64x64,
        is_bridge: false,
        seq_tier: Tier::Main,
        seq_level_idx: LevelIdx::from_bits(22),
    };
    let mut bits = Bits::default();
    bits.raw("10");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let tile = parse_sequence_tile_config(&mut reader, input).unwrap();
    assert!(tile.params.is_none());
    assert!(tile.seq_sb_col_starts.is_empty());
    assert!(tile.seq_sb_row_starts.is_empty());
    assert_eq!(
        tile.unimplemented_at(),
        Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG")
    );
}

#[test]
fn sequence_header_composite_bounds_at_reserved_level_tile_params() {
    let mut bits = Bits::default();
    push_still_picture_header_until_tile(&mut bits, 22, false);
    bits.raw("10");
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let header = parse_sequence_header(&mut reader).unwrap();
    assert_eq!(
        header.unimplemented_at,
        Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG")
    );
    assert!(header.filter.is_some());
    assert!(header.tile.unwrap().params.is_none());
    assert_eq!(header.film_grain_params_present, None);
}

fn push_still_picture_header_until_tile(
    bits: &mut Bits,
    seq_level_idx: u32,
    segment_info_present: bool,
) {
    crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(seq_level_idx, 5), uvlc(0) }
    crate::test_bits::tbits! { bits; uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
    crate::test_bits::tbits! { bits; raw("0000000"), bit(u8::from(segment_info_present)) }
    if segment_info_present {
        bits.bit(0);
        for _ in 0..(8 * crate::segment::SEG_LVL_MAX) {
            bits.bit(0);
        }
    }
    crate::test_bits::tbits! { bits; raw("0000"), f(0, 2), raw("000100000000000001"), f(0, 5) }
    crate::test_bits::tbits! { bits; raw("000000"), f(0, 2) }
}

#[test]
fn sequence_header_child_payload_eof_never_panics() {
    let mut bits = Bits::default();
    push_still_picture_header(&mut bits);
    let full = bits.into_bytes();
    for len in 0..full.len() {
        let mut reader = BitReader::new(&full[..len], ByteOffset::new(0));
        let _ = parse_sequence_header(&mut reader);
    }
}

#[test]
fn dispatch_round_trips_full_sequence_header_with_trailing_bits() {
    use crate::obu::{ParsedObu, PayloadStatus, dispatch_obu_payload, read_obu_header_from_slice};
    let mut bits = Bits::default();
    push_still_picture_header(&mut bits);
    bits.raw("01");
    let payload = bits.into_bytes();
    let header = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
    let status = dispatch_obu_payload(header, &payload, ByteOffset::new(1)).unwrap();
    assert!(matches!(
        status,
        PayloadStatus::Parsed(ParsedObu::SequenceHeader(ref h)) if h.is_fully_parsed()
    ));
}

#[test]
fn dispatch_rejects_sequence_header_nonzero_obu_extension_flag() {
    use crate::obu::{dispatch_obu_payload, read_obu_header_from_slice};
    let mut bits = Bits::default();
    push_still_picture_header(&mut bits);
    bits.raw("11");
    let payload = bits.into_bytes();
    let header = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
    assert!(matches!(
        dispatch_obu_payload(header, &payload, ByteOffset::new(1)),
        Err(Error::InvalidObuExtension { .. })
    ));
}

#[test]
fn dispatch_rejects_sequence_header_bad_trailing_bits() {
    use crate::error::TrailingBitsErrorKind;
    use crate::obu::{dispatch_obu_payload, read_obu_header_from_slice};
    let mut bits = Bits::default();
    push_still_picture_header(&mut bits);
    bits.raw("00");
    let payload = bits.into_bytes();
    let header = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
    assert!(matches!(
        dispatch_obu_payload(header, &payload, ByteOffset::new(1)),
        Err(Error::InvalidTrailingBits {
            kind: TrailingBitsErrorKind::MissingOneBit,
            ..
        })
    ));
}

#[test]
fn dispatch_reports_bounded_sequence_header_as_unimplemented() {
    use crate::obu::{PayloadStatus, dispatch_obu_payload, read_obu_header_from_slice};
    let mut bits = Bits::default();
    push_still_picture_header_until_tile(&mut bits, 22, false);
    bits.raw("10");
    let payload = bits.into_bytes();
    let header = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
    assert!(matches!(
        dispatch_obu_payload(header, &payload, ByteOffset::new(1)),
        Ok(PayloadStatus::Unimplemented {
            feature: "AV2-5.4.2-SEQUENCE-TILE-CONFIG",
            ..
        })
    ));
}
