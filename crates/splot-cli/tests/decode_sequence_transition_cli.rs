// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end sequence-transition decode tests.

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, check_json_subset as chk, splot};

const FIRST: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");
const COMPAT_SECOND: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-q80.ivf");
const CROP_SECOND: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-crop-intra-64x64-q80.ivf");
const CROP_TRANSITION: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-2seq-crop-intra-64x64.obu");

fn repeated_sequence_ivf(second: &[u8]) -> Vec<u8> {
    let mut b = FIRST[..32].to_vec();
    b[24..28].copy_from_slice(&2u32.to_le_bytes());
    b.extend_from_slice(&FIRST[32..]);
    let off = b.len();
    b.extend_from_slice(&second[32..]);
    b[off + 4..off + 12].copy_from_slice(&1u64.to_le_bytes());
    b
}

#[test]
fn sequence_transitions_raw_and_y4m_cli() {
    let (inp, out) = (Tmp::input("obu", CROP_TRANSITION), Tmp::out("raw"));
    let r = splot(&["decode", "--output-format", "raw", inp.s(), "-o", out.s()]);
    assert!(r.status.code() == Some(0) && r.stdout.is_empty() && r.stderr.is_empty());
    assert_eq!(out.read().len(), 11_544);

    let (inp, out) = (
        Tmp::input("ivf", &repeated_sequence_ivf(COMPAT_SECOND)),
        Tmp::out("y4m"),
    );
    let r = splot(&["decode", inp.s(), "-o", out.s()]);
    assert!(r.status.code() == Some(0) && r.stdout.is_empty() && r.stderr.is_empty());
    let y4m = out.read();
    assert!(y4m.starts_with(b"YUV4MPEG2 W64 H64 F30:1 Ip A0:0 C420\n"));
    assert_eq!(y4m.windows(6).filter(|w| *w == b"FRAME\n").count(), 2);

    let sentinel = b"existing output remains intact";
    let (inp, out) = (
        Tmp::input("ivf", &repeated_sequence_ivf(CROP_SECOND)),
        Tmp::input("y4m", sentinel),
    );
    let r = splot(&["decode", "--json", inp.s(), "-o", out.s()]);
    assert!(r.status.code() == Some(1) && r.stderr.is_empty());
    let j: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
    chk(
        &j,
        r#"{"rule_id":"decode/output-error","output_format":"y4m","output_operation":"serialize_y4m","output_source_kind":"y4m"}"#,
    );
    assert!(
        j["output_source_message"]
            .as_str()
            .is_some_and(|m| m.contains("stream/frame mismatch"))
    );
    assert_eq!(out.read(), sentinel);
}
