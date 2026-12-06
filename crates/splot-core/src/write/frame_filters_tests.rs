// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::{
        CdefStrengthSets, parse_cdef_params, parse_deblocking_filter_params, parse_gdf_params,
    };
    use crate::headers::sequence::SuperblockSize;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::test_support::base_geometry;

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    fn base_filter() -> CoreSeqFilterView {
        CoreSeqFilterView {
            enable_cdef: true,
            enable_gdf: true,
            gdf_unit_matches_sb_size: false,
            disable_loopfilters_across_tiles: false,
            cdef_on_skip_txfm: CdefOnSkipTxfm::Adaptive,
            df_par_bits_minus_2: 0,
            enable_df_sub_pu: false,
            single_picture_header_flag: false,
        }
    }

    fn roundtrip_deblocking(
        bits: Bits,
        coded_lossless: bool,
        num_planes: u8,
        df_par_bits_minus_2: u8,
        mfh: Option<&MfhDeblockingView>,
    ) {
        let data = bits.into_bytes();
        let mut rd = reader(&data);
        let params = parse_deblocking_filter_params(
            &mut rd,
            coded_lossless,
            num_planes,
            df_par_bits_minus_2,
            false,
            mfh,
        )
        .unwrap();
        let mut w = BitWriter::new();
        write_deblocking_filter_params(
            &mut w,
            &params,
            coded_lossless,
            num_planes,
            df_par_bits_minus_2,
            false,
            mfh,
        )
        .unwrap();
        assert_eq!(w.bit_len(), rd.consumed_bits());
        assert_eq!(
            parse_deblocking_filter_params(
                &mut reader(&w.into_bytes()),
                coded_lossless,
                num_planes,
                df_par_bits_minus_2,
                false,
                mfh,
            )
            .unwrap(),
            params
        );
    }

    #[test]
    fn deblocking_round_trips_and_rejects() {
        roundtrip_deblocking(Bits::default(), true, 3, 0, None);
        let mut b = Bits::default();
        b.raw("1000");
        b.bit(1);
        b.su(-2, 4);
        roundtrip_deblocking(b, false, 3, 0, None);

        let mfh = MfhDeblockingView {
            mfh_deblocking_filter_update: true,
            mfh_apply_deblocking_filter: [true, false, false, false],
        };
        let mut b = Bits::default();
        b.bit(0);
        roundtrip_deblocking(b, false, 3, 0, Some(&mfh));

        let bad_mfh = DeblockingFilterParams {
            allow_df_sub_pu: false,
            apply_deblocking_filter: [true, true, false, false],
            df_delta_q_present: [false; 4],
            df_delta_q: [0; 4],
        };
        let mut w = BitWriter::new();
        assert!(
            write_deblocking_filter_params(&mut w, &bad_mfh, false, 3, 0, false, Some(&mfh))
                .is_err()
        );
        assert_eq!(w.bit_len(), 0);

        let bad_lossless =
            DeblockingFilterParams::new([true, false, false, false], [false; 4], [0; 4]);
        let mut w = BitWriter::new();
        assert!(
            write_deblocking_filter_params(&mut w, &bad_lossless, true, 3, 0, false, None).is_err()
        );
        assert_eq!(w.bit_len(), 0);
    }

    #[test]
    fn deblocking_allow_df_sub_pu_round_trips_on_an_open_gate() {
        for allow in [false, true] {
            let mut bits = Bits::default();
            bits.bit(u8::from(allow));
            bits.raw("10000");
            let data = bits.into_bytes();
            let mut rd = reader(&data);
            let params = parse_deblocking_filter_params(&mut rd, false, 3, 0, true, None).unwrap();
            assert_eq!(params.allow_df_sub_pu, allow);
            let mut writer = BitWriter::new();
            write_deblocking_filter_params(&mut writer, &params, false, 3, 0, true, None).unwrap();
            assert_eq!(writer.bit_len(), rd.consumed_bits());
            assert_eq!(
                parse_deblocking_filter_params(
                    &mut reader(&writer.into_bytes()),
                    false,
                    3,
                    0,
                    true,
                    None
                )
                .unwrap(),
                params
            );
        }
    }

    #[test]
    fn deblocking_allow_df_sub_pu_rejected_before_write() {
        let mut params = DeblockingFilterParams::new([false; 4], [false; 4], [0; 4]);
        params.allow_df_sub_pu = true;
        for (coded_lossless, gate) in [(false, false), (true, true)] {
            let mut writer = BitWriter::new();
            assert_eq!(
                write_deblocking_filter_params(
                    &mut writer,
                    &params,
                    coded_lossless,
                    3,
                    0,
                    gate,
                    None
                )
                .unwrap_err(),
                WriteError::NonCanonicalFrameHeader {
                    what: "allow_df_sub_pu"
                }
            );
            assert_eq!(writer.bit_len(), 0);
        }
    }

    #[test]
    fn deblocking_coded_lossless_ignores_oversized_df_par_bits() {
        for df_par_bits_minus_2 in [31u8, 255] {
            roundtrip_deblocking(Bits::default(), true, 1, df_par_bits_minus_2, None);
        }
    }

    #[test]
    fn cdef_and_gdf_round_trip_and_rejects() {
        let filter = base_filter();
        let mut b = Bits::default();
        b.bit(1); // cdef_frame_enable
        b.f(1, 2); // cdef_damping_minus_3 -> 4
        b.f(1, 3); // cdef_strengths_minus_1 -> 2
        b.bit(1); // cdef_on_skip_txfm
        b.bit(0);
        b.f(9, 4);
        b.f(3, 2);
        b.bit(1);
        b.f(2, 2);
        b.bit(1);
        b.f(1, 2);
        b.bit(0);
        b.f(5, 4);
        b.f(3, 2);
        let data = b.into_bytes();
        let cdef = parse_cdef_params(&mut reader(&data), false, 3, &filter).unwrap();
        let mut w = BitWriter::new();
        write_cdef_params(&mut w, &cdef, false, 3, &filter).unwrap();
        assert_eq!(
            parse_cdef_params(&mut reader(&w.into_bytes()), false, 3, &filter).unwrap(),
            cdef
        );

        let bad_cdef = CdefParams {
            cdef_frame_enable: true,
            cdef_damping: None,
            cdef_strengths: None,
            cdef_on_skip_txfm_frame_enable: None,
            strengths: CdefStrengthSets::empty(),
        };
        let mut w = BitWriter::new();
        assert!(write_cdef_params(&mut w, &bad_cdef, true, 3, &filter).is_err());
        assert_eq!(w.bit_len(), 0);

        let geom = GdfGeometry {
            sb_size: SuperblockSize::Block128x128,
            mi_cols: 32,
            mi_rows: 32,
            tile_cols: 1,
            tile_rows: 1,
            mi_col_starts: &[0],
            mi_row_starts: &[0],
        };
        let mut b = Bits::default();
        b.bit(1);
        b.f(0, 2);
        b.f(0, 2);
        let gdata = b.into_bytes();
        let gdf = parse_gdf_params(&mut reader(&gdata), false, &filter, geom).unwrap();
        let mut w = BitWriter::new();
        write_gdf_params(&mut w, &gdf, false, &filter, geom).unwrap();
        assert_eq!(
            parse_gdf_params(&mut reader(&w.into_bytes()), false, &filter, geom).unwrap(),
            gdf
        );

        let bad_gdf = GdfParams {
            gdf_frame_enable: true,
            gdf_per_block: None,
            gdf_pic_qc_idx: None,
            gdf_pic_scale_idx: None,
        };
        let mut w = BitWriter::new();
        assert!(write_gdf_params(&mut w, &bad_gdf, true, &filter, base_geometry()).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
