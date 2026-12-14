// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Small helpers shared across `xtask` modules.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{Display, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

/// Runs `git -C <root> <args...>` and returns stdout as UTF-8.
pub(crate) fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let display = format!("git -C {} {}", root.display(), args.join(" "));
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn `{display}`"))?;
    if !out.status.success() {
        bail!(
            "`{display}` failed with {}; stderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    String::from_utf8(out.stdout).with_context(|| format!("`{display}` emitted non-UTF-8"))
}

/// Returns the `cargo` executable, honoring `CARGO` when set.
pub(crate) fn cargo_bin() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

/// Returns the Cargo target directory for `profile` (`debug` or `release`).
pub(crate) fn target_profile_dir(root: &Path, profile: &str) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .join(profile)
}

/// Lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Returns `true` when `s` is 64 hex chars (lowercase-only when `lowercase_only`).
pub(crate) fn is_sha256_hex(s: &str, lowercase_only: bool) -> bool {
    s.len() == 64
        && s.bytes().all(|b| {
            if lowercase_only {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Reads a UTF-8 file with path context.
pub(crate) fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

/// Reads raw bytes from a file with path context.
pub(crate) fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
}

/// Writes bytes to a file with path context.
pub(crate) fn write_bytes(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

/// Creates a directory and any missing parents with path context.
pub(crate) fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))
}

/// Reads and parses a TOML file at `path` into `T`.
pub(crate) fn load_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = read_text(path)?;
    toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

/// Writes `report` to `output` (or stdout) and prints a status message when writing to a file.
pub(crate) fn write_report(
    report: &str,
    output: Option<PathBuf>,
    message: impl Display,
) -> Result<()> {
    if let Some(path) = output {
        write_bytes(&path, report)?;
        eprintln!("{message} {}", path.display());
    } else {
        print!("{report}");
        if !report.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

/// Escapes pipe delimiters for a Markdown table cell.
pub(crate) fn md_escape(cell: &str) -> String {
    cell.replace('|', "\\|")
}

/// Formats a Markdown table cell containing `<br>`-separated values, or `none`.
pub(crate) fn md_list_cell<S: AsRef<str>>(values: &[S]) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    values
        .iter()
        .map(|v| md_escape(v.as_ref()))
        .collect::<Vec<_>>()
        .join("<br>")
}

/// Counts `items` grouped by a derived key in sorted order.
pub(crate) fn count_by<'a, T, K: Ord>(
    items: &'a [T],
    mut key: impl FnMut(&'a T) -> K,
) -> BTreeMap<K, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(key(item)).or_insert(0) += 1;
    }
    counts
}

/// Returns `path` relative to `root` for display, or the full path.
pub(crate) fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Returns `display_path` normalized to forward slashes.
pub(crate) fn rel_slash_path(root: &Path, path: &Path) -> String {
    display_path(root, path).replace('\\', "/")
}

/// Recursively collects files under `dir` matching `extensions` (all files when empty),
/// skipping `target`, `.git`, and `corpus`.
pub(crate) fn collect_files(dir: &Path, extensions: &[&str]) -> Result<Vec<PathBuf>> {
    let (mut out, mut stack) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur)
            .with_context(|| format!("failed to read directory {}", cur.display()))?
        {
            let entry =
                entry.with_context(|| format!("failed to read an entry in {}", cur.display()))?;
            let path = entry.path();
            let ft = entry
                .file_type()
                .with_context(|| format!("failed to stat {}", path.display()))?;
            if ft.is_dir() {
                if !matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("target" | ".git" | "corpus")
                ) {
                    stack.push(path);
                }
            } else if extensions.is_empty()
                || path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| extensions.contains(&e))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Existing tracked or unignored files matching `pathspecs` and optional ASCII extension, sorted.
pub(crate) fn tracked_files(
    root: &Path,
    pathspecs: &[&str],
    ext: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let mut args = vec![
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ];
    args.extend_from_slice(pathspecs);
    let mut files: Vec<PathBuf> = run_git(root, &args)?
        .lines()
        .filter(|l| {
            ext.is_none_or(|w| {
                Path::new(l)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(w))
            })
        })
        .map(|l| root.join(l))
        .filter(|p| p.exists())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// Reads each selected crate `.rs` source file once and passes `(rel_path, contents)` to `visit`.
pub(crate) fn visit_crate_sources(
    root: &Path,
    include: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&str, &str),
) -> Result<()> {
    let crates = root.join("crates");
    if !crates.is_dir() {
        return Ok(());
    }
    for path in collect_files(&crates, &["rs"])? {
        let rel = rel_slash_path(root, &path);
        if include(&rel) {
            visit(&rel, &read_text(&path)?);
        }
    }
    Ok(())
}

/// Prints `items` with `prefix` and bails with `summary` when `items` is non-empty.
pub(crate) fn fail_if_nonempty<V: Display>(
    prefix: &str,
    items: &[V],
    summary: impl Display,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    for item in items {
        eprintln!("{prefix}{item}");
    }
    bail!("{summary}")
}

