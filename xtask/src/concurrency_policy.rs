// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Concurrency-policy check: `splot-parallel` is the sole concurrency crate and thread spawner.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::util::{
    load_toml, report_policy_violations, resolved_dep_name, visit_crate_sources,
    workspace_dep_names,
};

const BANNED_RUNTIME_CRATES: &[&str] = &[
    "rayon",
    "tokio",
    "yastl",
    "rusty_pool",
    "chili",
    "forte",
    "flume",
    "kanal",
    "loole",
    "thingbuf",
];
const PARALLEL_CRATE: &str = "splot-parallel";
const CORE_CRATE: &str = "splot-core";
const VALIDATE_CRATE: &str = "splot-validate";
const PARALLEL_SRC_PREFIX: &str = "crates/splot-parallel/src/";
const STD_MPSC_NEEDLES: &[&str] = &[
    "std::sync::mpsc",
    "std::sync::{mpsc",
    "mpsc::channel",
    "mpsc::sync_channel",
    "mpsc as ",
];
const THREAD_SPAWN_NEEDLES: &[&str] = &[
    "thread::spawn",
    "thread::Builder",
    "thread::scope",
    "std::thread as ",
    "std::thread::{self",
    "std::thread::{spawn",
];

fn is_banned_runtime_crate(name: &str) -> bool {
    BANNED_RUNTIME_CRATES.contains(&name)
        || matches!(name, "futures" | "smol" | "crossbeam")
        || [
            "rayon-",
            "tokio-",
            "futures-",
            "smol-",
            "async-",
            "crossbeam-",
        ]
        .iter()
        .any(|p| name.starts_with(p))
        || ["threadpool", "thread-pool", "thread_pool"]
            .iter()
            .any(|s| name.contains(s))
}

fn thread_spawn_needle(text: &str) -> Option<&'static str> {
    THREAD_SPAWN_NEEDLES
        .iter()
        .copied()
        .find(|n| text.contains(*n))
        .or_else(|| {
            let after = text.split_once("std::thread::{")?.1;
            let inside = after.split_once('}')?.0;
            inside
                .split(',')
                .map(str::trim)
                .any(|part| {
                    ["spawn", "scope"].iter().any(|&item| {
                        part == item
                            || part
                                .strip_prefix(item)
                                .is_some_and(|s| s.starts_with(" as ") || s.starts_with("::"))
                    })
                })
                .then_some("std::thread::{spawn/scope}")
        })
}

/// Package name and direct dependencies parsed from a workspace member manifest.
pub(crate) struct CrateManifestInfo {
    /// Crate package name.
    pub name: String,
    /// Sorted unique direct dependency crate names.
    pub direct_deps: Vec<String>,
}

/// A non-comment Rust source line tagged with whether it lies inside test code.
pub(crate) struct SourceLine<'a> {
    /// Workspace-relative file path.
    pub path: &'a str,
    /// 1-based line number.
    pub line_no: usize,
    /// Raw line text.
    pub text: &'a str,
    /// Whether the line is inside a test file or `#[cfg(test)]` block.
    pub in_test: bool,
}

fn check_dependencies(crates: &[CrateManifestInfo]) -> Vec<String> {
    let mut violations = Vec::new();
    for krate in crates {
        for dep in &krate.direct_deps {
            let banned = is_banned_runtime_crate(dep);
            if banned {
                violations.push(format!(
                    "{}: must not depend on banned runtime crate `{dep}`",
                    krate.name
                ));
            }
            if krate.name == CORE_CRATE && (dep == PARALLEL_CRATE || banned) {
                violations.push(format!(
                    "{}: must remain runtime-free but depends on `{dep}`",
                    krate.name
                ));
            }
            if krate.name == VALIDATE_CRATE && dep == PARALLEL_CRATE {
                violations.push(format!(
                    "{}: must stay single-threaded but depends on `{dep}`",
                    krate.name
                ));
            }
        }
    }
    violations
}

