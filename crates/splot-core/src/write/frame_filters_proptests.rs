// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::{
        CdefStrengthSet, CdefStrengthSets, MAX_CDEF_STRENGTH_SETS, parse_cdef_params,
        parse_deblocking_filter_params, parse_gdf_params,
    };
    use crate::headers::sequence::{ChromaFormatIdc, SequenceHeaderId, SuperblockSize};
    use crate::hls::MfhId;
    use crate::span::ByteOffset;
    use crate::test_support::base_seq;
    use proptest::prelude::*;

    fn pack(bits: &[bool]) -> Vec<u8> {
        crate::test_bits::Bits::pack_padded(bits, 8)
    }

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    fn arbitrary_skip_txfm() -> impl Strategy<Value = CdefOnSkipTxfm> {
        prop_oneof![Just(CdefOnSkipTxfm::Adaptive), Just(CdefOnSkipTxfm::AlwaysOn), Just(CdefOnSkipTxfm::Disabled)]
    }

    fn arbitrary_sb_size() -> impl Strategy<Value = SuperblockSize> {
        prop_oneof![Just(SuperblockSize::Block64x64), Just(SuperblockSize::Block128x128), Just(SuperblockSize::Block256x256)]
    }

    fn mfh_from(mfh: Option<(bool, [bool; 4])>) -> Option<MultiFrameHeaderRecord> {
        mfh.map(|(update, apply)| {
            let mut m = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
            m.mfh_deblocking_filter_update = update;
            m.mfh_apply_deblocking_filter = apply;
            m
        })
    }

    proptest! {
        #[test]
        fn deblocking_round_trips(
            coded_lossless in any::<bool>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            df_par_bits_minus_2 in prop_oneof![0u8..=3, Just(30u8), Just(31u8), Just(255u8)],
            mfh in proptest::option::of((any::<bool>(), any::<[bool; 4]>())),
            bits in proptest::collection::vec(any::<bool>(), 0..40),
        ) {
            let rec = mfh_from(mfh);
            let packed = pack(&bits);
            if let Ok(params) = parse_deblocking_filter_params(&mut reader(&packed), coded_lossless, num_planes, df_par_bits_minus_2, false, rec.as_ref()) {
                let mut w = BitWriter::new();
                write_deblocking_filter_params(&mut w, &params, coded_lossless, num_planes, df_par_bits_minus_2, false, rec.as_ref()).unwrap();
                prop_assert_eq!(parse_deblocking_filter_params(&mut reader(&w.into_bytes()), coded_lossless, num_planes, df_par_bits_minus_2, false, rec.as_ref()).unwrap(), params);
            }
        }

        #[test]
        fn deblocking_writer_never_panics_on_constructed_models(
            apply in any::<[bool; 4]>(), present in any::<[bool; 4]>(), df_delta_q in any::<[i32; 4]>(),
            coded_lossless in any::<bool>(), num_planes in prop_oneof![Just(1u8), Just(3u8)],
            df_par_bits_minus_2 in any::<u8>(), mfh in proptest::option::of((any::<bool>(), any::<[bool; 4]>())),
        ) {
            let rec = mfh_from(mfh);
            let params = DeblockingFilterParams { allow_df_sub_pu: false, apply_deblocking_filter: apply, df_delta_q_present: present, df_delta_q };
            let mut w = BitWriter::new();
            if write_deblocking_filter_params(&mut w, &params, coded_lossless, num_planes, df_par_bits_minus_2, false, rec.as_ref()).is_err() {
                prop_assert_eq!(w.bit_len(), 0);
            }
        }

        #[test]
        fn gdf_round_trips(
            coded_lossless in any::<bool>(), enable_gdf in any::<bool>(), gdf_unit_matches_sb_size in any::<bool>(),
            disable_loopfilters_across_tiles in any::<bool>(), single_picture_header_flag in any::<bool>(),
            sb_size in arbitrary_sb_size(), mi_cols in 0u32..=65536, mi_rows in 0u32..=65536,
            tile_cols in 1u32..=64, tile_rows in 1u32..=64,
            col_starts in proptest::collection::vec(0u32..=65536, 0..=64),
            row_starts in proptest::collection::vec(0u32..=65536, 0..=64),
            bits in proptest::collection::vec(any::<bool>(), 0..16),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = true; f.enable_gdf = enable_gdf; f.gdf_unit_matches_sb_size = gdf_unit_matches_sb_size; f.disable_loopfilters_across_tiles = disable_loopfilters_across_tiles;
            let geometry = GdfGeometry { sb_size, mi_cols, mi_rows, tile_cols, tile_rows, mi_col_starts: &col_starts, mi_row_starts: &row_starts };
            let packed = pack(&bits);
            if let Ok(params) = parse_gdf_params(&mut reader(&packed), coded_lossless, &seq, geometry) {
                let mut w = BitWriter::new();
                write_gdf_params(&mut w, &params, coded_lossless, &seq, geometry).unwrap();
                prop_assert_eq!(parse_gdf_params(&mut reader(&w.into_bytes()), coded_lossless, &seq, geometry).unwrap(), params);
            }
        }

        #[test]
        fn gdf_writer_never_panics_on_constructed_models(
            gdf_frame_enable in any::<bool>(), gdf_per_block in proptest::option::of(any::<bool>()),
            gdf_pic_qc_idx in proptest::option::of(any::<u8>()), gdf_pic_scale_idx in proptest::option::of(any::<u8>()),
            coded_lossless in any::<bool>(), enable_gdf in any::<bool>(), gdf_unit_matches_sb_size in any::<bool>(),
            disable_loopfilters_across_tiles in any::<bool>(), single_picture_header_flag in any::<bool>(),
            sb_size in arbitrary_sb_size(), mi_cols in 0u32..=65536, mi_rows in 0u32..=65536,
            tile_cols in 1u32..=64, tile_rows in 1u32..=64,
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = true; f.enable_gdf = enable_gdf; f.gdf_unit_matches_sb_size = gdf_unit_matches_sb_size; f.disable_loopfilters_across_tiles = disable_loopfilters_across_tiles;
            let geometry = GdfGeometry { sb_size, mi_cols, mi_rows, tile_cols, tile_rows, mi_col_starts: &[0], mi_row_starts: &[0] };
            let params = GdfParams { gdf_frame_enable, gdf_per_block, gdf_pic_qc_idx, gdf_pic_scale_idx };
            let mut w = BitWriter::new();
            if write_gdf_params(&mut w, &params, coded_lossless, &seq, geometry).is_err() {
                prop_assert_eq!(w.bit_len(), 0);
            }
        }

        #[test]
        fn cdef_round_trips(
            coded_lossless in any::<bool>(), enable_cdef in any::<bool>(), mono in any::<bool>(),
            single_picture_header_flag in any::<bool>(), cdef_on_skip_txfm in arbitrary_skip_txfm(),
            bits in proptest::collection::vec(any::<bool>(), 0..80),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = enable_cdef; f.cdef_on_skip_txfm = cdef_on_skip_txfm;
            let packed = pack(&bits);
            if let Ok(params) = parse_cdef_params(&mut reader(&packed), coded_lossless, &seq) {
                let mut w = BitWriter::new();
                write_cdef_params(&mut w, &params, coded_lossless, &seq).unwrap();
                prop_assert_eq!(parse_cdef_params(&mut reader(&w.into_bytes()), coded_lossless, &seq).unwrap(), params);
            }
        }

        #[test]
        fn cdef_writer_never_panics_on_constructed_models(
            cdef_frame_enable in any::<bool>(), cdef_damping in proptest::option::of(any::<u8>()),
            cdef_strengths in proptest::option::of(any::<u8>()), cdef_on_skip_txfm_frame_enable in proptest::option::of(any::<bool>()),
            sets in proptest::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()), 0..12),
            coded_lossless in any::<bool>(), enable_cdef in any::<bool>(), mono in any::<bool>(),
            single_picture_header_flag in any::<bool>(), cdef_on_skip_txfm in arbitrary_skip_txfm(),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = enable_cdef; f.cdef_on_skip_txfm = cdef_on_skip_txfm;
            let sets: Vec<_> = sets.into_iter().map(|(y_pri_strength, y_sec_strength, uv_pri_strength, uv_sec_strength)| CdefStrengthSet { y_pri_strength, y_sec_strength, uv_pri_strength, uv_sec_strength }).collect();
            let strengths = CdefStrengthSets::from_slice(&sets[..sets.len().min(MAX_CDEF_STRENGTH_SETS)]).unwrap();
            let params = CdefParams { cdef_frame_enable, cdef_damping, cdef_strengths, cdef_on_skip_txfm_frame_enable, strengths };
            let mut w = BitWriter::new();
            if write_cdef_params(&mut w, &params, coded_lossless, &seq).is_err() {
                prop_assert_eq!(w.bit_len(), 0);
            }
        }
    }
}
