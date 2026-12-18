// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::reader_at_zero;

use splot_core::headers::frame::{
    CdefStrengthSets, parse_cdef_params, parse_deblocking_filter_params, parse_gdf_params,
};
use splot_core::headers::sequence::{SequenceHeaderId, SuperblockSize};
use splot_core::hls::MfhId;

use crate::write::test_bits::Bits;
use crate::write::test_support::base_seq;

fn single_tile_geometry(mi_cols: u32, mi_rows: u32) -> GdfGeometry<'static> {
    GdfGeometry {
        sb_size: SuperblockSize::Block128x128,
        mi_cols,
        mi_rows,
        tile_cols: 1,
        tile_rows: 1,
        mi_col_starts: &[0],
        mi_row_starts: &[0],
    }
}
fn base_filter() -> SequenceHeader {
    let mut seq = base_seq();
    let f = seq.filter.as_mut().unwrap();
    f.enable_cdef = true;
    f.enable_gdf = true;
    f.cdef_on_skip_txfm = CdefOnSkipTxfm::Adaptive;
    seq
}
fn mfh_deblock(update: bool, apply: [bool; 4]) -> MultiFrameHeaderRecord {
    let mut m = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
    m.mfh_deblocking_filter_update = update;
    m.mfh_apply_deblocking_filter = apply;
    m
}
fn roundtrip_deblocking(
    bits: Bits,
    coded_lossless: bool,
    num_planes: u8,
    df_par_bits_minus_2: u8,
    mfh: Option<&MultiFrameHeaderRecord>,
) {
    let data = bits.into_bytes();
    let mut rd = reader_at_zero(&data);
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
            &mut reader_at_zero(&w.into_bytes()),
            coded_lossless,
            num_planes,
            df_par_bits_minus_2,
            false,
            mfh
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
    let mfh = mfh_deblock(true, [true, false, false, false]);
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
        write_deblocking_filter_params(&mut w, &bad_mfh, false, 3, 0, false, Some(&mfh)).is_err()
            && w.bit_len() == 0
    );
    let bad_lossless = DeblockingFilterParams::new([true, false, false, false], [false; 4], [0; 4]);
    let mut w = BitWriter::new();
    assert!(
        write_deblocking_filter_params(&mut w, &bad_lossless, true, 3, 0, false, None).is_err()
            && w.bit_len() == 0
    );
    for allow in [false, true] {
        let mut bits = Bits::default();
        bits.bit(u8::from(allow));
        bits.raw("10000");
        let data = bits.into_bytes();
        let mut rd = reader_at_zero(&data);
        let params = parse_deblocking_filter_params(&mut rd, false, 3, 0, true, None).unwrap();
        assert_eq!(params.allow_df_sub_pu, allow);
        let mut w = BitWriter::new();
        write_deblocking_filter_params(&mut w, &params, false, 3, 0, true, None).unwrap();
        assert_eq!(w.bit_len(), rd.consumed_bits());
        assert_eq!(
            parse_deblocking_filter_params(
                &mut reader_at_zero(&w.into_bytes()),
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
    let mut params = DeblockingFilterParams::new([false; 4], [false; 4], [0; 4]);
    params.allow_df_sub_pu = true;
    for (coded_lossless, gate) in [(false, false), (true, true)] {
        let mut w = BitWriter::new();
        assert_eq!(
            write_deblocking_filter_params(&mut w, &params, coded_lossless, 3, 0, gate, None)
                .unwrap_err(),
            WriteError::NonCanonicalFrameHeader {
                what: "allow_df_sub_pu"
            }
        );
        assert_eq!(w.bit_len(), 0);
    }
    for df_par_bits_minus_2 in [31u8, 255] {
        roundtrip_deblocking(Bits::default(), true, 1, df_par_bits_minus_2, None);
    }
}
#[test]
fn cdef_and_gdf_round_trip_and_rejects() {
    let seq = base_filter();
    let mut b = Bits::default();
    b.bit(1);
    b.f(1, 2);
    b.f(1, 3);
    b.bit(1);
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
    let cdef = parse_cdef_params(&mut reader_at_zero(&b.into_bytes()), false, &seq).unwrap();
    let mut w = BitWriter::new();
    write_cdef_params(&mut w, &cdef, false, &seq).unwrap();
    assert_eq!(
        parse_cdef_params(&mut reader_at_zero(&w.into_bytes()), false, &seq).unwrap(),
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
    assert!(write_cdef_params(&mut w, &bad_cdef, true, &seq).is_err() && w.bit_len() == 0);
    let geom = single_tile_geometry(32, 32);
    let mut b = Bits::default();
    b.bit(1);
    b.f(0, 2);
    b.f(0, 2);
    let gdf = parse_gdf_params(&mut reader_at_zero(&b.into_bytes()), false, &seq, geom).unwrap();
    let mut w = BitWriter::new();
    write_gdf_params(&mut w, &gdf, false, &seq, geom).unwrap();
    assert_eq!(
        parse_gdf_params(&mut reader_at_zero(&w.into_bytes()), false, &seq, geom).unwrap(),
        gdf
    );
    let bad_gdf = GdfParams {
        gdf_frame_enable: true,
        gdf_per_block: None,
        gdf_pic_qc_idx: None,
        gdf_pic_scale_idx: None,
    };
    let mut w = BitWriter::new();
    assert!(
        write_gdf_params(&mut w, &bad_gdf, true, &seq, single_tile_geometry(256, 256)).is_err()
            && w.bit_len() == 0
    );
}
