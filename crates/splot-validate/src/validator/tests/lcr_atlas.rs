// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn extensible_obu_tail(bits: &mut Bits) {
    bits.raw("01");
}
pub(crate) fn global_lcr_obu(id: u32, xmap: u32, atlas: Option<u32>) -> Vec<u8> {
    bits_obu!(ext 16, 0, 0, 31; f(id, 3), f(xmap, 31), zeros(4), bit(u8::from(atlas.is_some())), zeros(9), f(atlas.unwrap_or(0), 3), f(0, 5))
}
fn global_lcr_flag_obu(dependent: u8, reserved: u32) -> Vec<u8> {
    bits_obu!(ext 16, 0, 0, 31; f(1, 3), f(0b1, 31), zeros(3), bit(dependent), zeros(13), f(reserved, 5))
}
pub(crate) fn local_lcr_obu(x: u8, gid: u32, lid: u32, atlas: Option<u32>) -> Vec<u8> {
    bits_obu!(ext 16, 0, 0, x; f(gid, 3), f(lid, 3), bit(0), bit(u8::from(atlas.is_some())), f(atlas.unwrap_or(0), 3), zeros(9), align())
}
pub(crate) fn atlas_obu(x: u8, seg_id: u32) -> Vec<u8> {
    bits_obu!(ext 17, 0, 0, x; f(seg_id, 3), uvlc(2), uvlc(0), uvlc(0), bit(0))
}
pub(crate) fn atlas_obu_bad_mode(x: u8) -> Vec<u8> {
    bits_obu!(ext 17, 0, 0, x; f(0, 3), uvlc(5))
}
pub(crate) fn atlas_multistream_obu(x: u8) -> Vec<u8> {
    bits_obu!(ext 17, 0, 0, x; f(0, 3), uvlc(3), uvlc(0), uvlc(0), uvlc(0), zeros(6), uvlc(0), uvlc(0), uvlc(0), uvlc(0), bit(0))
}
fn push_dup_streams(b: &mut Bits) {
    for _ in 0..2 {
        tbits! { b; f(5, 5), uvlc(0), uvlc(0), uvlc(0), uvlc(0) }
    }
    b.bit(0);
    extensible_obu_tail(b);
}
pub(crate) fn atlas_basic_duplicate_stream_obu(x: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(1), bit(1), uvlc(0), uvlc(0), uvlc(1) }
    push_dup_streams(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, x), &b.into_bytes())
}
pub(crate) fn atlas_multistream_duplicate_stream_obu() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), uvlc(3), uvlc(0), uvlc(0), uvlc(1), bit(0) }
    push_dup_streams(&mut b);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, 31), &b.into_bytes())
}
pub(crate) fn sequence_header_obu_with_lcr(x: u8, lcr: u32) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(1, 0, 0, x),
        &sequence_header_payload_with_lcr(0, lcr, 0, 0),
    )
}

#[test]
fn lcr_atlas_cases_1() {
    let seq35 = sequence_header_obu_with_lcr(3, 5);
    let (missing_x, local_bad_g, local_bad_a) = (
        obus![td(), global_lcr_obu(5, 0b1, None), &seq35],
        obus![td(), local_lcr_obu(3, 2, 1, None)],
        obus![td(), local_lcr_obu(3, 0, 1, Some(4))],
    );
    chk_cases! {
        "hls/unavailable-layer-configuration-record" => [td(), &seq35] => true, [td(), local_lcr_obu(3, 0, 5, None), &seq35] => false;
        "lcr/global-xlayer-map-missing-xlayer" => [&missing_x] => true;
        "lcr/global-lcr-unavailable" => [&local_bad_g] => true;
        "atlas/local-atlas-unavailable" => [&local_bad_a] => true, [td(), atlas_obu(31, 4), local_lcr_obu(3, 0, 1, Some(4))] => true, [td(), atlas_obu(3, 4), td(), local_lcr_obu(3, 0, 1, Some(4))] => false;
        "atlas/segment-mode-out-of-range" => [td(), atlas_obu_bad_mode(31)] => true;
        "lcr/global-id-out-of-range" => [td(), global_lcr_obu(0, 0b1, None)] => true;
        "lcr/xlayer-map-empty" => [td(), global_lcr_obu(1, 0, None)] => true;
        "lcr/local-id-zero" => [td(), local_lcr_obu(3, 0, 0, None)] => true;
    }
    chk!(noerrs &["hls/unavailable-layer-configuration-record", "lcr/global-xlayer-map-missing-xlayer"]; td(), global_lcr_obu(5, 0b1000, None), &seq35);
    let ext = ext_hls_empty();
    for (data, id) in [
        (&local_bad_g, "lcr/global-lcr-unavailable"),
        (&local_bad_a, "atlas/local-atlas-unavailable"),
        (&missing_x, "lcr/global-xlayer-map-missing-xlayer"),
    ] {
        assert_no_err(&validate_opts(data, &ext), id);
    }
    chk!(warn "lcr/reserved-bits-nonzero"; td(), global_lcr_flag_obu(0, 0b1_0001));
    chk!(warn "lcr/dependent-xlayers-flag-nonzero"; td(), global_lcr_flag_obu(1, 0));
}

