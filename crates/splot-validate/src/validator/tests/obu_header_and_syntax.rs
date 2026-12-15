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

    chk_cases! {
        "trailing-bits/missing-one-bit" => [&[0x02, 0x08, 0x00]] => true;
        "sequence-header/chroma-format-out-of-range" => [bits_obu!(0x04; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(4))] => true;
        "bitstream/parse-error" => [&[0x01, 0x04]] => true;
        "obu-header/global-xlayer-requires-base-layers" => [&[0x02, 0xA0, 0x3F]] => true;
        "obu-header/global-xlayer-allowed-types" => [&[0x02, 0x84, 0x1F]] => true;
        "obu-header/base-layer-only-types" => [&[0x02, 0x85, 0x00]] => true;
        "obu-header/temporal-layer-zero-only-types" => [&[0x01, 0x11]] => true;
    }
    let r = validate(&[0x02, 0x68, 0x80]);
    assert!(r.is_conformant(), "{r}");
    assert_has(&r, "obu-header/reserved-obu-type");
}