/// Sorts, deduplicates, and reports policy violations, printing `<gate>: ok` when empty.
pub(crate) fn report_policy_violations<V: Display + Ord>(
    gate: &str,
    mut violations: Vec<V>,
) -> Result<()> {
    violations.sort();
    violations.dedup();
    fail_if_nonempty(
        "",
        &violations,
        format_args!("{gate}: {} violation(s)", violations.len()),
    )?;
    eprintln!("{gate}: ok");
    Ok(())
}

/// Returns the slice strictly between unique `begin` and `end` markers.
pub(crate) fn extract_marker_region<'a>(text: &'a str, begin: &str, end: &str) -> Result<&'a str> {
    for (label, marker) in [("begin", begin), ("end", end)] {
        let n = text.matches(marker).count();
        if n != 1 {
            bail!("expected exactly one `{marker}` {label} marker, found {n}");
        }
    }
    let after = text
        .find(begin)
        .ok_or_else(|| anyhow!("missing `{begin}`"))?
        + begin.len();
    let end_rel = text[after..]
        .find(end)
        .ok_or_else(|| anyhow!("`{end}` precedes the begin marker"))?;
    Ok(&text[after..after + end_rel])
}

/// Extracts double-quoted Rust string literals, optionally skipping comments and char literals.
pub(crate) fn extract_rust_strings(code: &str, skip_comments: bool) -> Vec<String> {
    let c: Vec<char> = code.chars().collect();
    let (n, mut i, mut out) = (c.len(), 0, Vec::new());
    while i < n {
        if skip_comments && c[i] == '/' && i + 1 < n && c[i + 1] == '/' {
            i += 2;
            while i < n && c[i] != '\n' {
                i += 1;
            }
        } else if skip_comments && c[i] == '/' && i + 1 < n && c[i + 1] == '*' {
            let mut depth = 1u32;
            i += 2;
            while i < n && depth > 0 {
                if i + 1 < n && c[i] == '/' && c[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < n && c[i] == '*' && c[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if skip_comments && c[i] == '\'' {
            if i + 1 < n && c[i + 1] == '\\' {
                i += 2;
                while i < n && c[i] != '\'' {
                    i += 1;
                }
                i = (i + 1).min(n);
            } else {
                i += if i + 2 < n && c[i + 2] == '\'' { 3 } else { 1 };
            }
        } else if c[i] == '"' {
            i += 1;
            let mut s = String::new();
            while i < n {
                match c[i] {
                    '\\' => i += 2,
                    '"' => {
                        i += 1;
                        break;
                    }
                    ch => {
                        s.push(ch);
                        i += 1;
                    }
                }
            }
            out.push(s);
        } else {
            i += 1;
        }
    }
    out
}

/// Returns `true` if `s` matches `^[A-Z0-9]+(-[A-Z0-9.]+)+$`.
pub(crate) fn is_valid_feature_id(s: &str) -> bool {
    let Some((first, rest)) = s.split_once('-') else {
        return false;
    };
    !first.is_empty()
        && first
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && rest.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.')
        })
}

/// Returns `true` if `token` looks like a Windows drive-letter absolute path (`C:\` or `C:/`).
pub(crate) fn is_windows_absolute_path(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// Maps each `[workspace.dependencies]` alias to the real crate name it resolves to.
pub(crate) fn workspace_dep_names(root_manifest: &toml::Table) -> HashMap<String, String> {
    root_manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .map(|(alias, val)| {
            let real = val
                .as_table()
                .and_then(|t| t.get("package"))
                .and_then(toml::Value::as_str)
                .map_or_else(|| alias.clone(), str::to_owned);
            (alias.clone(), real)
        })
        .collect()
}

/// Resolves a dependency's real crate name, honoring `package = "..."` and `workspace = true`.
pub(crate) fn resolved_dep_name(
    key: &str,
    value: &toml::Value,
    workspace_deps: &HashMap<String, String>,
) -> String {
    let Some(t) = value.as_table() else {
        return key.to_owned();
    };
    if let Some(pkg) = t.get("package").and_then(toml::Value::as_str) {
        return pkg.to_owned();
    }
    if t.get("workspace").and_then(toml::Value::as_bool) == Some(true)
        && let Some(real) = workspace_deps.get(key)
    {
        return real.clone();
    }
    key.to_owned()
}

/// Evaluates a monotonic integer budget, failing above `ceiling` and advising a ratchet below it.
pub(crate) fn enforce_budget(
    check: &str,
    unit: &str,
    actual: u64,
    ceiling: u64,
    over_hint: &str,
    under_hint: &str,
) -> Result<String> {
    match actual.cmp(&ceiling) {
        std::cmp::Ordering::Greater => bail!(
            "{check}: {actual} {unit} exceed the budget of {ceiling} (+{} over){over_hint}",
            actual - ceiling
        ),
        std::cmp::Ordering::Less => Ok(format!(
            "{check}: ok ({actual} {unit}, {} under the {ceiling} budget){under_hint}",
            ceiling - actual
        )),
        std::cmp::Ordering::Equal => Ok(format!("{check}: ok ({actual} {unit}, at budget)")),
    }
}

/// Creates a fresh scratch directory under the system temp directory for tests.
#[cfg(test)]
pub(crate) fn temp_root(name: &str) -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after Unix epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("{name}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    ensure_dir(&root)?;
    Ok(root)
}
