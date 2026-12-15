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

const BANNED_EXACT: &str =
    "rayon tokio yastl rusty_pool chili forte flume kanal loole thingbuf futures smol crossbeam";
const BANNED_PREFIX: &str = "rayon- tokio- futures- smol- async- crossbeam-";
const PARALLEL: &str = "splot-parallel";
const STD_MPSC: &[&str] = &[
    "std::sync::mpsc",
    "std::sync::{mpsc",
    "mpsc::channel",
    "mpsc::sync_channel",
    "mpsc as ",
];
const THREAD_SPAWN: &[&str] = &[
    "thread::spawn",
    "thread::Builder",
    "thread::scope",
    "std::thread as ",
    "std::thread::{self",
    "std::thread::{spawn",
];

fn is_banned_runtime_crate(name: &str) -> bool {
    BANNED_EXACT.split(' ').any(|x| x == name)
        || BANNED_PREFIX.split(' ').any(|p| name.starts_with(p))
        || ["threadpool", "thread-pool", "thread_pool"]
            .iter()
            .any(|s| name.contains(s))
}

fn thread_spawn_needle(text: &str) -> Option<&'static str> {
    THREAD_SPAWN
        .iter()
        .copied()
        .find(|n| text.contains(*n))
        .or_else(|| {
            let inside = text.split_once("std::thread::{")?.1.split_once('}')?.0;
            inside
                .split(',')
                .map(str::trim)
                .any(|p| {
                    ["spawn", "scope"].iter().any(|&i| {
                        p == i
                            || p.strip_prefix(i)
                                .is_some_and(|s| s.starts_with(" as ") || s.starts_with("::"))
                    })
                })
                .then_some("std::thread::{spawn/scope}")
        })
}

pub(crate) struct CrateManifestInfo {
    pub name: String,
    pub direct_deps: Vec<String>,
}

pub(crate) struct SourceLine<'a> {
    pub path: &'a str,
    pub line_no: usize,
    pub text: &'a str,
    pub in_test: bool,
}

fn check_dependencies(crates: &[CrateManifestInfo]) -> Vec<String> {
    let mut v = Vec::new();
    for k in crates {
        for dep in &k.direct_deps {
            let banned = is_banned_runtime_crate(dep);
            if banned {
                v.push(format!(
                    "{}: must not depend on banned runtime crate `{dep}`",
                    k.name
                ));
            }
            if k.name == "splot-core" && (dep == PARALLEL || banned) {
                v.push(format!(
                    "{}: must remain runtime-free but depends on `{dep}`",
                    k.name
                ));
            }
            if k.name == "splot-validate" && dep == PARALLEL {
                v.push(format!(
                    "{}: must stay single-threaded but depends on `{dep}`",
                    k.name
                ));
            }
        }
    }
    v
}

fn check_source(sources: &[SourceLine<'_>]) -> Vec<String> {
    let mut v = Vec::new();
    for l in sources {
        if let Some(n) = STD_MPSC.iter().find(|n| l.text.contains(**n)) {
            v.push(format!(
                "{}:{}: `std::sync::mpsc` (`{n}`) is banned",
                l.path, l.line_no
            ));
        }
        if !l.in_test
            && !l.path.starts_with("crates/splot-parallel/src/")
            && let Some(n) = thread_spawn_needle(l.text)
        {
            v.push(format!(
                "{}:{}: OS-thread spawning (`{n}`) is banned outside `{PARALLEL}` and tests",
                l.path, l.line_no
            ));
        }
    }
    v
}

pub(crate) fn check_concurrency_policy(root: &Path) -> Result<()> {
    let mut v = check_dependencies(&collect_crate_manifest_info(root)?);
    visit_crate_sources(
        root,
        |_| true,
        |p, t| v.extend(check_source(&scan_source_lines(p, t))),
    )?;
    report_policy_violations("check-concurrency-policy", v)
}

pub(crate) fn collect_crate_manifest_info(root: &Path) -> Result<Vec<CrateManifestInfo>> {
    let root_m: toml::Table = load_toml(&root.join("Cargo.toml"))?;
    let ws_deps = workspace_dep_names(&root_m);
    let members = root_m
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .context("workspace manifest has no members array")?;
    members
        .iter()
        .map(|val| {
            let member = val.as_str().context("workspace member is not a string")?;
            let mp = root.join(member).join("Cargo.toml");
            let m: toml::Table = load_toml(&mp)?;
            let name = m
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("{} has no [package].name", mp.display()))?;
            Ok(CrateManifestInfo {
                name,
                direct_deps: direct_dependency_names(&m, &ws_deps),
            })
        })
        .collect()
}

