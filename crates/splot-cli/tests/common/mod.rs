// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code, reason = "each test crate uses a part of these helpers")]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
pub(crate) const PLANABLE_CLOSED_LOOP_KEY: &[u8] = &[0x01, 0x08, 0x01, 0x10];

pub(crate) fn read_dir_names(path: &Path) -> Vec<String> {
    let mut entries: Vec<_> = std::fs::read_dir(path)
        .expect("read dir")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    entries
}

pub(crate) fn empty_avmenc_ivf() -> Vec<u8> {
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-empty-avmenc-64x64.ivf")
        .to_vec()
}

pub(crate) struct Tmp(pub(crate) PathBuf);
impl Tmp {
    pub(crate) fn input(ext: &str, data: &[u8]) -> Self {
        Self(temp_input(ext, data))
    }
    pub(crate) fn out(ext: &str) -> Self {
        Self(temp_output(ext))
    }
    pub(crate) fn dir(stem: &str) -> Self {
        Self(temp_dir(stem))
    }
    pub(crate) fn s(&self) -> &str {
        self.0.to_str().expect("utf8")
    }
    pub(crate) fn read(&self) -> Vec<u8> {
        std::fs::read(&self.0).expect("read tmp")
    }
}
impl AsRef<Path> for Tmp {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() {
            std::fs::remove_dir_all(&self.0)
        } else {
            std::fs::remove_file(&self.0)
        };
    }
}
impl std::ops::Deref for Tmp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

#[track_caller]
pub(crate) fn splot_ok(args: &[&str]) -> Output {
    let out = splot(args);
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

pub(crate) fn run_flags(base: &[&str], flags: &str) -> Output {
    let mut args = base.to_vec();
    args.extend(flags.split_whitespace());
    splot(&args)
}

#[track_caller]
pub(crate) fn run_flags_ok(base: &[&str], flags: &str) -> Output {
    let mut args = base.to_vec();
    args.extend(flags.split_whitespace());
    splot_ok(&args)
}

#[track_caller]
pub(crate) fn assert_contains_all(haystack: &str, needles: &[&str]) {
    for n in needles {
        assert!(haystack.contains(n), "missing {n:?} in {haystack}");
    }
}

#[track_caller]
pub(crate) fn check_json_subset(actual: &serde_json::Value, expected: &str) {
    fn cmp(a: &serde_json::Value, e: &serde_json::Value, path: &str) {
        match (a, e) {
            (serde_json::Value::Object(am), serde_json::Value::Object(em)) => {
                for (k, v) in em {
                    cmp(
                        am.get(k).unwrap_or(&serde_json::Value::Null),
                        v,
                        &format!("{path}/{k}"),
                    );
                }
            }
            (serde_json::Value::Array(aa), serde_json::Value::Array(ea)) => {
                assert_eq!(aa.len(), ea.len(), "array len mismatch at {path}: {a}");
                for (i, (av, ev)) in aa.iter().zip(ea).enumerate() {
                    cmp(av, ev, &format!("{path}/{i}"));
                }
            }
            _ => assert_eq!(a, e, "mismatch at {path}"),
        }
    }
    let want: serde_json::Value = serde_json::from_str(expected).expect("expected json");
    cmp(actual, &want, "");
}

pub(crate) fn splot(args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .args(args)
        .output()
        .expect("run splot")
}

pub(crate) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn run_fixture(cmd: &str, name: &str, flags: &[&str]) -> Output {
    let path = fixture(name);
    let mut args = vec![cmd];
    args.extend_from_slice(flags);
    args.push(path.to_str().expect("utf8 path"));
    splot(&args)
}

pub(crate) fn validate(name: &str, flags: &[&str]) -> Output {
    run_fixture("validate", name, flags)
}

pub(crate) fn inspect(name: &str, flags: &[&str]) -> String {
    let out = run_fixture("inspect", name, flags);
    assert!(
        out.status.success(),
        "`splot inspect {flags:?} {name}` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 stdout")
}

pub(crate) fn temp_path(stem: &str, ext: &str) -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix time")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "splot-decode-cli-test-{stem}-{}-{nanos}-{id}.{ext}",
        std::process::id()
    ))
}

