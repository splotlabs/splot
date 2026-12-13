// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end `splot decode` raw output tests.

#![expect(clippy::expect_used)]

mod common;
use common::{
    PLANABLE_CLOSED_LOOP_KEY, conformance_vector, empty_avmenc_ivf, read_dir_names, splot,
    temp_dir, temp_input, temp_output,
};

fn expected_minimal_raw() -> Vec<u8> {
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw")
        .to_vec()
}

#[test]
fn decode_explicit_raw_output_format_requires_output_path() {
    let input = temp_input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let out = splot(&["decode", "--output-format", "raw", input.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("decode/unsupported-feature"),
        "stderr was: {stderr}"
    );
}

#[test]
fn decode_explicit_raw_success_for_minimal_fixture() {
    let bytes = common::decoded_fixture("syn-flat-intra-64x64-minimal.ivf", "raw", &[]);
    assert_eq!(bytes, expected_minimal_raw());
}

#[test]
fn decode_raw_skip_film_grain_leaves_the_grain_out() {
    let input = conformance_vector("syn-filmgrain-intra-64x64.ivf");
    let decode =
        |flags: &[&str]| common::decoded_fixture("syn-filmgrain-intra-64x64.ivf", "raw", flags);
    let context =
        splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::default()).unwrap();
    let mut expected = Vec::new();
    context
        .decode_raw_bytes(
            &std::fs::read(&input).unwrap(),
            splot_decode::DecodeOptions::default().with_skip_film_grain(true),
            &mut expected,
        )
        .unwrap();
    let skipped = decode(&["--skip-film-grain"]);
    assert_eq!(skipped, expected);
    let grained = decode(&[]);
    assert_ne!(skipped, grained);
    let stream = common::decode_file(
        "raw",
        &input,
        std::path::Path::new("-"),
        &["--threads", "3"],
    );
    assert!(stream.status.success());
    assert_eq!(stream.stdout, grained);
}

