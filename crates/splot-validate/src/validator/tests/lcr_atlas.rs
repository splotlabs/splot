// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn extensible_obu_tail(bits: &mut Bits) {
    bits.raw("01");
}

pub(in crate::validator::tests) fn global_lcr_obu(
    global_id: u32,
    xlayer_map: u32,
    atlas_id: Option<u32>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(global_id, 3), f(xlayer_map, 31), zeros(4), bit(u8::from(atlas_id.is_some())),
    zeros(9), f(atlas_id.unwrap_or(0), 3), f(0, 5) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_nonzero_reserved() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1, 3), f(0b1, 31), zeros(17), f(0b1_0001, 5) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn local_lcr_obu(
    xlayer: u8,
    global_id: u32,
    local_id: u32,
    local_atlas_id: Option<u32>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(global_id, 3), f(local_id, 3), bit(0), bit(u8::from(local_atlas_id.is_some())),
    f(local_atlas_id.unwrap_or(0), 3), zeros(9), align() }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn atlas_obu(xlayer: u8, atlas_segment_id: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(atlas_segment_id, 3), uvlc(2), uvlc(0), uvlc(0), bit(0) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn atlas_obu_bad_mode(xlayer: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(5) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn atlas_multistream_obu(xlayer: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(3), uvlc(0), uvlc(0), uvlc(0), zeros(6), uvlc(0), uvlc(0), uvlc(0), uvlc(0), bit(0) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &b.into_bytes())
}

fn push_dup_streams(b: &mut Bits) {
    for _ in 0..2 {
        tbits! { b; f(5, 5), uvlc(0), uvlc(0), uvlc(0), uvlc(0) }
    }
    b.bit(0);
    extensible_obu_tail(b);
}

pub(in crate::validator::tests) fn atlas_basic_duplicate_stream_obu(xlayer: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(1), bit(1), uvlc(0), uvlc(0), uvlc(1) }
    push_dup_streams(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn atlas_multistream_duplicate_stream_obu() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(3), uvlc(0), uvlc(0), uvlc(1), bit(0) }
    push_dup_streams(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_dependent_flag() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1, 3), f(0b1, 31), zeros(3), bit(1), zeros(18) }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn sequence_header_obu_with_lcr(
    xlayer: u8,
    seq_lcr_id: u32,
) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(1, 0, 0, xlayer),
        &sequence_header_payload_with_lcr(0, seq_lcr_id, 0, 0),
    )
}

#[test]
fn lcr_atlas_cases_1() {
    let ext = ext_hls_empty();
    let seq35 = sequence_header_obu_with_lcr(3, 5);
    let missing_x = obus![td(), global_lcr_obu(5, 0b1, None), &seq35];
    let local_bad_g = obus![td(), local_lcr_obu(3, 2, 1, None)];
    let local_bad_a = obus![td(), local_lcr_obu(3, 0, 1, Some(4))];
    check_cases(&[
        (
            obus![td(), &seq35],
            "hls/unavailable-layer-configuration-record",
            true,
        ),
        (
            obus![td(), local_lcr_obu(3, 0, 5, None), &seq35],
            "hls/unavailable-layer-configuration-record",
            false,
        ),
        (
            missing_x.clone(),
            "lcr/global-xlayer-map-missing-xlayer",
            true,
        ),
        (local_bad_g.clone(), "lcr/global-lcr-unavailable", true),
        (local_bad_a.clone(), "atlas/local-atlas-unavailable", true),
        (
            obus![td(), atlas_obu(31, 4), local_lcr_obu(3, 0, 1, Some(4))],
            "atlas/local-atlas-unavailable",
            true,
        ),
        (
            obus![td(), atlas_obu(3, 4), td(), local_lcr_obu(3, 0, 1, Some(4))],
            "atlas/local-atlas-unavailable",
            false,
        ),
        (
            obus![td(), atlas_obu_bad_mode(31)],
            "atlas/segment-mode-out-of-range",
            true,
        ),
        (
            obus![td(), global_lcr_obu(0, 0b1, None)],
            "lcr/global-id-out-of-range",
            true,
        ),
        (
            obus![td(), global_lcr_obu(1, 0, None)],
            "lcr/xlayer-map-empty",
            true,
        ),
        (
            obus![td(), local_lcr_obu(3, 0, 0, None)],
            "lcr/local-id-zero",
            true,
        ),
    ]);
    assert_no_errs(
        &validate(&obus![td(), global_lcr_obu(5, 0b1000, None), &seq35]),
        &[
            "hls/unavailable-layer-configuration-record",
            "lcr/global-xlayer-map-missing-xlayer",
        ],
    );
    for (data, id) in [
        (&local_bad_g, "lcr/global-lcr-unavailable"),
        (&local_bad_a, "atlas/local-atlas-unavailable"),
        (&missing_x, "lcr/global-xlayer-map-missing-xlayer"),
    ] {
        assert_no_err(&validate_opts(data, &ext), id);
    }
    assert_warn(
        &validate(&obus![td(), global_lcr_obu_with_nonzero_reserved()]),
        "lcr/reserved-bits-nonzero",
    );
    assert_warn(
        &validate(&obus![td(), global_lcr_obu_with_dependent_flag()]),
        "lcr/dependent-xlayers-flag-nonzero",
    );
}