pub(crate) fn temp_input(ext: &str, data: &[u8]) -> PathBuf {
    let p = temp_path("input", ext);
    std::fs::write(&p, data).expect("write temp input");
    p
}
pub(crate) fn temp_output(ext: &str) -> PathBuf {
    temp_path("output", ext)
}
pub(crate) fn temp_dir(stem: &str) -> PathBuf {
    let p = temp_path(stem, "dir");
    std::fs::create_dir(&p).expect("create temp dir");
    p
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

pub(crate) fn decode_file(fmt: &str, input: &Path, output: &Path, flags: &[&str]) -> Output {
    let mut args = vec!["decode", "--output-format", fmt];
    args.extend_from_slice(flags);
    args.extend_from_slice(&[
        input.to_str().expect("utf8"),
        "-o",
        output.to_str().expect("utf8"),
    ]);
    splot(&args)
}

pub(crate) fn decoded_fixture(name: &str, fmt: &str, flags: &[&str]) -> Vec<u8> {
    let output = Tmp::out(fmt);
    let out = decode_file(fmt, &conformance_vector(name), &output, flags);
    assert!(
        out.status.code() == Some(0) && out.stdout.is_empty() && out.stderr.is_empty(),
        "{name} {fmt} {flags:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    output.read()
}

fn assert_missing_parent_error(fmt: &str, input: &Path) -> serde_json::Value {
    let root = Tmp::dir("missing-output-parent-root");
    let missing = root.join("missing");
    let output = missing.join(format!("out.{fmt}"));
    let out = decode_file(fmt, input, &output, &["--json"]);
    assert!(
        out.status.code() == Some(1)
            && out.stderr.is_empty()
            && !missing.exists()
            && !output.exists()
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    check_json_subset(
        &json,
        &format!(r#"{{"severity":"Error","output_format":"{fmt}"}}"#),
    );
    json
}

pub(crate) fn assert_source_error_first(fmt: &str) {
    let inp = Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY);
    check_json_subset(
        &assert_missing_parent_error(fmt, &inp),
        r#"{"rule_id":"decode/unsupported-feature","spec_section":"7.1","detail_kind":"unsupported_feature","unsupported_reason":"unexpected_obu_order"}"#,
    );
}

pub(crate) fn assert_output_error(fmt: &str, op: &str) {
    let j =
        assert_missing_parent_error(fmt, &conformance_vector("syn-flat-intra-64x64-minimal.ivf"));
    check_json_subset(
        &j,
        &format!(
            r#"{{"rule_id":"decode/output-error","spec_section":"","detail_kind":"output_error","output_operation":"{op}","output_source_kind":"io"}}"#
        ),
    );
    assert!(
        !j["output_source_message"]
            .as_str()
            .expect("msg")
            .contains(&format!(".splot-decode-{fmt}-"))
    );
}

pub(crate) fn assert_format_requires_output(fmt: &str) {
    let inp = Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let out = splot(&["decode", "--output-format", fmt, inp.s()]);
    assert!(
        out.status.code() == Some(2)
            && out.stdout.is_empty()
            && !String::from_utf8_lossy(&out.stderr).contains("decode/unsupported-feature")
    );
}

#[cfg(unix)]
pub(crate) fn assert_format_null_device(fmt: &str) {
    let out = decode_file(
        fmt,
        &conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        Path::new("/dev/null"),
        &[],
    );
    assert!(out.status.code() == Some(0) && out.stdout.is_empty() && out.stderr.is_empty());
}

pub(crate) fn assert_format_replaces_existing(fmt: &str, expected: &[u8]) {
    let dir = Tmp::dir(&format!("minimal-{fmt}-output"));
    let output = dir.join(format!("out.{fmt}"));
    std::fs::write(&output, b"old bytes").expect("write old");
    let before = read_dir_names(&dir);
    let out = decode_file(
        fmt,
        &conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        &output,
        &[],
    );
    assert!(
        out.status.code() == Some(0)
            && out.stdout.is_empty()
            && out.stderr.is_empty()
            && std::fs::read(&output).expect("read") == expected
            && read_dir_names(&dir) == before
    );
}

pub(crate) fn assert_format_out_of_tier_text(fmt: &str, implicit: bool) {
    let (inp, out_p) = (
        Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        Tmp::input(fmt, b"sentinel"),
    );
    let out = if implicit {
        splot(&["decode", inp.s(), "-o", out_p.s()])
    } else {
        decode_file(fmt, &inp, &out_p, &[])
    };
    assert!(out.status.code() == Some(1) && out.stdout.is_empty() && out_p.read() == b"sentinel");
    let fmt_line = format!("output_format: {fmt}");
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "rule_id: decode/unsupported-feature",
            "severity: Error",
            "spec_section: 7.1",
            "detail_kind: unsupported_feature",
            "unsupported_reason: unexpected_obu_order",
            &fmt_line,
        ],
    );
}

pub(crate) fn assert_format_deterministic(fmt: &str, expected: &[u8], flag_sets: &[&[&str]]) {
    for flags in flag_sets {
        assert_eq!(
            decoded_fixture("syn-flat-intra-64x64-minimal.ivf", fmt, flags),
            expected
        );
    }
}

pub(crate) fn assert_output_directory_preserved(fmt: &str, op: &str) {
    let parent = Tmp::dir("directory-output-parent");
    let output = parent.join(format!("already-dir.{fmt}"));
    std::fs::create_dir(&output).expect("mkdir");
    let before = read_dir_names(&parent);
    let out = decode_file(
        fmt,
        &conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        &output,
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (op_line, fmt_line) = (
        format!("output_operation: {op}"),
        format!("output_format: {fmt}"),
    );
    assert_contains_all(
        &stderr,
        &[
            "rule_id: decode/output-error",
            "severity: Error",
            "spec_section: ",
            "detail_kind: output_error",
            &op_line,
            "output_source_kind: io",
            &fmt_line,
        ],
    );
    assert!(
        out.status.code() == Some(1)
            && out.stdout.is_empty()
            && !stderr.contains(&format!(".splot-decode-{fmt}-"))
            && output.is_dir()
            && read_dir_names(&parent) == before
    );
}