#[cfg(unix)]
#[test]
fn decode_raw_writes_to_null_device() {
    let input = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let out = common::decode_file("raw", &input, std::path::Path::new("/dev/null"), &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    assert!(out.stderr.is_empty(), "stderr was not empty");
}

#[test]
fn decode_empty_ivf_creates_empty_raw_output() {
    let input = temp_input("ivf", &empty_avmenc_ivf());
    let output = temp_output("raw");
    let out = common::decode_file("raw", &input, &output, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    assert!(out.stderr.is_empty(), "stderr was not empty");
    assert_eq!(std::fs::read(&output).unwrap(), Vec::<u8>::new());
}

#[test]
fn decode_raw_success_replaces_existing_output_and_cleans_temp_file() {
    let input = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let dir = temp_dir("minimal-raw-output");
    let output = dir.join("out.raw");
    std::fs::write(&output, b"old raw bytes").expect("write temporary output sentinel");
    let before_entries = read_dir_names(&dir);
    let out = common::decode_file("raw", &input, &output, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    assert!(out.stderr.is_empty(), "stderr was not empty");
    assert_eq!(std::fs::read(&output).unwrap(), expected_minimal_raw());
    assert_eq!(read_dir_names(&dir), before_entries);
}

#[test]
fn decode_out_of_tier_raw_text_mode_emits_unsupported_feature_without_touching_output() {
    let input = temp_input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let output = temp_output("raw");
    let original_output = b"existing raw output sentinel";
    std::fs::write(&output, original_output).expect("write temporary output sentinel");
    let out = common::decode_file("raw", &input, &output, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    let stderr = String::from_utf8_lossy(&out.stderr);
    for expected in [
        "rule_id: decode/unsupported-feature",
        "severity: Error",
        "spec_section: 7.1",
        "detail_kind: unsupported_feature",
        "unsupported_reason: unexpected_obu_order",
        "output_format: raw",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain {expected:?}: {stderr}"
        );
    }
    assert_eq!(
        std::fs::read(&output).expect("read temporary output sentinel"),
        original_output
    );
}

#[test]
fn decode_raw_source_error_wins_before_missing_output_parent() {
    common::assert_source_error_first("raw");
}

#[test]
fn decode_raw_outputs_are_thread_deterministic() {
    let expected = expected_minimal_raw();
    for value in ["1", "2", "auto"] {
        let bytes = common::decoded_fixture(
            "syn-flat-intra-64x64-minimal.ivf",
            "raw",
            &["--threads", value],
        );
        assert_eq!(bytes, expected, "thread={value}");
    }
}

#[test]
fn decode_raw_outputs_are_frame_delay_deterministic() {
    let expected = expected_minimal_raw();
    for value in ["1", "2", "auto"] {
        let bytes = common::decoded_fixture(
            "syn-flat-intra-64x64-minimal.ivf",
            "raw",
            &["--threads", "4", "--frame-delay", value],
        );
        assert_eq!(bytes, expected, "frame_delay={value}");
    }
}

#[test]
fn decode_raw_missing_output_parent_emits_output_error_json() {
    common::assert_output_error("raw", "create_raw_temp_file");
}

#[test]
fn decode_raw_directory_output_path_emits_output_error_text_and_cleans_temp_file() {
    common::assert_output_directory_preserved("raw", "rename_raw_output");
}

fn assert_raw_matches_library(
    context: &splot_decode::DecodeContext,
    input: &std::path::Path,
    bytes: &[u8],
    flags: &[&str],
    options: &splot_decode::DecodeOptions,
) {
    let output = temp_output("raw");
    let out = common::decode_file("raw", input, &output, flags);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{flags:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut expected = Vec::new();
    context
        .decode_raw_bytes(bytes, *options, &mut expected)
        .expect("decode reference bytes");
    assert_eq!(std::fs::read(&output).expect("read raw output"), expected);
    std::fs::remove_file(output).expect("remove raw output");
}

fn assert_invalid_flags(input: &std::path::Path, flags: &[&str]) {
    let out = common::decode_file("raw", input, &temp_output("raw"), flags);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 for {flags:?}, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn decode_temporal_layer_and_output_mask_flags_match_library() {
    let context =
        splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::default()).unwrap();
    let dep8 = conformance_vector("syn-tlayer2-dependent-8bit.ivf");
    let dep8_bytes = std::fs::read(&dep8).unwrap();
    for (flag_val, selection) in [
        ("0", splot_decode::TemporalLayerSelection::BASE_ONLY),
        ("all", splot_decode::TemporalLayerSelection::All),
    ] {
        assert_raw_matches_library(
            &context,
            &dep8,
            &dep8_bytes,
            &["--temporal-layer", flag_val],
            &splot_decode::DecodeOptions::default().with_temporal_layer_selection(selection),
        );
    }
    let sparse = conformance_vector("syn-tlayer4-sparse-dependencies.obu");
    let sparse_bytes = std::fs::read(&sparse).unwrap();
    for (mask_arg, mask) in [("4", 4u8), ("0x8", 8u8)] {
        assert_raw_matches_library(
            &context,
            &sparse,
            &sparse_bytes,
            &["--temporal-output-mask", mask_arg],
            &splot_decode::DecodeOptions::default().with_temporal_layer_selection(
                splot_decode::TemporalLayerSelection::OutputMask(mask),
            ),
        );
    }
}

#[test]
fn decode_rejects_invalid_and_conflicting_temporal_flags() {
    let input = conformance_vector("syn-tlayer2-dependent-8bit.ivf");
    for extra in [
        &["--temporal-layer", "0", "--temporal-output-mask", "2"][..],
        &["--temporal-layer", "4"][..],
        &["--temporal-output-mask", "0"][..],
    ] {
        assert_invalid_flags(&input, extra);
    }
}

#[test]
fn decode_embedded_layer_and_output_mask_flags_match_decode_options() {
    let input = conformance_vector("syn-mlayer2-crossref-8bit.obu");
    let bytes = std::fs::read(&input).unwrap();
    let context =
        splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::default()).unwrap();
    for (args_extra, selection) in [
        (
            &["--embedded-layer", "all"][..],
            splot_decode::EmbeddedLayerSelection::All,
        ),
        (
            &["--embedded-layer", "0"][..],
            splot_decode::EmbeddedLayerSelection::BASE_ONLY,
        ),
        (
            &["--embedded-layer", "1"][..],
            splot_decode::EmbeddedLayerSelection::Target(
                splot_core::types::EmbeddedLayerId::from_bits(1),
            ),
        ),
        (
            &["--embedded-output-mask", "2"][..],
            splot_decode::EmbeddedLayerSelection::OutputMask(0b10),
        ),
        (
            &["--embedded-output-mask", "0x3"][..],
            splot_decode::EmbeddedLayerSelection::OutputMask(0b11),
        ),
    ] {
        assert_raw_matches_library(
            &context,
            &input,
            &bytes,
            args_extra,
            &splot_decode::DecodeOptions::default().with_embedded_layer_selection(selection),
        );
    }
}

#[test]
fn decode_rejects_invalid_and_conflicting_embedded_flags() {
    let input = conformance_vector("syn-mlayer2-crossref-8bit.obu");
    for extra in [
        &["--embedded-layer", "0", "--embedded-output-mask", "2"][..],
        &["--embedded-layer", "8"][..],
        &["--embedded-output-mask", "0"][..],
        &["--embedded-output-mask", "256"][..],
    ] {
        assert_invalid_flags(&input, extra);
    }
}

#[test]
fn decode_extended_layer_and_output_mask_flags_match_decode_options() {
    let iso_input = conformance_vector("syn-xlayer3-7-global-lcr-isolation.obu");
    let iso_bytes = std::fs::read(&iso_input).unwrap();
    let context =
        splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::default()).unwrap();
    for (args_extra, selection) in [
        (
            &["--extended-layer", "3"][..],
            splot_decode::ExtendedLayerSelection::Target(
                splot_core::types::ExtendedLayerId::from_bits(3),
            ),
        ),
        (
            &["--extended-layer", "7"][..],
            splot_decode::ExtendedLayerSelection::Target(
                splot_core::types::ExtendedLayerId::from_bits(7),
            ),
        ),
        (
            &["--extended-output-mask", "8"][..],
            splot_decode::ExtendedLayerSelection::OutputMask(1 << 3),
        ),
        (
            &["--extended-output-mask", "0x80"][..],
            splot_decode::ExtendedLayerSelection::OutputMask(1 << 7),
        ),
    ] {
        assert_raw_matches_library(
            &context,
            &iso_input,
            &iso_bytes,
            args_extra,
            &splot_decode::DecodeOptions::default().with_extended_layer_selection(selection),
        );
    }
    let mixed_input = conformance_vector("syn-xlayer3-7-layered-mixed.obu");
    let mixed_bytes = std::fs::read(&mixed_input).unwrap();
    assert_raw_matches_library(
        &context,
        &mixed_input,
        &mixed_bytes,
        &[
            "--extended-layer",
            "3",
            "--embedded-layer",
            "0",
            "--temporal-layer",
            "0",
        ],
        &splot_decode::DecodeOptions::default()
            .with_extended_layer_selection(splot_decode::ExtendedLayerSelection::Target(
                splot_core::types::ExtendedLayerId::from_bits(3),
            ))
            .with_embedded_layer_selection(splot_decode::EmbeddedLayerSelection::BASE_ONLY)
            .with_temporal_layer_selection(splot_decode::TemporalLayerSelection::BASE_ONLY),
    );
    for (format, flags) in [
        ("raw", &["--extended-layer", "all"][..]),
        (
            "y4m",
            &["--extended-layer", "all", "--frame-rate", "25:1"][..],
        ),
        ("raw", &["--extended-output-mask", "0x88"][..]),
    ] {
        let out = common::decode_file(format, &iso_input, &temp_output(format), flags);
        assert_ne!(out.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("multiple_extended_layers_flat_output"),
            "stderr was: {stderr}"
        );
    }
}

#[test]
fn decode_rejects_invalid_and_conflicting_extended_flags() {
    let input = conformance_vector("syn-xlayer3-7-global-lcr-isolation.obu");
    for extra in [
        &["--extended-layer", "3", "--extended-output-mask", "8"][..],
        &["--extended-layer", "31"][..],
        &["--extended-output-mask", "0"][..],
        &["--extended-output-mask", "0x80000000"][..],
    ] {
        assert_invalid_flags(&input, extra);
    }
}

#[test]
fn decode_operating_point_selection_and_conflict_flags() {
    let input = conformance_vector("syn-msdo-ops-random-access.obu");
    let bytes = std::fs::read(&input).unwrap();
    let context = splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::new(
        splot_decode::ThreadCount::from(1usize),
    ))
    .unwrap();
    assert_raw_matches_library(
        &context,
        &input,
        &bytes,
        &["--operating-point", "global:0:1"],
        &splot_decode::DecodeOptions::default().with_operating_point_selection(
            splot_decode::OperatingPointSelection::Global {
                ops_id: 0,
                op_index: 1,
            },
        ),
    );
    for (flag_val, op, expected_frames) in [
        (
            "global:0:0",
            splot_decode::OperatingPointSelection::Global {
                ops_id: 0,
                op_index: 0,
            },
            6usize,
        ),
        (
            "global:1:0",
            splot_decode::OperatingPointSelection::Global {
                ops_id: 1,
                op_index: 0,
            },
            9usize,
        ),
        (
            "local:3:2:0",
            splot_decode::OperatingPointSelection::Local {
                xlayer_id: splot_core::types::ExtendedLayerId::from_bits(3),
                ops_id: 2,
                op_index: 0,
            },
            9usize,
        ),
    ] {
        let out = splot(&[
            "decode",
            "--output-format",
            "hash",
            "--operating-point",
            flag_val,
            input.to_str().unwrap(),
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "flag={flag_val}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected_report = context
            .decode_frame_report_bytes(
                &bytes,
                splot_decode::DecodeOptions::default().with_operating_point_selection(op),
                |frame| {
                    let mut raw = Vec::new();
                    frame.for_each_visible_byte_chunk(|chunk| raw.extend_from_slice(chunk));
                    common::sha256_hex(&raw)
                },
            )
            .unwrap();
        assert_eq!(expected_report.frames.len(), expected_frames);
        let stdout = String::from_utf8_lossy(&out.stdout);
        for frame in &expected_report.frames {
            assert!(
                stdout.contains(&frame.value),
                "missing frame digest for {flag_val} in stdout: {stdout}"
            );
        }
        let raw_fail = common::decode_file(
            "raw",
            &input,
            &temp_output("raw"),
            &["--operating-point", flag_val],
        );
        assert_ne!(raw_fail.status.code(), Some(0));
        assert!(
            String::from_utf8_lossy(&raw_fail.stderr)
                .contains("multiple_extended_layers_flat_output")
        );
    }
    for bad_args in [
        &["bad"][..],
        &["global:16:0"][..],
        &["global:0:7"][..],
        &["local:31:0:0"][..],
        &["global:0:1", "--extended-layer", "3"][..],
        &["global:0:1", "--temporal-layer", "0"][..],
        &["local:3:2:0", "--embedded-layer", "0"][..],
    ] {
        let mut args = vec!["decode", "--output-format", "hash", "--operating-point"];
        args.extend_from_slice(bad_args);
        args.push(input.to_str().unwrap());
        let out = splot(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