#[test]
fn lcr_atlas_batch_1() {
    use super::lcr_msdo_cmvs::{AggInfo, global_lcr_obu_agreement};
    let mk_agg = |config_idc, aggregate_level_idx, max_interop| {
        obus![
            td(),
            global_lcr_obu_agreement(
                1,
                0b1,
                Some(AggInfo {
                    config_idc,
                    aggregate_level_idx,
                    max_tier_flag: 0,
                    max_interop
                }),
                None,
                false
            )
        ]
    };
    check_cases(&[
        (mk_agg(3, 0, 0), "lcr/config-idc-reserved", true),
        (mk_agg(0, 22, 0), "lcr/aggregate-level-idx-reserved", true),
        (mk_agg(0, 0, 3), "lcr/max-interop-reserved", true),
        (
            obus![td(), atlas_multistream_obu(3)],
            "atlas/multistream-requires-global-xlayer",
            true,
        ),
        (
            obus![td(), atlas_multistream_obu(31)],
            "atlas/multistream-requires-global-xlayer",
            false,
        ),
        (
            obus![td(), atlas_basic_duplicate_stream_obu(3)],
            "atlas/duplicate-input-stream-id",
            true,
        ),
        (
            obus![td(), atlas_multistream_duplicate_stream_obu()],
            "atlas/duplicate-input-stream-id",
            true,
        ),
    ]);
    assert_no_errs(
        &validate(&mk_agg(2, 31, 15)),
        &[
            "lcr/config-idc-reserved",
            "lcr/aggregate-level-idx-reserved",
            "lcr/max-interop-reserved",
        ],
    );
}

pub(in crate::validator::tests) fn finish_extensible(mut bits: Bits) -> Vec<u8> {
    tbits! { bits; raw("01"), align() }
    bits.into_bytes()
}

pub(in crate::validator::tests) fn finish_non_extensible(mut bits: Bits) -> Vec<u8> {
    tbits! { bits; bit(1), align() }
    bits.into_bytes()
}

pub(in crate::validator::tests) fn append_minimal_global_payload(bits: &mut Bits) {
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(0b1, 31), align() }
    bits.f((body.bits.len() / 8) as u32, 8);
    bits.bits.extend_from_slice(&body.bits);
}

pub(in crate::validator::tests) fn global_ops_obu(
    reset: bool,
    ops_id: u32,
    ops_cnt: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(u8::from(reset)), f(ops_id, 4), f(ops_cnt, 3) }
    if ops_cnt > 0 {
        b.zeros(16);
        for _ in 0..ops_cnt {
            append_minimal_global_payload(&mut b);
        }
    }
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}

pub(in crate::validator::tests) fn global_ops_idc_obu(idc: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(5), f(1, 3), zeros(14), f(idc, 2) }
    append_minimal_global_payload(&mut b);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}

pub(in crate::validator::tests) fn global_ops_inherited_obu(
    ops_id: u32,
    embedded_ops_id: u32,
    embedded_op_index: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(0), f(ops_id, 4), f(1, 3), zeros(14), f(2, 2) }
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(0b11, 31), bit(1), zeros(9), f(embedded_ops_id, 4), f(embedded_op_index, 3), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}

pub(in crate::validator::tests) fn local_ops_obu(
    xlayer: u8,
    reset: bool,
    ops_id: u32,
    ops_cnt: u32,
    reserved_2bits: u32,
    ptl_present: bool,
    size_delta: i32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(u8::from(reset)), f(ops_id, 4), f(ops_cnt, 3) }
    if ops_cnt > 0 {
        tbits! { b; zeros(12), bit(u8::from(ptl_present)), bit(0), f(reserved_2bits, 2) }
        for index in 0..ops_cnt {
            let mut body = Bits::default();
            if ptl_present {
                tbits! { body; zeros(14), f(0b11, 2) }
            }
            tbits! { body; zeros(10), align() }
            let bytes = (body.bits.len() / 8) as i64;
            let decl = if index == 0 {
                (bytes + i64::from(size_delta)).max(0) as u32
            } else {
                bytes as u32
            };
            b.f(decl, 8);
            b.bits.extend_from_slice(&body.bits);
        }
    }
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, xlayer), &finish_extensible(b))
}

pub(in crate::validator::tests) fn brt_dependent_obu(
    xlayer: u8,
    br_ops_id: u32,
    br_ops_cnt: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(1), f(br_ops_id, 4), f(br_ops_cnt, 3) }
    for _ in 0..br_ops_cnt {
        b.bit(0);
    }
    annex_b_obu_with_header(
        &layer_obu_header(15, 0, 0, xlayer),
        &finish_non_extensible(b),
    )
}

pub(in crate::validator::tests) fn brt_extended_layer_obu(xlayer: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(0), rg(0, 4) }
    annex_b_obu_with_header(
        &layer_obu_header(15, 0, 0, xlayer),
        &finish_non_extensible(b),
    )
}

pub(in crate::validator::tests) fn local_ops_obu_with_delays(
    xlayer: u8,
    reset: bool,
    ops_id: u32,
    decoder_delay: u32,
    encoder_delay: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(u8::from(reset)), f(ops_id, 4), f(1, 3), zeros(16) }
    let mut body = Bits::default();
    tbits! { body; bit(1), uvlc(decoder_delay), uvlc(encoder_delay), zeros(10), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, xlayer), &finish_extensible(b))
}

pub(in crate::validator::tests) fn clk_frame_for_xlayer(xlayer: u8, seq_header_id: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, xlayer, seq_header_id)
}

pub(in crate::validator::tests) fn decoder_model_warning_count(
    r: &ValidationReport,
    rule: &str,
) -> usize {
    r.warnings().filter(|d| d.rule_id == rule).count()
}
