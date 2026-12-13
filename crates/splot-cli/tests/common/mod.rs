// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn read_dir_names(path: &Path) -> Vec<String> {
    let mut entries = std::fs::read_dir(path)
        .expect("read temporary directory")
        .map(|entry| {
            entry
                .expect("read temporary directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

pub(crate) fn empty_avmenc_ivf() -> Vec<u8> {
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-empty-avmenc-64x64.ivf")
        .to_vec()
}

pub(crate) fn splot(args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .args(args)
        .output()
        .expect("failed to run the splot binary")
}

pub(crate) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn run_fixture(command: &str, name: &str, flags: &[&str]) -> Output {
    let path = fixture(name);
    let mut args = Vec::with_capacity(flags.len() + 2);
    args.push(command);
    args.extend_from_slice(flags);
    args.push(path.to_str().expect("fixture path is UTF-8"));
    splot(&args)
}

pub(crate) fn validate(name: &str, flags: &[&str]) -> Output {
    run_fixture("validate", name, flags)
}

pub(crate) fn inspect(name: &str, flags: &[&str]) -> String {
    let out = run_fixture("inspect", name, flags);
    assert!(
        out.status.success(),
        "`splot inspect {flags:?} {name}` exited with {:?}; stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).expect("inspect stdout is valid UTF-8")
}

pub(crate) fn temp_path(stem: &str, extension: &str) -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after Unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "splot-decode-cli-test-{stem}-{}-{nanos}-{id}.{extension}",
        std::process::id()
    ))
}

pub(crate) fn temp_input(extension: &str, data: &[u8]) -> PathBuf {
    let path = temp_path("input", extension);
    std::fs::write(&path, data).expect("write temporary input");
    path
}

pub(crate) fn temp_output(extension: &str) -> PathBuf {
    temp_path("output", extension)
}

pub(crate) fn temp_dir(stem: &str) -> PathBuf {
    let path = temp_path(stem, "dir");
    std::fs::create_dir(&path).expect("create temporary directory");
    path
}

pub(crate) fn conformance_vector(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/valid")
        .join(name)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub(crate) const PLANABLE_CLOSED_LOOP_KEY: &[u8] = &[0x01, 0x10];

pub(crate) fn decode_file(format: &str, input: &Path, output: &Path, flags: &[&str]) -> Output {
    let mut args = vec!["decode", "--output-format", format];
    args.extend_from_slice(flags);
    args.extend_from_slice(&[
        input.to_str().expect("UTF-8 input path"),
        "-o",
        output.to_str().expect("UTF-8 output path"),
    ]);
    splot(&args)
}

pub(crate) fn decoded_fixture(name: &str, format: &str, flags: &[&str]) -> Vec<u8> {
    let input = conformance_vector(name);
    let output = temp_output(format);
    let out = decode_file(format, &input, &output, flags);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{name} {format} {flags:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "unexpected stdout for {name} {flags:?}"
    );
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr for {name} {flags:?}"
    );
    let bytes = std::fs::read(&output).expect("read decoded file");
    std::fs::remove_file(output).expect("remove decoded file");
    bytes
}

fn assert_missing_parent_error(format: &str, input: &Path) -> serde_json::Value {
    let root = temp_dir("missing-output-parent-root");
    let missing_parent = root.join("missing");
    let output = missing_parent.join(format!("out.{format}"));
    let out = decode_file(format, input, &output, &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.is_empty(), "stderr was not empty");
    assert!(
        !missing_parent.exists(),
        "decode created the missing parent"
    );
    assert!(!output.exists(), "decode created the requested output");
    std::fs::remove_dir(root).expect("remove test directory");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("decode JSON error");
    assert_eq!(json["severity"], "Error");
    assert_eq!(json["output_format"], format);
    json
}

pub(crate) fn assert_source_error_first(format: &str) {
    let input = temp_input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let json = assert_missing_parent_error(format, &input);
    assert_eq!(json["rule_id"], "decode/unsupported-feature");
    assert_eq!(json["spec_section"], "7.1");
    assert_eq!(json["detail_kind"], "unsupported_feature");
    assert_eq!(json["unsupported_reason"], "unexpected_obu_order");
}

pub(crate) fn assert_output_error(format: &str, operation: &str) {
    let input = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let json = assert_missing_parent_error(format, &input);
    assert_eq!(json["rule_id"], "decode/output-error");
    assert_eq!(json["spec_section"], "");
    assert_eq!(json["detail_kind"], "output_error");
    assert_eq!(json["output_operation"], operation);
    assert_eq!(json["output_source_kind"], "io");
    assert!(
        !json["output_source_message"]
            .as_str()
            .expect("output error message")
            .contains(&format!(".splot-decode-{format}-")),
        "diagnostic leaked temp path suffix: {json}"
    );
}

pub(crate) fn assert_output_directory_preserved(format: &str, operation: &str) {
    let input = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let parent = temp_dir("directory-output-parent");
    let output = parent.join(format!("already-dir.{format}"));
    std::fs::create_dir(&output).expect("create directory at output path");
    let before_entries = read_dir_names(&parent);
    let out = decode_file(format, &input, &output, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout was not empty");
    let stderr = String::from_utf8_lossy(&out.stderr);
    for expected in [
        "rule_id: decode/output-error",
        "severity: Error",
        "spec_section: ",
        "detail_kind: output_error",
        &format!("output_operation: {operation}"),
        "output_source_kind: io",
        &format!("output_format: {format}"),
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain {expected:?}: {stderr}"
        );
    }
    assert!(
        !stderr.contains(&format!(".splot-decode-{format}-")),
        "diagnostic leaked temp path suffix: {stderr}"
    );
    assert!(output.is_dir(), "directory output path was replaced");
    assert_eq!(read_dir_names(&parent), before_entries);
    std::fs::remove_dir(output).expect("remove output directory");
    std::fs::remove_dir(parent).expect("remove test directory");
}