#[test]
fn lcr_atlas_batch_1() {
    use super::lcr_msdo_cmvs::{AggInfo, global_lcr_obu_agreement};
    let mk = |config_idc, aggregate_level_idx, max_interop| {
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
    chk_cases! {
        "lcr/config-idc-reserved" => [mk(3, 0, 0)] => true;
        "lcr/aggregate-level-idx-reserved" => [mk(0, 22, 0)] => true;
        "lcr/max-interop-reserved" => [mk(0, 0, 3)] => true;
        "atlas/multistream-requires-global-xlayer" => [td(), atlas_multistream_obu(3)] => true, [td(), atlas_multistream_obu(31)] => false;
        "atlas/duplicate-input-stream-id" => [td(), atlas_basic_duplicate_stream_obu(3)] => true, [td(), atlas_multistream_duplicate_stream_obu()] => true;
    }
    chk!(noerrs &["lcr/config-idc-reserved", "lcr/aggregate-level-idx-reserved", "lcr/max-interop-reserved"]; mk(2, 31, 15));
}

pub(crate) fn finish_extensible(mut bits: Bits) -> Vec<u8> {
    tbits! { bits; raw("01"), align() }
    bits.into_bytes()
}
pub(crate) fn finish_non_extensible(mut bits: Bits) -> Vec<u8> {
    tbits! { bits; bit(1), align() }
    bits.into_bytes()
}
pub(crate) fn append_minimal_global_payload(bits: &mut Bits) {
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(0b1, 31), align() }
    bits.f((body.bits.len() / 8) as u32, 8);
    bits.bits.extend_from_slice(&body.bits);
}
pub(crate) fn global_ops_obu(reset: bool, ops_id: u32, ops_cnt: u32) -> Vec<u8> {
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
pub(crate) fn global_ops_idc_obu(idc: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(5), f(1, 3), zeros(14), f(idc, 2) }
    append_minimal_global_payload(&mut b);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}
pub(crate) fn global_ops_inherited_obu(ops_id: u32, emb_ops: u32, emb_op: u32) -> Vec<u8> {
    let (mut b, mut body) = (Bits::default(), Bits::default());
    tbits! { b; bit(0), f(ops_id, 4), f(1, 3), zeros(14), f(2, 2) }
    tbits! { body; zeros(2), f(0b11, 31), bit(1), zeros(9), f(emb_ops, 4), f(emb_op, 3), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}
/// Operating point 1 inherits extended layer 0 from the operating point `emb_op` of the same set.
pub(crate) fn global_ops_two_points_obu(emb_op: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(0), f(0, 4), f(2, 3), zeros(14), f(2, 2) }
    for inherits in [false, true] {
        let mut body = Bits::default();
        tbits! { body; zeros(2), f(1, 31) }
        if inherits {
            tbits! { body; zeros(5), f(emb_op, 3), align() }
        } else {
            tbits! { body; bit(1), zeros(8), align() }
        }
        b.f((body.bits.len() / 8) as u32, 8);
        b.bits.extend_from_slice(&body.bits);
    }
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(b))
}
pub(crate) fn local_ops_obu(
    x: u8,
    reset: bool,
    ops_id: u32,
    ops_cnt: u32,
    rsv2: u32,
    ptl: bool,
    delta: i32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(u8::from(reset)), f(ops_id, 4), f(ops_cnt, 3) }
    if ops_cnt > 0 {
        tbits! { b; zeros(12), bit(u8::from(ptl)), bit(0), f(rsv2, 2) }
        for idx in 0..ops_cnt {
            let mut body = Bits::default();
            if ptl {
                tbits! { body; zeros(14), f(0b11, 2) }
            }
            tbits! { body; zeros(10), align() }
            let bytes = (body.bits.len() / 8) as i64;
            b.f(
                if idx == 0 {
                    (bytes + i64::from(delta)).max(0) as u32
                } else {
                    bytes as u32
                },
                8,
            );
            b.bits.extend_from_slice(&body.bits);
        }
    }
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, x), &finish_extensible(b))
}
pub(crate) fn brt_dependent_obu(x: u8, br_ops_id: u32, br_ops_cnt: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(1), f(br_ops_id, 4), f(br_ops_cnt, 3), zeros(br_ops_cnt as usize) }
    annex_b_obu_with_header(&layer_obu_header(15, 0, 0, x), &finish_non_extensible(b))
}
pub(crate) fn brt_extended_layer_obu(x: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(0), rg(0, 4) }
    annex_b_obu_with_header(&layer_obu_header(15, 0, 0, x), &finish_non_extensible(b))
}
pub(crate) fn local_ops_obu_with_delays(
    x: u8,
    reset: bool,
    ops_id: u32,
    dec: u32,
    enc: u32,
) -> Vec<u8> {
    let (mut b, mut body) = (Bits::default(), Bits::default());
    tbits! { b; bit(u8::from(reset)), f(ops_id, 4), f(1, 3), zeros(16) }
    tbits! { body; bit(1), uvlc(dec), uvlc(enc), zeros(10), align() }
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, x), &finish_extensible(b))
}
pub(crate) fn clk_frame_for_xlayer(x: u8, seq: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, x, seq)
}
pub(crate) fn decoder_model_warning_count(r: &ValidationReport, rule: &str) -> usize {
    r.warnings().filter(|d| d.rule_id == rule).count()
}
