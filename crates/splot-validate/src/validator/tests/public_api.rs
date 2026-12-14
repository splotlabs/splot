// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn coded_layer_errors(r: &ValidationReport) -> Vec<Option<u64>> {
    r.errors()
        .filter(|d| d.rule_id == "obu-order/temporal-unit-without-coded-layer")
        .map(|d| d.byte_offset.map(splot_core::span::ByteOffset::get))
        .collect()
}

#[test]
fn public_api_batch_1() {
    let r = validate(&[0x01, 0x08]);
    assert_eq!(coded_layer_errors(&r), [Some(1)]);
    assert_eq!(r.errors().count(), 1);
    assert_eq!(
        coded_layer_errors(&validate(&ivf_stream(&[&[0x01, 0x08]]))),
        [Some(45)]
    );

    let ho = obus![td(), annex_b_obu(0x04, &sequence_header_payload(0, 1))];
    assert_eq!(coded_layer_errors(&validate(&ho)), []);
    let mid = ho.len() as u64;
    let mut data = obus![&ho, global_padding_stream(&[0x80]), &ho];
    let trail = data.len() as u64;
    data.extend(td());
    assert_eq!(
        coded_layer_errors(&validate(&data)),
        [Some(mid + 1), Some(trail + 1)]
    );

    let trunc = obus![
        ivf_stream(&[&[0x01, 0x08]]),
        &5u32.to_le_bytes(),
        &1u64.to_le_bytes(),
        &[0x01, 0x08]
    ];
    let r = validate(&trunc);
    assert!(!r.is_conformant());
    assert_eq!(
        r.errors()
            .find(|d| d.rule_id == "ivf/truncated-frame-payload")
            .map(|d| d.byte_offset),
        Some(Some(splot_core::span::ByteOffset::new(trunc.len() as u64)))
    );

    let partial = obus![
        ivf_stream(&[&[0x01, 0x08]]),
        &1148u32.to_le_bytes(),
        &6480u64.to_le_bytes()[..6]
    ];
    let r = validate(&partial);
    assert!(only_lacks_coded_layer(&r), "{r}");
    assert_eq!(
        r.warnings()
            .find(|d| d.rule_id == "ivf/trailing-partial-frame-header")
            .map(|d| d.byte_offset),
        Some(Some(
            splot_core::span::ByteOffset::new(partial.len() as u64)
        ))
    );
}

#[test]
fn public_api_cases_1() {
    let r = validate(&ivf_stream(&[&[0x05, 0x08]]));
    assert!(!r.is_conformant());
    assert_eq!(
        r.errors()
            .find(|d| d.rule_id == "bitstream/parse-error")
            .map(|d| d.byte_offset),
        Some(Some(splot_core::span::ByteOffset::new(45)))
    );

    let r = validate(&[0x02, 0x88, 0x05]);
    assert!(!r.is_conformant() && r.to_string().contains("ERROR"));
    assert_err(&r, "obu-header/global-xlayer-required");

    let r = validate(&[0x00]);
    assert!(
        !r.is_conformant() && r.errors().count() == 1 && r.diagnostics[0].byte_offset.is_some()
    );

    let r = validate(&[0x02, 0x88, 0x05, 0x05, 0x08]);
    assert!(!r.is_conformant());
    assert_err(&r, "obu-header/global-xlayer-required");
    assert_err(&r, "bitstream/parse-error");
}
