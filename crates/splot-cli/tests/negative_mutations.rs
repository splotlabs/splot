// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed negative-mutator harness (CONF-AVM-INVALID-STREAMS).

#![expect(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use splot_validate::Validator;

struct Mutation {
    offset: usize,
    from: u8,
    to: u8,
}

impl Mutation {
    fn apply(&self, seed: &[u8], what: &str) -> Vec<u8> {
        let mut bytes = seed.to_vec();
        let Self { offset, from, to } = *self;
        assert!(
            offset < bytes.len(),
            "mutation offset {offset} ({what}) is past the {}-byte seed; the seed layout changed",
            bytes.len()
        );
        assert_eq!(
            bytes[offset], from,
            "mutation offset {offset} ({what}) holds 0x{:02x}, expected 0x{from:02x}; the seed layout drifted",
            bytes[offset]
        );
        bytes[offset] = to;
        bytes
    }
}

struct MutationCase {
    seed: &'static str,
    what: &'static str,
    mutation: Mutation,
    expect_rule_id: &'static str,
}

const MUTATIONS: &[MutationCase] = &[
    MutationCase {
        seed: "vectors/valid/syn-key-intra-64x64.ivf",
        what: "byte 6: shrink IVF header_len below the 32-byte baseline (0x20=32 -> 0x1F=31)",
        mutation: Mutation {
            offset: 6,
            from: 0x20,
            to: 0x1F,
        },
        expect_rule_id: "ivf/invalid-header-length",
    },
    MutationCase {
        seed: "vectors/valid/syn-key-intra-64x64.ivf",
        what: "byte 59: inflate OBU #2 obu_size LEB128 (0x50=80 -> 0x7F=127) past end of input",
        mutation: Mutation {
            offset: 59,
            from: 0x50,
            to: 0x7F,
        },
        expect_rule_id: "bitstream/parse-error",
    },
    MutationCase {
        seed: "vectors/valid/syn-key-intra-64x64.ivf",
        what: "byte 60: set OBU_CLOSED_LOOP_KEY obu_tlayer_id to 1 (0x10 -> 0x11)",
        mutation: Mutation {
            offset: 60,
            from: 0x10,
            to: 0x11,
        },
        expect_rule_id: "obu-header/temporal-layer-zero-only-types",
    },
    MutationCase {
        seed: "vectors/valid/syn-key-intra-64x64.ivf",
        what: "byte 47: set OBU_SEQUENCE_HEADER obu_tlayer_id to 1 (0x04 -> 0x05)",
        mutation: Mutation {
            offset: 47,
            from: 0x04,
            to: 0x05,
        },
        expect_rule_id: "obu-header/base-layer-only-types",
    },
];

fn conformance_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance")
        .canonicalize()
        .expect("tests/conformance/ exists")
}

fn read_seed(rel_path: &str) -> Vec<u8> {
    let path = conformance_root().join(rel_path);
    let msg = format!("read committed seed {}", path.display());
    std::fs::read(&path).expect(&msg)
}

#[test]
fn negative_mutations_emit_expected_diagnostics() {
    assert!(
        !MUTATIONS.is_empty(),
        "the mutation table must not be empty"
    );
    let validator = Validator::new(false);
    let mut exercised: BTreeSet<&'static str> = BTreeSet::new();
    for case in MUTATIONS {
        let seed = read_seed(case.seed);
        let clean = validator.validate_bytes(&seed);
        let clean_errors: Vec<&str> = clean.errors().map(|d| d.rule_id.as_str()).collect();
        assert!(
            clean_errors.is_empty(),
            "seed {} must validate clean before mutation, but emitted error(s): {clean_errors:?}",
            case.seed
        );
        let mutated = case.mutation.apply(&seed, case.what);
        assert_ne!(
            mutated, seed,
            "mutation for {} ({}) did not change the bytes",
            case.seed, case.what
        );
        let report = validator.validate_bytes(&mutated);
        let got: BTreeSet<&str> = report.errors().map(|d| d.rule_id.as_str()).collect();
        assert!(
            got.contains(case.expect_rule_id),
            "mutated {} ({}) expected error rule id {:?} but the validator emitted: {got:?}",
            case.seed,
            case.what,
            case.expect_rule_id
        );
        exercised.insert(case.expect_rule_id);
    }
    assert!(
        exercised.len() >= 3,
        "the negative mutator must exercise >= 3 distinct diagnostics, got {exercised:?}"
    );
    let layers: BTreeSet<&str> = exercised
        .iter()
        .map(|id| id.split('/').next().unwrap_or(id))
        .collect();
    assert!(
        layers.len() >= 2,
        "the negative mutator must span >= 2 diagnostic layers, got {layers:?}"
    );
}
