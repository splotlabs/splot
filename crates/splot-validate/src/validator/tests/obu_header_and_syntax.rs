// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn obu_header_and_syntax_batch_1() {
    let r = validate(&[0x02, 0x00, 0x00]);
    assert!(!r.is_conformant());
    assert_err(&r, "obu-reserved/all-zero-payload");
    assert!(validate(&[0x02, 0x00, 0x40]).is_conformant());
    assert!(validate(&[0x02, 0x00, 0xC0]).is_conformant());
    assert!(only_lacks_coded_layer(&validate(&[0x02, 0x08, 0x80])));

    let mut b = Bits::default();
    tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(4) }
    check_cases(&[
        (
            vec![0x02, 0x08, 0x00],
            "trailing-bits/missing-one-bit",
            true,
        ),
        (
            annex_b_obu(0x04, &b.into_bytes()),
            "sequence-header/chroma-format-out-of-range",
            true,
        ),
        (vec![0x01, 0x04], "bitstream/parse-error", true),
        (
            vec![0x02, 0xA0, 0x3F],
            "obu-header/global-xlayer-requires-base-layers",
            true,
        ),
        (
            vec![0x02, 0x84, 0x1F],
            "obu-header/global-xlayer-allowed-types",
            true,
        ),
        (
            vec![0x02, 0x85, 0x00],
            "obu-header/base-layer-only-types",
            true,
        ),
        (
            vec![0x01, 0x11],
            "obu-header/temporal-layer-zero-only-types",
            true,
        ),
    ]);
    let r = validate(&[0x02, 0x68, 0x80]);
    assert!(r.is_conformant(), "{r}");
    assert_has(&r, "obu-header/reserved-obu-type");
}
