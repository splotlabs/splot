// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot explain` end-to-end tests (CLI-VALIDATE-EXPLAIN).

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::splot;

const KNOWN_ID: &str = "obu-header/global-xlayer-required";

#[test]
fn explain_describe_text() {
    let out = splot(&["explain", KNOWN_ID]);
    assert_eq!(out.status.code(), Some(0));
    insta::assert_snapshot!(
        "explain_describe_text",
        String::from_utf8(out.stdout).expect("utf-8")
    );
}

#[test]
fn explain_describe_json() {
    let out = splot(&["explain", KNOWN_ID, "--json"]);
    assert_eq!(out.status.code(), Some(0));
    insta::assert_snapshot!(
        "explain_describe_json",
        String::from_utf8(out.stdout).expect("utf-8")
    );
}

#[test]
fn explain_errors_and_list_outputs() {
    let unk = splot(&["explain", "obu-header/does-not-exist"]);
    assert_eq!(unk.status.code(), Some(2));
    common::assert_contains_all(
        &String::from_utf8_lossy(&unk.stderr),
        &["unknown rule id", "did you mean", "obu-header/"],
    );
    for args in [&["explain"][..], &["explain", KNOWN_ID, "--list"]] {
        let out = splot(args);
        assert!(
            out.status.code() == Some(2)
                && out.stdout.is_empty()
                && String::from_utf8_lossy(&out.stderr).contains("--list"),
            "{args:?}"
        );
    }
    let list = splot(&["explain", "--list"]);
    assert_eq!(list.status.code(), Some(0));
    let txt = String::from_utf8(list.stdout).expect("utf-8");
    let ids: Vec<&str> = txt.lines().collect();
    assert!(ids.len() >= 200 && ids.contains(&KNOWN_ID) && ids.is_sorted());
    let json = splot(&["explain", "--list", "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let val: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    let arr = val.as_array().expect("array");
    assert!(
        arr.len() >= 200
            && ["rule_id", "severity", "summary"]
                .iter()
                .all(|k| arr[0].get(k).is_some())
    );
}
