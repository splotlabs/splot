// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Round-trip agreement (`ENC-BITSTREAM-WRITER`): re-emitting canonical fixtures is byte-exact.

#![expect(clippy::expect_used, clippy::panic, reason = "fails the test")]

use std::path::{Path, PathBuf};

use splot_core::annexb::parse_annex_b_obus;
use splot_core::obu::PayloadStatus;
use splot_encode::write::{
    BitWriter, RoundtripOutcome, recover_roundtrip_passthrough, roundtrip_obu, write_complete_obu,
};

const CONFORMANT_WRITABLE_FIXTURES: &[&str] =
    &["padding.av2", "metadata-short.av2", "metadata-group.av2"];

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .canonicalize()
        .expect("tests/fixtures/ exists")
}

fn rewrite_annexb(bytes: &[u8]) -> Vec<u8> {
    let obus = parse_annex_b_obus(bytes).expect("fixture parses as Annex B");
    let mut out = BitWriter::new();
    for env in &obus {
        let parsed = match env.payload_status().expect("payload parses") {
            PayloadStatus::Parsed(parsed) => parsed,
            other => panic!("fixture holds a non-writable OBU payload: {other:?}"),
        };
        assert_eq!(
            roundtrip_obu(&env.header, env.payload, &parsed),
            RoundtripOutcome::RoundTripped,
            "an OBU did not round-trip through the writer"
        );
        let passthrough =
            recover_roundtrip_passthrough(env.payload, &parsed).expect("recover passthrough");
        let mut complete = BitWriter::new();
        write_complete_obu(&mut complete, &env.header, &parsed, &passthrough)
            .expect("write complete OBU");
        let complete = complete.into_bytes();
        let total = u32::try_from(complete.len()).expect("OBU size fits u32");
        out.write_leb128(total).expect("write size prefix");
        out.write_le(&complete).expect("write OBU bytes");
    }
    out.into_bytes()
}

#[test]
fn writer_reemission_of_conformant_fixtures_stays_byte_exact() {
    let root = fixtures_root();
    for name in CONFORMANT_WRITABLE_FIXTURES {
        let original =
            std::fs::read(root.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"));
        let rewritten = rewrite_annexb(&original);
        assert_eq!(
            rewritten, original,
            "writer re-emission of {name} is not byte-exact to the canonical fixture"
        );
        assert!(parse_annex_b_obus(&rewritten).is_ok());
    }
}
