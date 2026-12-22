// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end `splot decode` Y4M output tests.

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{
    PLANABLE_CLOSED_LOOP_KEY, Tmp, check_json_subset as chk, conformance_vector, empty_avmenc_ivf,
    read_dir_names, splot, temp_path,
};

fn expected_minimal_y4m() -> Vec<u8> {
    [
        &b"YUV4MPEG2 W64 H64 F30:1 Ip A0:0 C420\nFRAME\n"[..],
        include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw"),
    ]
    .concat()
}

#[test]
fn decode_out_of_tier_y4m_text_mode_emits_unsupported_feature_without_touching_output() {
    common::assert_format_out_of_tier_text("y4m", true);
}

#[test]
fn decode_out_of_tier_y4m_json_mode_emits_unsupported_feature_object() {
    let (inp, out_p) = (
        Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        Tmp::input("y4m", b"json sentinel"),
    );
    let out = splot(&["decode", "--json", inp.s(), "-o", out_p.s()]);
    assert!(out.status.code() == Some(1) && out.stderr.is_empty());
    chk(
        &serde_json::from_slice(&out.stdout).unwrap(),
        r#"{"rule_id":"decode/unsupported-feature","severity":"Error","spec_section":"7.1","detail_kind":"unsupported_feature","unsupported_reason":"unexpected_obu_order","output_format":"y4m"}"#,
    );
    assert_eq!(out_p.read(), b"json sentinel");
}

#[test]
fn decode_y4m_source_error_wins_before_missing_output_parent() {
    common::assert_source_error_first("y4m");
}

#[test]
fn decode_explicit_y4m_output_format_requires_output_path() {
    common::assert_format_requires_output("y4m");
}

#[test]
fn decode_explicit_y4m_output_format_matches_implicit_no_touch_behavior() {
    let (inp, out_p) = (
        Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        Tmp::input("y4m", b"sentinel"),
    );
    let out = common::decode_file("y4m", &inp, &out_p, &[]);
    assert!(out.status.code() == Some(1) && out_p.read() == b"sentinel");
    assert!(String::from_utf8_lossy(&out.stderr).contains("decode/unsupported-feature"));
}

#[test]
fn decode_explicit_y4m_success_for_minimal_fixture() {
    assert_eq!(
        common::decoded_fixture("syn-flat-intra-64x64-minimal.ivf", "y4m", &[]),
        expected_minimal_y4m()
    );
}

#[test]
fn decode_annex_b_y4m_uses_explicit_frame_rate_and_exact_oracle_payload() {
    let raw = common::decoded_fixture("syn-2seq-compatible-intra-64x64.obu", "raw", &[]);
    let y4m = common::decoded_fixture(
        "syn-2seq-compatible-intra-64x64.obu",
        "y4m",
        &["--frame-rate", "24000:1001"],
    );
    assert_eq!(raw.len(), 12_288);
    let mut exp = b"YUV4MPEG2 W64 H64 F24000:1001 Ip A0:0 C420\n".to_vec();
    for frame in raw.chunks_exact(6_144) {
        exp.extend_from_slice(b"FRAME\n");
        exp.extend_from_slice(frame);
    }
    assert_eq!(y4m, exp);
}

#[test]
fn decode_frame_rate_rejects_invalid_values_before_reading_input() {
    let (missing, out_p) = (temp_path("missing-input", "obu"), Tmp::out("y4m"));
    for r in ["30", "30:1:1", "0:1", "1:0", "4294967296:1"] {
        let out = splot(&[
            "decode",
            "--frame-rate",
            r,
            missing.to_str().unwrap(),
            "-o",
            out_p.s(),
        ]);
        assert!(
            out.status.code() == Some(2) && out.stdout.is_empty() && !out_p.exists(),
            "{r}"
        );
    }
}

#[test]
fn decode_frame_rate_rejects_non_y4m_output_before_reading_input() {
    let (missing, out_p) = (temp_path("missing-input", "obu"), Tmp::out("raw"));
    let out = splot(&[
        "decode",
        "--frame-rate",
        "30:1",
        "--output-format",
        "raw",
        missing.to_str().unwrap(),
        "-o",
        out_p.s(),
    ]);
    assert!(out.status.code() == Some(2) && out.stdout.is_empty() && !out_p.exists());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--frame-rate is only valid with Y4M output")
    );
}

#[test]
fn decode_empty_ivf_reports_typed_frame_set_error_without_touching_output() {
    let (inp, out_p) = (
        Tmp::input("ivf", &empty_avmenc_ivf()),
        Tmp::input("y4m", b"sentinel"),
    );
    let out = splot(&[
        "decode",
        "--json",
        "--output-format",
        "y4m",
        inp.s(),
        "-o",
        out_p.s(),
    ]);
    assert!(out.status.code() == Some(1) && out.stderr.is_empty());
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    chk(
        &j,
        r#"{"rule_id":"decode/output-error","detail_kind":"output_error","output_format":"y4m","output_operation":"serialize_y4m","output_source_kind":"frame_set"}"#,
    );
    assert!(
        j["output_source_message"]
            .as_str()
            .unwrap()
            .contains("at least one decoded frame")
    );
    assert_eq!(out_p.read(), b"sentinel");
}

