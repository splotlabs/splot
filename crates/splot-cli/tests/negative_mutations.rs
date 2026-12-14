// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed negative-mutator harness (CONF-AVM-INVALID-STREAMS).

use std::collections::BTreeSet;
use std::path::Path;

use splot_validate::Validator;

const MUTATIONS: &[(&str, usize, u8, u8, &str)] = &[
    (
        "byte 6: shrink IVF header_len",
        6,
        0x20,
        0x1F,
        "ivf/invalid-header-length",
    ),
    (
        "byte 59: inflate OBU #2 LEB128",
        59,
        0x50,
        0x7F,
        "bitstream/parse-error",
    ),
    (
        "byte 60: CLK tlayer=1",
        60,
        0x10,
        0x11,
        "obu-header/temporal-layer-zero-only-types",
    ),
    (
        "byte 47: SEQ tlayer=1",
        47,
        0x04,
        0x05,
        "obu-header/base-layer-only-types",
    ),
];

#[test]
fn negative_mutations_emit_expected_diagnostics() {
    let seed = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/conformance/vectors/valid/syn-key-intra-64x64.ivf"),
    )
    .expect("read seed");
    let validator = Validator::new(false);
    assert!(validator.validate_bytes(&seed).errors().next().is_none());
    let mut exercised = BTreeSet::new();
    for &(what, off, from, to, expect_id) in MUTATIONS {
        assert!(
            off < seed.len() && seed[off] == from,
            "seed drift at {off} ({what})"
        );
        let mut mutated = seed.clone();
        mutated[off] = to;
        let report = validator.validate_bytes(&mutated);
        let got: BTreeSet<&str> = report.errors().map(|d| d.rule_id.as_str()).collect();
        assert!(
            got.contains(expect_id),
            "{what}: expected {expect_id:?}, got {got:?}"
        );
        exercised.insert(expect_id);
    }
    let layers: BTreeSet<&str> = exercised
        .iter()
        .map(|id| id.split('/').next().unwrap_or(id))
        .collect();
    assert!(exercised.len() >= 3 && layers.len() >= 2);
}