fn check_source(sources: &[SourceLine<'_>]) -> Vec<String> {
    let mut violations = Vec::new();
    for line in sources {
        if let Some(needle) = STD_MPSC_NEEDLES.iter().find(|n| line.text.contains(**n)) {
            violations.push(format!(
                "{}:{}: `std::sync::mpsc` (`{needle}`) is banned",
                line.path, line.line_no
            ));
        }
        if !line.in_test
            && !line.path.starts_with(PARALLEL_SRC_PREFIX)
            && let Some(needle) = thread_spawn_needle(line.text)
        {
            violations.push(format!(
                "{}:{}: OS-thread spawning (`{needle}`) is banned outside `{PARALLEL_CRATE}` and tests",
                line.path, line.line_no
            ));
        }
    }
    violations
}

/// Checks the workspace against the concurrency policy.
pub(crate) fn check_concurrency_policy(root: &Path) -> Result<()> {
    let mut violations = check_dependencies(&collect_crate_manifest_info(root)?);
    visit_crate_sources(
        root,
        |_| true,
        |path, text| {
            violations.extend(check_source(&scan_source_lines(path, text)));
        },
    )?;
    report_policy_violations("check-concurrency-policy", violations)
}

/// Loads each workspace member's package name and resolved direct dependencies.
pub(crate) fn collect_crate_manifest_info(root: &Path) -> Result<Vec<CrateManifestInfo>> {
    let root_manifest: toml::Table = load_toml(&root.join("Cargo.toml"))?;
    let workspace_deps = workspace_dep_names(&root_manifest);
    let members = root_manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .context("workspace manifest has no members array")?
        .iter()
        .map(|v| v.as_str().context("workspace member is not a string"))
        .collect::<Result<Vec<_>>>()?;
    let mut crates = Vec::with_capacity(members.len());
    for member in members {
        let manifest_path = root.join(member).join("Cargo.toml");
        let manifest: toml::Table = load_toml(&manifest_path)?;
        let name = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("{} has no [package].name", manifest_path.display()))?;
        crates.push(CrateManifestInfo {
            name,
            direct_deps: direct_dependency_names(&manifest, &workspace_deps),
        });
    }
    Ok(crates)
}

