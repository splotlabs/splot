// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Snapshots of validate, inspect, encode, decode, compose, mux and explain help (CONF-CLI-SNAPSHOT-COVERAGE).

#![expect(clippy::expect_used, reason = "fails the test")]

use std::process::Command;

fn help(subcommand: &str) -> String {
    help_page(subcommand, "--help")
}

fn help_page(subcommand: &str, flag: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_splot"))
        .args([subcommand, flag])
        .output()
        .expect("failed to run the splot binary");
    assert!(
        out.status.success(),
        "`splot {subcommand} {flag}` exited with {:?}; stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).expect("help stdout is valid UTF-8")
}

#[test]
fn validate_help() {
    insta::assert_snapshot!("validate_help", help("validate"));
}

#[test]
fn inspect_help() {
    insta::assert_snapshot!("inspect_help", help("inspect"));
}

#[test]
fn explain_help() {
    insta::assert_snapshot!("explain_help", help("explain"));
}

#[test]
fn encode_help() {
    insta::assert_snapshot!("encode_help", help("encode"));
}

#[test]
fn encode_short_help() {
    let help = help_page("encode", "-h");
    let crf = splot_encode::Config::DEFAULT_CRF;
    assert!(help.contains(&format!("[default: {crf}]")) && help.contains(&format!("--crf {crf} ")));
    insta::assert_snapshot!("encode_short_help", help);
}

#[test]
fn decode_help() {
    insta::assert_snapshot!("decode_help", help("decode"));
}

#[test]
fn decode_short_help() {
    insta::assert_snapshot!("decode_short_help", help_page("decode", "-h"));
}

#[test]
fn long_help_fits_80_columns() {
    for page in [help("encode"), help("decode")] {
        let long: Vec<_> = page.lines().filter(|line| line.len() > 80).collect();
        assert!(long.is_empty(), "{long:#?}");
    }
}

#[test]
fn compose_help() {
    insta::assert_snapshot!("compose_help", help("compose"));
}

#[test]
fn mux_help() {
    insta::assert_snapshot!("mux_help", help("mux"));
}
