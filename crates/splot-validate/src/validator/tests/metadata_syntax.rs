// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn metadata_short_payload(first: u8, ty: u8, unit: &[u8]) -> Vec<u8> {
    let mut p = vec![first, ty];
    p.extend_from_slice(unit);
    p.push(0x80);
    p
}
pub(crate) fn global_metadata_short_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload)
    ]
}
pub(crate) fn global_metadata_group_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), payload)
    ]
}

#[test]
fn metadata_syntax_cases_1() {
    chk_cases! {
        "metadata/short-layer-idc-out-of-range" => [global_metadata_short_stream(&[0x38, 0x04, 0x80])] => true;
        "metadata/unit-payload-underflow" => [global_metadata_short_stream(&[0x00, 0x01])] => true;
        "metadata/group-unit-count-too-large" => [global_metadata_group_stream(&[0x00, 0xFF, 0x7F, 0x80])] => true;
        "metadata/group-header-underflow" => [global_metadata_group_stream(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x80])] => true;
        "metadata/group-xlayer-map-global-bit-set" => [global_metadata_group_stream(&[0x00, 0x00, 0x00, 0x0E, 0x00, 0x60, 0x00, 0x80, 0x00, 0x00, 0x00, 0x80])] => true;
        "metadata/group-mlayer-map-below-obu-mlayer" => [td(), sequence_header_obu_for_xlayer(2, 1, 1), annex_b_obu_with_header(&layer_obu_header(9, 0, 1, 2), &[0x00, 0x00, 0x00, 0x08, 0x00, 0x60, 0x00, 0x01, 0x80])] => true;
        "metadata/temporal-point-info-not-short" => [global_metadata_group_stream(&[0x00, 0x00, 0x09, 0x01, 0x80])] => true;
    }
    assert_warn(
        &validate(&global_metadata_group_stream(&[
            0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x01, 0x80,
        ])),
        "metadata/group-reserved-bits-nonzero",
    );
}
