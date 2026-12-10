// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Concurrency-policy check.
//!
//! `splot-parallel` is the sole concurrency crate in the workspace. External
//! thread pools, async runtimes, and channel crates (`rayon`, `crossbeam*`,
//! `tokio`, `futures*`, `smol`, `async-*`, `flume`, `threadpool`) are banned in
//! every crate. `splot-core` and `splot-validate` must not depend on
//! `splot-parallel`. Outside tests, only `crates/splot-parallel/src/` may spawn
//! OS threads, and `std::sync::mpsc` is banned everywhere.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context as _, Result};

const BANNED_RUNTIME_CRATES: &[&str] = &[
    "rayon",
    "rayon-core",
    "tokio",
    "async-std",
    "threadpool",
    "scoped_threadpool",
    "scoped-threadpool",
    "yastl",
    "rusty_pool",
    "chili",
    "forte",
    "flume",
    "kanal",
    "loole",
    "thingbuf",
    "async-channel",
];

fn is_banned_runtime_crate(name: &str) -> bool {
    BANNED_RUNTIME_CRATES.contains(&name)
        || name.starts_with("rayon-")
        || name.starts_with("tokio-")
        || name == "futures"
        || name.starts_with("futures-")
        || name == "smol"
        || name.starts_with("smol-")
        || name.starts_with("async-")
        || name == "crossbeam"
        || name.starts_with("crossbeam-")
        || name.contains("threadpool")
        || name.contains("thread-pool")
        || name.contains("thread_pool")
}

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

fn thread_spawn_needle(text: &str) -> Option<&'static str> {
    THREAD_SPAWN_NEEDLES
        .iter()
        .copied()
        .find(|needle| text.contains(*needle))
        .or_else(|| {
            ["spawn", "scope"]
                .into_iter()
                .any(|item| contains_braced_use_item(text, "std::thread::{", item))
                .then_some("std::thread::{spawn/scope}")
        })
}

fn contains_braced_use_item(text: &str, prefix: &str, item: &str) -> bool {
    let Some(start) = text.find(prefix) else {
        return false;
    };
    let after_prefix = &text[start + prefix.len()..];
    let Some(close) = after_prefix.find('}') else {
        return false;
    };
    after_prefix[..close].split(',').any(|part| {
        let part = part.trim();
        part == item
            || part
                .strip_prefix(item)
                .is_some_and(|suffix| suffix.starts_with(" as ") || suffix.starts_with("::"))
    })
}

pub(crate) struct CrateManifestInfo {
    pub name: String,
    pub direct_deps: Vec<String>,
}

pub(crate) struct SourceLine {
    pub path: String,
    pub line_no: usize,
    pub text: String,
    pub in_test: bool,
}

