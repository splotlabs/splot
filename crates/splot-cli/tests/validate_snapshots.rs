// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Text and JSON output-control snapshots (CLI-VALIDATE-OUTPUT-CONTROLS).

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;

fn validate(fixture: &str, extra: &[&str]) -> (Option<i32>, String) {
    let out = common::validate(fixture, extra);
    (
        out.status.code(),
        String::from_utf8(out.stdout).expect("validate stdout is valid UTF-8"),
    )
}

#[test]
fn validate_output_control_snapshots() {
    let cases: &[(&str, &str, &[&str], i32)] = &[
        (
            "validate_max_diagnostics_text",
            "bad-global-xlayer.av2",
            &["--max-diagnostics", "1"],
            1,
        ),
        (
            "validate_max_diagnostics_json",
            "bad-global-xlayer.av2",
            &["--max-diagnostics", "1", "--json"],
            1,
        ),
        (
            "validate_summary_only_text",
            "bad-global-xlayer.av2",
            &["--summary-only"],
            1,
        ),
        (
            "validate_summary_only_json",
            "bad-global-xlayer.av2",
            &["--summary-only", "--json"],
            1,
        ),
        (
            "validate_summary_only_clean_text",
            "frame-header-core.av2",
            &["--summary-only"],
            0,
        ),
    ];
    for &(name, fixture, extra, expected_code) in cases {
        let (code, stdout) = validate(fixture, extra);
        assert_eq!(code, Some(expected_code), "{name}");
        insta::assert_snapshot!(name, stdout);
    }
}
