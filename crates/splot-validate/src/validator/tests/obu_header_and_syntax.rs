// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn obu_header_and_syntax_batch_1() {
    {
        {
            let report = validate(&[0x02, 0x00, 0x00]);
            assert!(!report.is_conformant());
            assert_err(&report, "obu-reserved/all-zero-payload");
        }
        {
            let report = validate(&[0x02, 0x00, 0x40]);
            assert!(report.is_conformant());
        }
        {
            let report = validate(&[0x02, 0x00, 0xC0]);
            assert!(report.is_conformant(), "report was: {report}");
        }
        {
            let valid = validate(&[0x02, 0x08, 0x80]);
            assert!(only_lacks_coded_layer(&valid), "report was: {valid}");
            assert_err(
                &validate(&[0x02, 0x08, 0x00]),
                "trailing-bits/missing-one-bit",
            );
        }
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5) }
        crate::validator::tests::fixtures::tbits! { bits; uvlc(4) }
        let data = annex_b_obu(0x04, &bits.into_bytes());
        assert_err(
            &validate(&data),
            "sequence-header/chroma-format-out-of-range",
        );
    }
    {
        assert_err(&validate(&[0x01, 0x04]), "bitstream/parse-error");
        assert_err(
            &validate(&[0x02, 0xA0, 0x3F]),
            "obu-header/global-xlayer-requires-base-layers",
        );
        assert_err(
            &validate(&[0x02, 0x84, 0x1F]),
            "obu-header/global-xlayer-allowed-types",
        );
        assert_err(
            &validate(&[0x02, 0x85, 0x00]),
            "obu-header/base-layer-only-types",
        );
        assert_err(
            &validate(&[0x01, 0x11]),
            "obu-header/temporal-layer-zero-only-types",
        );
        {
            let report = validate(&[0x02, 0x68, 0x80]);
            assert!(report.is_conformant(), "report was: {report}");
            assert_has(&report, "obu-header/reserved-obu-type");
        }
    }
}
