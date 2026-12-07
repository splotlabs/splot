// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn metadata_short_payload(
    first: u8,
    metadata_type: u8,
    unit: &[u8],
) -> Vec<u8> {
    let mut payload = vec![first, metadata_type];
    payload.extend_from_slice(unit);
    payload.push(0x80);
    payload
}

pub(in crate::validator::tests) fn global_metadata_short_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), payload,)
    ]
}

pub(in crate::validator::tests) fn global_metadata_group_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), payload,)
    ]
}

#[test]
fn metadata_syntax_cases_1() {
    {
        let payload = [0x38, 0x04, 0x80];
        assert_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/short-layer-idc-out-of-range",
        );
    }
    {
        let payload = [0x00, 0x01];
        assert_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/unit-payload-underflow",
        );
    }
    {
        let payload = [0x00, 0xFF, 0x7F, 0x80];
        assert_err(
            &validate(&global_metadata_group_stream(&payload)),
            "metadata/group-unit-count-too-large",
        );
    }
    {
        let payload = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x80];
        assert_err(
            &validate(&global_metadata_group_stream(&payload)),
            "metadata/group-header-underflow",
        );
    }
    {
        let payload = [0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x01, 0x80];
        let report = validate(&global_metadata_group_stream(&payload));
        assert!(
            has_warning(&report, "metadata/group-reserved-bits-nonzero"),
            "report was: {report}"
        );
    }
    {
        let payload = [
            0x00, 0x00, 0x00, 0x0E, 0x00, 0x60, 0x00, 0x80, 0x00, 0x00, 0x00, 0x80,
        ];
        assert_err(
            &validate(&global_metadata_group_stream(&payload)),
            "metadata/group-xlayer-map-global-bit-set",
        );
    }
    {
        let payload = [0x00, 0x00, 0x00, 0x08, 0x00, 0x60, 0x00, 0x01, 0x80];
        let data = obus![
            temporal_delimiter_obu(),
            sequence_header_obu_for_xlayer(2, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(9, 0, 1, 2), &payload,)
        ];
        assert_err(
            &validate(&data),
            "metadata/group-mlayer-map-below-obu-mlayer",
        );
    }
    {
        let payload = [0x00, 0x00, 0x09, 0x01, 0x80];
        assert_err(
            &validate(&global_metadata_group_stream(&payload)),
            "metadata/temporal-point-info-not-short",
        );
    }
}
