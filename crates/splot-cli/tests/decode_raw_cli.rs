// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end `splot decode` raw output tests.

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, conformance_vector, decoded_fixture, empty_avmenc_ivf, run_flags};
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId};
use splot_decode::{
    DecodeContext, DecodeOptions, DecodeRuntimeConfig, EmbeddedLayerSelection,
    ExtendedLayerSelection, OperatingPointSelection, TemporalLayerSelection, ThreadCount,
};

const MINIMAL_RAW: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw");

fn check_raw_cases(name: &str, cases: &[(&str, DecodeOptions)]) {
    let input = conformance_vector(name);
    let bytes = std::fs::read(&input).expect("read");
    let ctx = DecodeContext::new(DecodeRuntimeConfig::default()).expect("ctx");
    for &(flags, opts) in cases {
        let out_p = Tmp::out("raw");
        let out = run_flags(
            &[
                "decode",
                "--output-format",
                "raw",
                input.to_str().expect("utf8"),
                "-o",
                out_p.s(),
            ],
            flags,
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "{flags}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut expected = Vec::new();
        ctx.decode_raw_bytes(&bytes, opts, &mut expected)
            .expect("ref");
        assert_eq!(out_p.read(), expected);
    }
}

fn assert_invalid_flags(name: &str, cases: &[&str]) {
    let input = conformance_vector(name);
    for flags in cases {
        let out = run_flags(
            &[
                "decode",
                "--output-format",
                "raw",
                input.to_str().expect("utf8"),
                "-o",
                Tmp::out("raw").s(),
            ],
            flags,
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "{flags}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn decode_explicit_raw_output_format_requires_output_path() {
    common::assert_format_requires_output("raw");
}
#[test]
fn decode_explicit_raw_success_for_minimal_fixture() {
    assert_eq!(
        decoded_fixture("syn-flat-intra-64x64-minimal.ivf", "raw", &[]),
        MINIMAL_RAW
    );
}
#[cfg(unix)]
#[test]
fn decode_raw_writes_to_null_device() {
    common::assert_format_null_device("raw");
}
#[test]
fn decode_empty_ivf_creates_empty_raw_output() {
    let (inp, out_p) = (Tmp::input("ivf", &empty_avmenc_ivf()), Tmp::out("raw"));
    let out = common::decode_file("raw", &inp, &out_p, &[]);
    assert!(
        out.status.code() == Some(0)
            && out.stdout.is_empty()
            && out.stderr.is_empty()
            && out_p.read().is_empty()
    );
}
#[test]
fn decode_raw_success_replaces_existing_output_and_cleans_temp_file() {
    common::assert_format_replaces_existing("raw", MINIMAL_RAW);
}
#[test]
fn decode_out_of_tier_raw_text_mode_emits_unsupported_feature_without_touching_output() {
    common::assert_format_out_of_tier_text("raw", false);
}
#[test]
fn decode_raw_source_error_wins_before_missing_output_parent() {
    common::assert_source_error_first("raw");
}
#[test]
fn decode_raw_outputs_are_thread_deterministic() {
    common::assert_format_deterministic(
        "raw",
        MINIMAL_RAW,
        &[
            &["--threads", "1"],
            &["--threads", "2"],
            &["--threads", "auto"],
        ],
    );
}
#[test]
fn decode_raw_outputs_are_frame_delay_deterministic() {
    common::assert_format_deterministic(
        "raw",
        MINIMAL_RAW,
        &[
            &["--threads", "4", "--frame-delay", "1"],
            &["--threads", "4", "--frame-delay", "2"],
            &["--threads", "4", "--frame-delay", "auto"],
        ],
    );
}
#[test]
fn decode_raw_missing_output_parent_emits_output_error_json() {
    common::assert_output_error("raw", "create_raw_temp_file");
}
#[test]
fn decode_raw_directory_output_path_emits_output_error_text_and_cleans_temp_file() {
    common::assert_output_directory_preserved("raw", "rename_raw_output");
}

#[test]
fn decode_raw_film_grain_layers_and_operating_points() {
    let fg = conformance_vector("syn-filmgrain-intra-64x64.ivf");
    let (ctx, mut expected) = (
        DecodeContext::new(DecodeRuntimeConfig::default()).unwrap(),
        Vec::new(),
    );
    ctx.decode_raw_bytes(
        &std::fs::read(&fg).unwrap(),
        DecodeOptions::default().with_skip_film_grain(true),
        &mut expected,
    )
    .unwrap();
    let skipped = decoded_fixture(
        "syn-filmgrain-intra-64x64.ivf",
        "raw",
        &["--skip-film-grain"],
    );
    let grained = decoded_fixture("syn-filmgrain-intra-64x64.ivf", "raw", &[]);
    let stream = common::decode_file("raw", &fg, std::path::Path::new("-"), &["--threads", "3"]);
    assert!(
        skipped == expected
            && skipped != grained
            && stream.status.success()
            && stream.stdout == grained
    );

    let t = |s| DecodeOptions::default().with_temporal_layer_selection(s);
    let e = |s| DecodeOptions::default().with_embedded_layer_selection(s);
    let x = |s| DecodeOptions::default().with_extended_layer_selection(s);
    check_raw_cases(
        "syn-tlayer2-dependent-8bit.ivf",
        &[
            ("--temporal-layer 0", t(TemporalLayerSelection::BASE_ONLY)),
            ("--temporal-layer all", t(TemporalLayerSelection::All)),
        ],
    );
    check_raw_cases(
        "syn-tlayer4-sparse-dependencies.obu",
        &[
            (
                "--temporal-output-mask 4",
                t(TemporalLayerSelection::OutputMask(4)),
            ),
            (
                "--temporal-output-mask 0x8",
                t(TemporalLayerSelection::OutputMask(8)),
            ),
        ],
    );
    assert_invalid_flags(
        "syn-tlayer2-dependent-8bit.ivf",
        &[
            "--temporal-layer 0 --temporal-output-mask 2",
            "--temporal-layer 4",
            "--temporal-output-mask 0",
        ],
    );
    check_raw_cases(
        "syn-mlayer2-crossref-8bit.obu",
        &[
            ("--embedded-layer all", e(EmbeddedLayerSelection::All)),
            ("--embedded-layer 0", e(EmbeddedLayerSelection::BASE_ONLY)),
            (
                "--embedded-layer 1",
                e(EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(
                    1,
                ))),
            ),
            (
                "--embedded-output-mask 2",
                e(EmbeddedLayerSelection::OutputMask(0b10)),
            ),
            (
                "--embedded-output-mask 0x3",
                e(EmbeddedLayerSelection::OutputMask(0b11)),
            ),
        ],
    );
    assert_invalid_flags(
        "syn-mlayer2-crossref-8bit.obu",
        &[
            "--embedded-layer 0 --embedded-output-mask 2",
            "--embedded-layer 8",
            "--embedded-output-mask 0",
            "--embedded-output-mask 256",
        ],
    );
    check_raw_cases(
        "syn-xlayer3-7-global-lcr-isolation.obu",
        &[
            (
                "--extended-layer 3",
                x(ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(
                    3,
                ))),
            ),
            (
                "--extended-layer 7",
                x(ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(
                    7,
                ))),
            ),
            (
                "--extended-output-mask 8",
                x(ExtendedLayerSelection::OutputMask(1 << 3)),
            ),
            (
                "--extended-output-mask 0x80",
                x(ExtendedLayerSelection::OutputMask(1 << 7)),
            ),
        ],
    );
    check_raw_cases(
        "syn-xlayer3-7-layered-mixed.obu",
        &[(
            "--extended-layer 3 --embedded-layer 0 --temporal-layer 0",
            x(ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(
                3,
            )))
            .with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY)
            .with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY),
        )],
    );
    assert_invalid_flags(
        "syn-xlayer3-7-global-lcr-isolation.obu",
        &[
            "--extended-layer 3 --extended-output-mask 8",
            "--extended-layer 31",
            "--extended-output-mask 0",
            "--extended-output-mask 0x80000000",
        ],
    );
    let iso = conformance_vector("syn-xlayer3-7-global-lcr-isolation.obu");
    for (fmt, flags) in [
        ("raw", "--extended-layer all"),
        ("y4m", "--extended-layer all --frame-rate 25:1"),
        ("raw", "--extended-output-mask 0x88"),
    ] {
        let out = run_flags(
            &[
                "decode",
                "--output-format",
                fmt,
                iso.to_str().unwrap(),
                "-o",
                Tmp::out(fmt).s(),
            ],
            flags,
        );
        assert!(
            out.status.code() != Some(0)
                && String::from_utf8_lossy(&out.stderr)
                    .contains("multiple_extended_layers_flat_output")
        );
    }

    let inp = conformance_vector("syn-msdo-ops-random-access.obu");
    let (bytes, ctx1) = (
        std::fs::read(&inp).unwrap(),
        DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap(),
    );
    let op_g = |ops_id, op_index| OperatingPointSelection::Global { ops_id, op_index };
    let op_l = |xl, ops_id, op_index| OperatingPointSelection::Local {
        xlayer_id: ExtendedLayerId::from_bits(xl),
        ops_id,
        op_index,
    };
    check_raw_cases(
        "syn-msdo-ops-random-access.obu",
        &[(
            "--operating-point global:0:1",
            DecodeOptions::default().with_operating_point_selection(op_g(0, 1)),
        )],
    );
    for (flag, op, n) in [
        ("global:0:0", op_g(0, 0), 6usize),
        ("global:1:0", op_g(1, 0), 9),
        ("local:3:2:0", op_l(3, 2, 0), 9),
    ] {
        let out = common::splot(&[
            "decode",
            "--output-format",
            "hash",
            "--operating-point",
            flag,
            inp.to_str().unwrap(),
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{flag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rep = ctx1
            .decode_frame_report_bytes(
                &bytes,
                DecodeOptions::default().with_operating_point_selection(op),
                |f| {
                    let mut raw = Vec::new();
                    f.for_each_visible_byte_chunk(ctx1.simd_backend(), |c| raw.extend(c));
                    common::sha256_hex(&raw)
                },
            )
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            rep.frames.len() == n && rep.frames.iter().all(|f| stdout.contains(&f.value)),
            "{flag}"
        );
        let fail = common::decode_file("raw", &inp, &Tmp::out("raw"), &["--operating-point", flag]);
        assert!(
            fail.status.code() != Some(0)
                && String::from_utf8_lossy(&fail.stderr)
                    .contains("multiple_extended_layers_flat_output")
        );
    }
    for bad in [
        "bad",
        "global:16:0",
        "global:0:7",
        "local:31:0:0",
        "global:0:1 --extended-layer 3",
        "global:0:1 --temporal-layer 0",
        "local:3:2:0 --embedded-layer 0",
    ] {
        assert_eq!(
            run_flags(
                &[
                    "decode",
                    "--output-format",
                    "hash",
                    inp.to_str().unwrap(),
                    "--operating-point"
                ],
                bad
            )
            .status
            .code(),
            Some(2),
            "{bad}"
        );
    }
}