#[test]
fn decode_implicit_y4m_success_matches_explicit_output() {
    let inp = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let imp = Tmp::out("y4m");
    let io = splot(&["decode", inp.to_str().unwrap(), "-o", imp.s()]);
    assert!(io.status.code() == Some(0) && io.stdout.is_empty() && io.stderr.is_empty());
    let exp = common::decoded_fixture("syn-flat-intra-64x64-minimal.ivf", "y4m", &[]);
    assert!(imp.read() == expected_minimal_y4m() && imp.read() == exp);
}

#[test]
fn decode_y4m_success_replaces_existing_output_and_cleans_temp_file() {
    common::assert_format_replaces_existing("y4m", &expected_minimal_y4m());
}

#[cfg(unix)]
#[test]
fn decode_y4m_writes_to_null_device() {
    common::assert_format_null_device("y4m");
}

#[cfg(unix)]
#[test]
fn decode_y4m_streams_to_stdout_pipe_and_redirected_file() {
    let (inp, exp) = (
        conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        expected_minimal_y4m(),
    );
    for output in ["-", "/dev/stdout"] {
        let dir = Tmp::dir("stdout-pipe");
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
            .args(["decode", inp.to_str().unwrap(), "-o", output])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(o.status.code() == Some(0) && o.stderr.is_empty() && o.stdout == exp);
        assert!(read_dir_names(&dir).is_empty());
        let redir = Tmp::out("y4m");
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
            .args(["decode", inp.to_str().unwrap(), "-o", output])
            .stdout(std::fs::File::create(&*redir).unwrap())
            .output()
            .unwrap();
        assert!(o.status.code() == Some(0) && o.stderr.is_empty() && redir.read() == exp);
    }
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .args(["decode", inp.to_str().unwrap(), "-o", "-"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.code() == Some(0) && out.stderr.is_empty());
    let bad = splot(&[
        "decode",
        "--json",
        Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY).s(),
        "-o",
        "-",
    ]);
    assert!(bad.status.code() == Some(1) && bad.stdout.is_empty());
    chk(
        &serde_json::from_slice(&bad.stderr).unwrap(),
        r#"{"rule_id":"decode/unsupported-feature","output_format":"y4m"}"#,
    );
}

#[test]
fn decode_y4m_skips_temp_name_that_matches_requested_output() {
    let (inp, dir) = (
        conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        Tmp::dir("temp-name-collision"),
    );
    let name_file = dir.join("selected-output-name.txt");
    let script = "out=\".splot-decode-y4m-$$-0-0.tmp\"\nprintf \"%s\" \"$out\" > \"$3\"\nexec \"$1\" decode --output-format y4m \"$2\" -o \"$out\"\n";
    let out = std::process::Command::new("sh")
        .args(["-c", script, "splot-y4m-test", env!("CARGO_BIN_EXE_splot")])
        .arg(inp)
        .arg(&name_file)
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.code() == Some(0) && out.stdout.is_empty() && out.stderr.is_empty());
    assert_eq!(
        std::fs::read(dir.join(std::fs::read_to_string(&name_file).unwrap())).unwrap(),
        expected_minimal_y4m()
    );
    let names = read_dir_names(&dir);
    assert!(names.contains(&"selected-output-name.txt".to_owned()));
    assert_eq!(
        names
            .iter()
            .filter(|n| std::path::Path::new(n)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("tmp")))
            .count(),
        1
    );
}

#[test]
fn decode_y4m_outputs_are_thread_deterministic() {
    common::assert_format_deterministic(
        "y4m",
        &expected_minimal_y4m(),
        &[
            &["--threads", "1"],
            &["--threads", "2"],
            &["--threads", "auto"],
        ],
    );
}

#[test]
fn decode_y4m_outputs_are_frame_delay_deterministic() {
    common::assert_format_deterministic(
        "y4m",
        &expected_minimal_y4m(),
        &[
            &["--threads", "4", "--frame-delay", "1"],
            &["--threads", "4", "--frame-delay", "2"],
            &["--threads", "4", "--frame-delay", "auto"],
        ],
    );
}

#[test]
fn decode_y4m_missing_output_parent_emits_output_error_json() {
    common::assert_output_error("y4m", "create_y4m_temp_file");
}

#[test]
fn decode_y4m_directory_output_path_emits_output_error_text_and_cleans_temp_file() {
    common::assert_output_directory_preserved("y4m", "rename_y4m_output");
}
