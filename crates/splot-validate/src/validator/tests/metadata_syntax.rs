// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn metadata_short_payload(
    first: u8,
    metadata_type: u8,
    unit: &[u8],
) -> Vec<u8> {
    let mut p = vec![first, metadata_type];
    p.extend_from_slice(unit);
    p.push(0x80);
    p
}

pub(in crate::validator::tests) fn global_metadata_short_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload)
    ]
}

pub(in crate::validator::tests) fn global_metadata_group_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), payload)
    ]
}

#[test]
fn metadata_syntax_cases_1() {
    check_cases(&[
        (
            global_metadata_short_stream(&[0x38, 0x04, 0x80]),
            "metadata/short-layer-idc-out-of-range",
            true,
        ),
        (
            global_metadata_short_stream(&[0x00, 0x01]),
            "metadata/unit-payload-underflow",
            true,
        ),
        (
            global_metadata_group_stream(&[0x00, 0xFF, 0x7F, 0x80]),
            "metadata/group-unit-count-too-large",
            true,
        ),
        (
            global_metadata_group_stream(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x80]),
            "metadata/group-header-underflow",
            true,
        ),
        (
            global_metadata_group_stream(&[
                0x00, 0x00, 0x00, 0x0E, 0x00, 0x60, 0x00, 0x80, 0x00, 0x00, 0x00, 0x80,
            ]),
            "metadata/group-xlayer-map-global-bit-set",
            true,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(2, 1, 1),
                annex_b_obu_with_header(
                    &layer_obu_header(9, 0, 1, 2),
                    &[0x00, 0x00, 0x00, 0x08, 0x00, 0x60, 0x00, 0x01, 0x80]
                )
            ],
            "metadata/group-mlayer-map-below-obu-mlayer",
            true,
        ),
        (
            global_metadata_group_stream(&[0x00, 0x00, 0x09, 0x01, 0x80]),
            "metadata/temporal-point-info-not-short",
            true,
        ),
    ]);
    assert_warn(
        &validate(&global_metadata_group_stream(&[
            0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x01, 0x80,
        ])),
        "metadata/group-reserved-bits-nonzero",
    );
}