pub(crate) fn evaluate_concurrency_policy(
    crates: &[CrateManifestInfo],
    sources: &[SourceLine],
) -> Vec<String> {
    let mut violations: Vec<String> = Vec::new();
    for krate in crates {
        for dep in &krate.direct_deps {
            if is_banned_runtime_crate(dep) {
                violations.push(format!(
                    "{}: must not depend on banned runtime crate `{dep}`",
                    krate.name
                ));
            }
            if krate.name == CORE_CRATE && (dep == PARALLEL_CRATE || is_banned_runtime_crate(dep)) {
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
    for line in sources {
        let where_at = format!("{}:{}", line.path, line.line_no);
        if let Some(needle) = STD_MPSC_NEEDLES.iter().find(|n| line.text.contains(**n)) {
            violations.push(format!(
                "{where_at}: `std::sync::mpsc` (`{needle}`) is banned"
            ));
        }
        if !line.in_test
            && !line.path.starts_with(PARALLEL_SRC_PREFIX)
            && let Some(needle) = thread_spawn_needle(&line.text)
        {
            violations.push(format!(
                "{where_at}: OS-thread spawning (`{needle}`) is banned outside `{PARALLEL_CRATE}` and tests"
            ));
        }
    }
    violations.sort();
    violations.dedup();
    violations
}

pub(crate) fn check_concurrency_policy(root: &Path) -> Result<()> {
    let crates = collect_crate_manifest_info(root)?;
    let sources = collect_source_lines(root)?;
    let violations = evaluate_concurrency_policy(&crates, &sources);
    crate::util::report_policy_violations("check-concurrency-policy", &violations)
}

pub(crate) fn collect_crate_manifest_info(root: &Path) -> Result<Vec<CrateManifestInfo>> {
    let root_manifest = crate::read_manifest(&root.join("Cargo.toml"))?;
    let workspace_deps = crate::workspace_dep_names(&root_manifest);
    let mut crates = Vec::new();
    for member in crate::workspace_members(root)? {
        let manifest_path = root.join(&member).join("Cargo.toml");
        let manifest = crate::read_manifest(&manifest_path)?;
        let name = manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("{} has no [package].name", manifest_path.display()))?;
        let direct_deps = direct_dependency_names(
            &manifest,
            &workspace_deps,
            &["dependencies", "dev-dependencies", "build-dependencies"],
        );
        crates.push(CrateManifestInfo { name, direct_deps });
    }
    Ok(crates)
}

pub(crate) fn direct_dependency_names(
    manifest: &toml::Table,
    workspace_deps: &HashMap<String, String>,
    table_names: &[&str],
) -> Vec<String> {
    let mut names = Vec::new();
    collect_dependency_names(manifest, workspace_deps, table_names, &mut names);
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            if let Some(table) = target.as_table() {
                collect_dependency_names(table, workspace_deps, table_names, &mut names);
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

fn collect_dependency_names(
    parent: &toml::Table,
    workspace_deps: &HashMap<String, String>,
    table_names: &[&str],
    names: &mut Vec<String>,
) {
    for table_name in table_names {
        if let Some(table) = parent.get(*table_name).and_then(toml::Value::as_table) {
            for (key, value) in table {
                names.push(crate::resolved_dep_name(key, value, workspace_deps));
            }
        }
    }
}

pub(crate) fn collect_source_lines(root: &Path) -> Result<Vec<SourceLine>> {
    let crates_dir = root.join("crates");
    let mut sources = Vec::new();
    if !crates_dir.is_dir() {
        return Ok(sources);
    }
    for path in crate::feature_status::collect_files(&crates_dir, &["rs"])? {
        let display = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_in_tests = is_test_source_file(&display);
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        scan_source_text(&display, &contents, file_in_tests, &mut sources);
    }
    sources.sort_by(|a, b| (a.path.as_str(), a.line_no).cmp(&(b.path.as_str(), b.line_no)));
    Ok(sources)
}

fn is_test_source_file(display: &str) -> bool {
    display.contains("/tests/") || display.ends_with("/tests.rs") || display.ends_with("_tests.rs")
}

fn scan_source_text(
    display: &str,
    contents: &str,
    file_in_tests: bool,
    sources: &mut Vec<SourceLine>,
) {
    for line in scan_source_lines(contents, file_in_tests) {
        if line.text.trim_start().starts_with("//") {
            continue;
        }
        sources.push(SourceLine {
            path: display.to_owned(),
            line_no: line.line_no,
            text: line.text,
            in_test: line.in_test,
        });
    }
}

struct ScannedLine {
    line_no: usize,
    text: String,
    in_test: bool,
}

fn scan_source_lines(contents: &str, file_in_tests: bool) -> Vec<ScannedLine> {
    let mut out = Vec::new();
    let mut pending_cfg_test = false;
    let mut in_cfg_test = false;
    let mut depth: i32 = 0;
    for (index, raw) in contents.lines().enumerate() {
        let line = raw.to_owned();
        let trimmed = line.trim();
        if in_cfg_test {
            depth += brace_delta(&line);
            out.push(ScannedLine {
                line_no: index + 1,
                text: line,
                in_test: true,
            });
            if depth <= 0 {
                in_cfg_test = false;
                depth = 0;
            }
            continue;
        }
        let cfg_test_prefix = trimmed.starts_with("#[cfg(test)]")
            || (trimmed.starts_with("#[cfg(all(test,") && trimmed.contains("))]"));
        if cfg_test_prefix {
            pending_cfg_test = true;
        }
        if pending_cfg_test {
            let item = if cfg_test_prefix {
                trimmed
                    .split_once(']')
                    .map_or(trimmed, |(_, rest)| rest.trim_start())
            } else {
                trimmed
            };
            if item.contains('{') {
                pending_cfg_test = false;
                depth = brace_delta(&line);
                let one_liner = depth <= 0;
                in_cfg_test = !one_liner;
                if one_liner {
                    depth = 0;
                }
                out.push(ScannedLine {
                    line_no: index + 1,
                    text: line,
                    in_test: true,
                });
                continue;
            }
            if item.ends_with(';') {
                pending_cfg_test = false;
            }
        }
        out.push(ScannedLine {
            line_no: index + 1,
            text: line,
            in_test: file_in_tests,
        });
    }
    out
}

fn brace_delta(line: &str) -> i32 {
    let opens = line.matches('{').count() as i32;
    let closes = line.matches('}').count() as i32;
    opens - closes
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

    fn line(text: &str, in_test: bool) -> SourceLine {
        SourceLine {
            path: "crates/x/src/lib.rs".to_owned(),
            line_no: 1,
            text: text.to_owned(),
            in_test,
        }
    }

    #[test]
    fn rayon_and_crossbeam_are_banned_even_in_splot_parallel() {
        for banned in [
            "rayon",
            "rayon-core",
            "crossbeam-channel",
            "crossbeam-utils",
            "crossbeam",
        ] {
            assert!(is_banned_runtime_crate(banned));
            let crates = [krate(PARALLEL_CRATE, &[banned, "thiserror"])];
            let violations = evaluate_concurrency_policy(&crates, &[]);
            assert!(violations.iter().any(|v| v.contains(banned)));
        }
    }

    #[test]
    fn async_and_pool_crates_are_banned() {
        for banned in [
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
            assert!(is_banned_runtime_crate(banned));
            let crates = [krate("splot-decode", &[banned])];
            assert!(
                evaluate_concurrency_policy(&crates, &[])
                    .iter()
                    .any(|v| v.contains(banned))
            );
        }
        assert!(!is_banned_runtime_crate("futuristic"));
        assert!(!is_banned_runtime_crate("asynchronous-codec"));
    }

    #[test]
    fn core_and_validate_reject_splot_parallel() {
        let core_v = evaluate_concurrency_policy(&[krate(CORE_CRATE, &[PARALLEL_CRATE])], &[]);
        assert!(core_v.iter().any(|v| v.contains("runtime-free")));
        let val_v = evaluate_concurrency_policy(&[krate(VALIDATE_CRATE, &[PARALLEL_CRATE])], &[]);
        assert!(val_v.iter().any(|v| v.contains("single-threaded")));
    }

    #[test]
    fn clean_manifest_set_has_no_violations() {
        let crates = [
            krate(CORE_CRATE, &["thiserror", "serde"]),
            krate(PARALLEL_CRATE, &["parking_lot", "thiserror"]),
            krate(
                "splot-encode",
                &["splot-core", "splot-parallel", "thiserror"],
            ),
        ];
        assert!(evaluate_concurrency_policy(&crates, &[]).is_empty());
    }

    #[test]
    fn std_mpsc_is_banned() {
        for code in [
            "    use std::sync::mpsc::channel;",
            "    use std::sync::{mpsc};",
            "    let (tx, rx) = mpsc::sync_channel(4);",
        ] {
            let violations = evaluate_concurrency_policy(&[], &[line(code, false)]);
            assert!(violations.iter().any(|v| v.contains("mpsc")));
        }
    }

    #[test]
    fn thread_spawning_is_allowed_only_in_splot_parallel_and_tests() {
        for code in [
            "    thread::spawn(|| do_work());",
            "    std::thread::Builder::new().spawn(work)?;",
            "    std::thread::scope(|s| { s.spawn(|| work()); });",
            "    use std::thread as t;",
            "    use std::thread::{self, spawn};",
        ] {
            assert!(!evaluate_concurrency_policy(&[], &[line(code, false)]).is_empty());
            assert!(evaluate_concurrency_policy(&[], &[line(code, true)]).is_empty());
            let in_parallel = SourceLine {
                path: "crates/splot-parallel/src/pool.rs".to_owned(),
                line_no: 1,
                text: code.to_owned(),
                in_test: false,
            };
            assert!(evaluate_concurrency_policy(&[], &[in_parallel]).is_empty());
        }
    }

    #[test]
    fn workspace_aliased_banned_dependency_is_resolved() {
        let manifest: toml::Table = toml::from_str(
            "[package]\nname = \"splot-decode\"\n[dependencies]\nrt.workspace = true\n",
        )
        .unwrap();
        let mut workspace_deps = HashMap::new();
        workspace_deps.insert("rt".to_owned(), "tokio".to_owned());
        let deps = direct_dependency_names(
            &manifest,
            &workspace_deps,
            &["dependencies", "dev-dependencies", "build-dependencies"],
        );
        let crates = [CrateManifestInfo {
            name: "splot-decode".to_owned(),
            direct_deps: deps,
        }];
        assert!(
            evaluate_concurrency_policy(&crates, &[])
                .iter()
                .any(|v| v.contains("tokio"))
        );
    }

    #[test]
    fn cfg_test_regions_and_test_files_are_exempt() {
        let contents = "fn prod() {}\n#[cfg(test)]\nmod tests {\n    fn h() { thread::spawn(|| ()); }\n}\n#[cfg(test)]\nfn h2() { thread::spawn(|| ()); }\n";
        let scanned = scan_source_lines(contents, false);
        assert!(
            scanned
                .iter()
                .filter(|l| l.text.contains("thread::spawn"))
                .all(|l| l.in_test)
        );
        let mut sources = Vec::new();
        scan_source_text(
            "crates/x/src/tests.rs",
            "fn h() { std::thread::spawn(|| ()); }\n",
            is_test_source_file("crates/x/src/tests.rs"),
            &mut sources,
        );
        assert!(evaluate_concurrency_policy(&[], &sources).is_empty());
    }

    #[test]
    fn real_repo_passes_concurrency_policy() {
        let root = crate::workspace_root().unwrap();
        check_concurrency_policy(&root)
            .expect("the current repo must satisfy the concurrency policy");
    }
}