fn direct_dependency_names(
    manifest: &toml::Table,
    workspace_deps: &HashMap<String, String>,
) -> Vec<String> {
    let mut names = Vec::new();
    let mut collect = |parent: &toml::Table| {
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(table) = parent.get(section).and_then(toml::Value::as_table) {
                names.extend(
                    table
                        .iter()
                        .map(|(k, v)| resolved_dep_name(k, v, workspace_deps)),
                );
            }
        }
    };
    collect(manifest);
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            collect(target);
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Scans `contents` into non-comment [`SourceLine`]s with `#[cfg(test)]` tracking.
pub(crate) fn scan_source_lines<'a>(path: &'a str, contents: &'a str) -> Vec<SourceLine<'a>> {
    let test_file =
        path.contains("/tests/") || path.ends_with("/tests.rs") || path.ends_with("_tests.rs");
    let (mut out, mut pending, mut depth) = (Vec::new(), false, 0i32);
    for (index, text) in contents.lines().enumerate() {
        let trimmed = text.trim();
        let delta = text.matches('{').count() as i32 - text.matches('}').count() as i32;
        let mut in_test = test_file || depth > 0;
        if depth > 0 {
            depth += delta;
        } else {
            let item = if trimmed.starts_with("#[cfg(test)]")
                || (trimmed.starts_with("#[cfg(all(test,") && trimmed.contains("))]"))
            {
                pending = true;
                trimmed
                    .split_once(']')
                    .map_or(trimmed, |(_, r)| r.trim_start())
            } else {
                trimmed
            };
            if pending && item.contains('{') {
                pending = false;
                depth = delta;
                in_test = true;
            } else if item.ends_with(';') {
                pending = false;
            }
        }
        if !trimmed.starts_with("//") {
            out.push(SourceLine {
                path,
                line_no: index + 1,
                text,
                in_test,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn krate(name: &str, deps: &[&str]) -> CrateManifestInfo {
        CrateManifestInfo {
            name: name.to_owned(),
            direct_deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        }
    }

    fn line(text: &str, in_test: bool) -> SourceLine<'_> {
        SourceLine {
            path: "crates/x/src/lib.rs",
            line_no: 1,
            text,
            in_test,
        }
    }

    #[test]
    fn dependency_rules_reject_banned_and_misplaced_crates() {
        for banned in [
            "rayon",
            "rayon-core",
            "crossbeam-channel",
            "crossbeam-utils",
            "crossbeam",
            "tokio",
            "tokio-uring",
            "threadpool",
            "scoped_threadpool",
            "scoped-threadpool",
            "fast_thread_pool",
            "yastl",
            "chili",
            "kanal",
            "smol",
            "smol-macros",
            "async-executor",
            "futures",
            "futures-channel",
        ] {
            assert!(is_banned_runtime_crate(banned), "{banned}");
            assert!(
                check_dependencies(&[krate(PARALLEL_CRATE, &[banned, "thiserror"])])
                    .iter()
                    .any(|v| v.contains(banned))
            );
        }
        assert!(
            !is_banned_runtime_crate("futuristic")
                && !is_banned_runtime_crate("asynchronous-codec")
        );
        assert!(
            check_dependencies(&[krate(CORE_CRATE, &[PARALLEL_CRATE])])
                .iter()
                .any(|v| v.contains("runtime-free"))
        );
        assert!(
            check_dependencies(&[krate(VALIDATE_CRATE, &[PARALLEL_CRATE])])
                .iter()
                .any(|v| v.contains("single-threaded"))
        );
        assert!(
            check_dependencies(&[
                krate(CORE_CRATE, &["thiserror", "serde"]),
                krate(PARALLEL_CRATE, &["parking_lot", "thiserror"]),
                krate(
                    "splot-encode",
                    &["splot-core", "splot-parallel", "thiserror"]
                ),
            ])
            .is_empty()
        );

        let manifest: toml::Table = toml::from_str(
            "[package]\nname = \"splot-decode\"\n[dependencies]\nrt.workspace = true\n",
        )
        .unwrap();
        let ws = HashMap::from([("rt".to_owned(), "tokio".to_owned())]);
        let deps = direct_dependency_names(&manifest, &ws);
        assert!(
            check_dependencies(&[CrateManifestInfo {
                name: "splot-decode".to_owned(),
                direct_deps: deps
            }])
            .iter()
            .any(|v| v.contains("tokio"))
        );
    }

    #[test]
    fn source_rules_and_real_repo_pass() {
        for code in [
            "use std::sync::mpsc::channel;",
            "use std::sync::{mpsc};",
            "let (tx, rx) = mpsc::sync_channel(4);",
        ] {
            assert!(
                check_source(&[line(code, false)])
                    .iter()
                    .any(|v| v.contains("mpsc"))
            );
        }
        for code in [
            "thread::spawn(|| do_work());",
            "std::thread::Builder::new().spawn(work)?;",
            "std::thread::scope(|s| { s.spawn(|| work()); });",
            "use std::thread as t;",
            "use std::thread::{self, spawn};",
        ] {
            assert!(!check_source(&[line(code, false)]).is_empty());
            assert!(check_source(&[line(code, true)]).is_empty());
            assert!(
                check_source(&[SourceLine {
                    path: "crates/splot-parallel/src/pool.rs",
                    line_no: 1,
                    text: code,
                    in_test: false
                }])
                .is_empty()
            );
        }
        let scanned = scan_source_lines(
            "crates/x/src/lib.rs",
            "fn prod() {}\n#[cfg(test)]\nmod tests {\n  fn h() { thread::spawn(|| ()); }\n}\n#[cfg(test)]\nfn h2() { thread::spawn(|| ()); }\n",
        );
        assert!(
            scanned
                .iter()
                .filter(|l| l.text.contains("thread::spawn"))
                .all(|l| l.in_test)
        );
        assert!(
            check_source(&scan_source_lines(
                "crates/x/src/tests.rs",
                "fn h() { std::thread::spawn(|| ()); }\n"
            ))
            .is_empty()
        );
        check_concurrency_policy(&crate::workspace_root().unwrap()).unwrap();
    }
}