fn direct_dependency_names(
    manifest: &toml::Table,
    ws_deps: &HashMap<String, String>,
) -> Vec<String> {
    let mut names = Vec::new();
    let mut collect = |parent: &toml::Table| {
        for sec in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(t) = parent.get(sec).and_then(toml::Value::as_table) {
                names.extend(t.iter().map(|(k, v)| resolved_dep_name(k, v, ws_deps)));
            }
        }
    };
    collect(manifest);
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        targets
            .values()
            .filter_map(toml::Value::as_table)
            .for_each(collect);
    }
    names.sort();
    names.dedup();
    names
}

pub(crate) fn scan_source_lines<'a>(path: &'a str, contents: &'a str) -> Vec<SourceLine<'a>> {
    let test_file =
        path.contains("/tests/") || path.ends_with("/tests.rs") || path.ends_with("_tests.rs");
    let (mut out, mut pending, mut depth) = (Vec::new(), false, 0i32);
    for (idx, text) in contents.lines().enumerate() {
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
                (pending, depth, in_test) = (false, delta, true);
            } else if item.ends_with(';') {
                pending = false;
            }
        }
        if !trimmed.starts_with("//") {
            out.push(SourceLine {
                path,
                line_no: idx + 1,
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

    fn kr(name: &str, deps: &[&str]) -> CrateManifestInfo {
        CrateManifestInfo {
            name: name.into(),
            direct_deps: deps.iter().map(|&d| d.into()).collect(),
        }
    }
    fn ln(text: &str, in_test: bool) -> SourceLine<'_> {
        SourceLine {
            path: "crates/x/src/lib.rs",
            line_no: 1,
            text,
            in_test,
        }
    }

    #[test]
    fn dependency_rules_reject_banned_and_misplaced_crates() {
        for b in "rayon rayon-core crossbeam-channel crossbeam-utils crossbeam tokio tokio-uring threadpool scoped_threadpool scoped-threadpool fast_thread_pool yastl chili kanal smol smol-macros async-executor futures futures-channel".split(' ') {
            assert!(is_banned_runtime_crate(b));
            assert!(check_dependencies(&[kr(PARALLEL, &[b, "thiserror"])]).iter().any(|v| v.contains(b)));
        }
        assert!(
            !is_banned_runtime_crate("futuristic")
                && !is_banned_runtime_crate("asynchronous-codec")
        );
        assert!(
            check_dependencies(&[kr("splot-core", &[PARALLEL])])
                .iter()
                .any(|v| v.contains("runtime-free"))
        );
        assert!(
            check_dependencies(&[kr("splot-validate", &[PARALLEL])])
                .iter()
                .any(|v| v.contains("single-threaded"))
        );
        assert!(
            check_dependencies(&[
                kr("splot-core", &["thiserror", "serde"]),
                kr(PARALLEL, &["parking_lot", "thiserror"]),
                kr("splot-encode", &["splot-core", PARALLEL, "thiserror"]),
            ])
            .is_empty()
        );
        let m: toml::Table = toml::from_str(
            "[package]\nname = \"splot-decode\"\n[dependencies]\nrt.workspace = true\n",
        )
        .unwrap();
        let deps = direct_dependency_names(&m, &HashMap::from([("rt".into(), "tokio".into())]));
        assert!(
            check_dependencies(&[CrateManifestInfo {
                name: "splot-decode".into(),
                direct_deps: deps
            }])
            .iter()
            .any(|v| v.contains("tokio"))
        );
    }

    #[test]
    fn source_rules_and_real_repo_pass() {
        for c in [
            "use std::sync::mpsc::channel;",
            "use std::sync::{mpsc};",
            "let (tx, rx) = mpsc::sync_channel(4);",
        ] {
            assert!(
                check_source(&[ln(c, false)])
                    .iter()
                    .any(|v| v.contains("mpsc"))
            );
        }
        for c in [
            "thread::spawn(|| do_work());",
            "std::thread::Builder::new().spawn(work)?;",
            "std::thread::scope(|s| { s.spawn(|| work()); });",
            "use std::thread as t;",
            "use std::thread::{self, spawn};",
        ] {
            assert!(
                !check_source(&[ln(c, false)]).is_empty()
                    && check_source(&[ln(c, true)]).is_empty()
            );
            assert!(
                check_source(&[SourceLine {
                    path: "crates/splot-parallel/src/pool.rs",
                    line_no: 1,
                    text: c,
                    in_test: false
                }])
                .is_empty()
            );
        }
        let s = scan_source_lines(
            "crates/x/src/lib.rs",
            "fn prod() {}\n#[cfg(test)]\nmod tests {\n  fn h() { thread::spawn(|| ()); }\n}\n#[cfg(test)]\nfn h2() { thread::spawn(|| ()); }\n",
        );
        assert!(
            s.iter()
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
